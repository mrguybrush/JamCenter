//! Video zwischen den Räumen: Webcam (Media Foundation) oder Bildschirm (GDI), als JPEG (WIC),
//! Ende-zu-Ende verschlüsselt wie der Ton. Eigener Thread mit normaler Priorität – nichts davon liegt
//! im Echtzeitweg. Der Netz-Thread verteilt die Pakete gleichmäßig (keine Schübe vor dem Ton), und eine
//! Automatik nimmt die Bitrate zurück, sobald beim Ton Verluste oder mehr Pufferbedarf auftreten.

use crate::gemeinsam::Geteilt;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::{IPropertyBag2, PROPBAG2};
use windows::Win32::System::Com::*;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

/// Obergrenze und Untergrenze der Video-Bitrate (kbit/s)
pub const MAX_KBIT: f32 = 1000.0;
pub const MIN_KBIT: f32 = 120.0;

/// Bild: BGRA, Zeilen von oben nach unten
#[derive(Clone)]
pub struct Bild {
    pub w: u32,
    pub h: u32,
    pub bgra: Vec<u8>,
}

/// Namen der Webcams (COM muss im aufrufenden Thread laufen)
pub fn kameras() -> Vec<String> {
    unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        aktivierungen().into_iter().map(|(n, _)| n).collect()
    }
}

unsafe fn aktivierungen() -> Vec<(String, IMFActivate)> {
    let mut v = Vec::new();
    let mut attr = None;
    if MFCreateAttributes(&mut attr, 1).is_err() {
        return v;
    }
    let Some(attr) = attr else { return v };
    if attr.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID).is_err() {
        return v;
    }
    let mut liste: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    if MFEnumDeviceSources(&attr, &mut liste, &mut n).is_err() || liste.is_null() {
        return v;
    }
    for a in std::slice::from_raw_parts_mut(liste, n as usize) {
        if let Some(a) = a.take() {
            let mut pw = PWSTR::null();
            let mut len = 0u32;
            let name = if a.GetAllocatedString(&MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, &mut pw, &mut len).is_ok() {
                let s = pw.to_string().unwrap_or_default();
                CoTaskMemFree(Some(pw.0 as _));
                s
            } else {
                "Kamera".to_string()
            };
            v.push((name, a));
        }
    }
    CoTaskMemFree(Some(liste as _));
    v
}

struct Kamera {
    leser: IMFSourceReader,
    w: u32,
    h: u32,
    schritt: i32,
}

impl Kamera {
    unsafe fn oeffnen(name: &str) -> Result<Kamera, String> {
        let liste = aktivierungen();
        let (_, a) = liste.into_iter().find(|(n, _)| n == name).ok_or("Kamera nicht gefunden")?;
        let quelle: IMFMediaSource = a.ActivateObject().map_err(|e| format!("Kamera: {e}"))?;
        let mut attr = None;
        MFCreateAttributes(&mut attr, 1).map_err(|e| e.to_string())?;
        let attr = attr.ok_or("Attribute")?;
        attr.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1).map_err(|e| e.to_string())?;
        let leser = MFCreateSourceReaderFromMediaSource(&quelle, &attr).map_err(|e| format!("Kamera: {e}"))?;
        let mt = MFCreateMediaType().map_err(|e| e.to_string())?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(|e| e.to_string())?;
        mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32).map_err(|e| e.to_string())?;
        let strom = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        leser.SetCurrentMediaType(strom, None, &mt).map_err(|e| format!("Kamera liefert kein RGB: {e}"))?;
        let akt = leser.GetCurrentMediaType(strom).map_err(|e| e.to_string())?;
        let groesse = akt.GetUINT64(&MF_MT_FRAME_SIZE).map_err(|e| e.to_string())?;
        let (w, h) = ((groesse >> 32) as u32, groesse as u32);
        let schritt = akt.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(w as i32 * 4);
        Ok(Kamera { leser, w, h, schritt })
    }

    /// Nächstes Bild (wartet auf die Kamera)
    unsafe fn bild(&mut self) -> Result<Bild, String> {
        let strom = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        for _ in 0..50 {
            let mut flags = 0u32;
            let mut probe: Option<IMFSample> = None;
            self.leser.ReadSample(strom, 0, None, Some(&mut flags), None, Some(&mut probe)).map_err(|e| format!("Kamera: {e}"))?;
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32 | MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                return Err("Kamera liefert keine Bilder mehr".into());
            }
            let Some(probe) = probe else { continue };
            let puffer = probe.ConvertToContiguousBuffer().map_err(|e| e.to_string())?;
            let mut p: *mut u8 = std::ptr::null_mut();
            let mut laenge = 0u32;
            puffer.Lock(&mut p, None, Some(&mut laenge)).map_err(|e| e.to_string())?;
            let daten = std::slice::from_raw_parts(p, laenge as usize);
            let zeile = self.w as usize * 4;
            let s = self.schritt.unsigned_abs() as usize;
            let mut bgra = Vec::with_capacity(zeile * self.h as usize);
            for y in 0..self.h as usize {
                // negative Schrittweite = Zeilen von unten nach oben
                let q = if self.schritt < 0 { (self.h as usize - 1 - y) * s } else { y * s };
                if q + zeile <= daten.len() {
                    bgra.extend_from_slice(&daten[q..q + zeile]);
                } else {
                    bgra.resize(bgra.len() + zeile, 0);
                }
            }
            let _ = puffer.Unlock();
            return Ok(Bild { w: self.w, h: self.h, bgra });
        }
        Err("Kamera liefert keine Bilder".into())
    }
}

/// Hauptbildschirm in voller Auflösung (BitBlt ohne CAPTUREBLT – das ließ den Mauszeiger flackern)
unsafe fn bildschirm_voll() -> Option<Bild> {
    let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    if w <= 0 || h <= 0 {
        return None;
    }
    let quelle = GetDC(None);
    let mdc = CreateCompatibleDC(quelle);
    let bmp = CreateCompatibleBitmap(quelle, w, h);
    let alt = SelectObject(mdc, bmp);
    let _ = BitBlt(mdc, 0, 0, w, h, quelle, 0, 0, SRCCOPY);
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let n = GetDIBits(mdc, bmp, 0, h as u32, Some(bgra.as_mut_ptr() as _), &mut bmi, DIB_RGB_COLORS);
    SelectObject(mdc, alt);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mdc);
    ReleaseDC(None, quelle);
    (n > 0).then_some(Bild { w: w as u32, h: h as u32, bgra })
}

/// Kachelgröße der Bildschirmübertragung
pub const KACHEL: u32 = 64;

/// Bildschirm als Kacheln: verschickt werden nur Kacheln, die sich gegenüber dem zuletzt
/// Verschickten geändert haben (so bleibt die volle Auflösung bezahlbar), dazu reihum ein paar
/// unveränderte (falls unterwegs etwas verloren ging).
pub struct Kacheln {
    gesendet: Option<Bild>,
    reihum: usize,
}

impl Kacheln {
    pub fn neu() -> Self {
        Kacheln { gesendet: None, reihum: 0 }
    }

    fn kachel(b: &Bild, x: u32, y: u32) -> Bild {
        let w = KACHEL.min(b.w - x);
        let h = KACHEL.min(b.h - y);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for yy in y..y + h {
            let i = ((yy * b.w + x) * 4) as usize;
            bgra.extend_from_slice(&b.bgra[i..i + (w * 4) as usize]);
        }
        Bild { w, h, bgra }
    }

    fn gleich(a: &Bild, b: &Bild, x: u32, y: u32) -> bool {
        let w = KACHEL.min(a.w - x);
        let h = KACHEL.min(a.h - y);
        (y..y + h).all(|yy| {
            let i = ((yy * a.w + x) * 4) as usize;
            let n = (w * 4) as usize;
            a.bgra[i..i + n] == b.bgra[i..i + n]
        })
    }

    /// Nachricht mit geänderten Kacheln bis `budget` Bytes; liefert (Nachricht, noch offene Kacheln).
    /// Format: 'K', Breite u16, Höhe u16, Anzahl u16, je Kachel x u16, y u16, Länge u32, JPEG
    pub fn nachricht(&mut self, wic: &IWICImagingFactory, b: &Bild, budget: usize, qualitaet: f32) -> Result<(Vec<u8>, usize), String> {
        if self.gesendet.as_ref().is_none_or(|s| s.w != b.w || s.h != b.h) {
            // neu: alles schwarz annehmen, dann gelten alle Kacheln als geändert
            self.gesendet = Some(Bild { w: b.w, h: b.h, bgra: vec![1u8; (b.w * b.h * 4) as usize] });
        }
        let sp = b.w.div_ceil(KACHEL);
        let zl = b.h.div_ceil(KACHEL);
        let alle = (sp * zl) as usize;
        let gesendet = self.gesendet.as_ref().unwrap();
        let mut liste: Vec<(u32, u32)> = Vec::new();
        for ky in 0..zl {
            for kx in 0..sp {
                if !Self::gleich(b, gesendet, kx * KACHEL, ky * KACHEL) {
                    liste.push((kx * KACHEL, ky * KACHEL));
                }
            }
        }
        let offen_gesamt = liste.len();
        // reihum zwei unveränderte zur Auffrischung
        for _ in 0..2 {
            self.reihum = (self.reihum + 1) % alle.max(1);
            let k = ((self.reihum as u32 % sp) * KACHEL, (self.reihum as u32 / sp) * KACHEL);
            if !liste.contains(&k) {
                liste.push(k);
            }
        }
        let mut m = vec![b'K'];
        m.extend_from_slice(&(b.w as u16).to_le_bytes());
        m.extend_from_slice(&(b.h as u16).to_le_bytes());
        m.extend_from_slice(&0u16.to_le_bytes());
        let mut n = 0u16;
        let mut verschickt = 0;
        for (x, y) in liste {
            if n > 0 && m.len() >= budget {
                break;
            }
            let k = Self::kachel(b, x, y);
            let j = jpeg_kodieren(wic, &k, qualitaet)?;
            if n > 0 && m.len() + j.len() + 8 > budget.max(1200) {
                break;
            }
            m.extend_from_slice(&(x as u16).to_le_bytes());
            m.extend_from_slice(&(y as u16).to_le_bytes());
            m.extend_from_slice(&(j.len() as u32).to_le_bytes());
            m.extend_from_slice(&j);
            n += 1;
            verschickt += 1;
            // als verschickt merken
            let s = self.gesendet.as_mut().unwrap();
            for yy in 0..k.h {
                let i = (((y + yy) * s.w + x) * 4) as usize;
                let q = (yy * k.w * 4) as usize;
                s.bgra[i..i + (k.w * 4) as usize].copy_from_slice(&k.bgra[q..q + (k.w * 4) as usize]);
            }
        }
        m[5..7].copy_from_slice(&n.to_le_bytes());
        Ok((m, offen_gesamt.saturating_sub(verschickt)))
    }
}

/// Kachel-Nachricht in die Leinwand einsetzen (neue Größe = neue, schwarze Leinwand)
pub fn kacheln_anwenden(wic: &IWICImagingFactory, leinwand: &mut Option<Bild>, m: &[u8]) -> bool {
    if m.len() < 7 || m[0] != b'K' {
        return false;
    }
    let w = u16::from_le_bytes([m[1], m[2]]) as u32;
    let h = u16::from_le_bytes([m[3], m[4]]) as u32;
    let n = u16::from_le_bytes([m[5], m[6]]) as usize;
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return false;
    }
    if leinwand.as_ref().is_none_or(|l| l.w != w || l.h != h) {
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for p in bgra.chunks_exact_mut(4) {
            p[3] = 255;
        }
        *leinwand = Some(Bild { w, h, bgra });
    }
    let l = leinwand.as_mut().unwrap();
    let mut pos = 7;
    for _ in 0..n {
        if pos + 8 > m.len() {
            return false;
        }
        let x = u16::from_le_bytes([m[pos], m[pos + 1]]) as u32;
        let y = u16::from_le_bytes([m[pos + 2], m[pos + 3]]) as u32;
        let len = u32::from_le_bytes(m[pos + 4..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        if pos + len > m.len() {
            return false;
        }
        if let Ok(k) = jpeg_dekodieren(wic, &m[pos..pos + len]) {
            if x < w && y < h {
                let kw = k.w.min(w - x);
                for yy in 0..k.h.min(h - y) {
                    let z = (((y + yy) * w + x) * 4) as usize;
                    let q = (yy * k.w * 4) as usize;
                    l.bgra[z..z + (kw * 4) as usize].copy_from_slice(&k.bgra[q..q + (kw * 4) as usize]);
                }
            }
        }
        pos += len;
    }
    true
}

/// Hauptbildschirm, verkleinert auf `breite` Pixel
#[allow(dead_code)]
unsafe fn bildschirm(breite: u32) -> Option<Bild> {
    let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    if sw <= 0 || sh <= 0 {
        return None;
    }
    let w = (breite as i32).min(sw);
    let h = (sh as i64 * w as i64 / sw as i64) as i32;
    let quelle = GetDC(None);
    let mdc = CreateCompatibleDC(quelle);
    let bmp = CreateCompatibleBitmap(quelle, w, h);
    let alt = SelectObject(mdc, bmp);
    SetStretchBltMode(mdc, HALFTONE);
    let _ = SetBrushOrgEx(mdc, 0, 0, None);
    let _ = StretchBlt(mdc, 0, 0, w, h, quelle, 0, 0, sw, sh, SRCCOPY);
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
        ..Default::default()
    };
    let mut bgra = vec![0u8; (w * h * 4) as usize];
    let n = GetDIBits(mdc, bmp, 0, h as u32, Some(bgra.as_mut_ptr() as _), &mut bmi, DIB_RGB_COLORS);
    SelectObject(mdc, alt);
    let _ = DeleteObject(bmp);
    let _ = DeleteDC(mdc);
    ReleaseDC(None, quelle);
    (n > 0).then_some(Bild { w: w as u32, h: h as u32, bgra })
}

/// Verkleinern (Flächenmittel), höchstens `breite` Pixel breit
pub fn skalieren(b: &Bild, breite: u32) -> Bild {
    if b.w <= breite || b.w == 0 {
        return b.clone();
    }
    let w = breite.max(16);
    let h = ((b.h as u64 * w as u64 / b.w as u64) as u32).max(2) & !1;
    let mut aus = vec![0u8; (w * h * 4) as usize];
    let fx = b.w as f32 / w as f32;
    let fy = b.h as f32 / h as f32;
    for y in 0..h {
        let (y0, y1) = ((y as f32 * fy) as u32, (((y + 1) as f32 * fy) as u32).clamp(1, b.h).max((y as f32 * fy) as u32 + 1));
        for x in 0..w {
            let (x0, x1) = ((x as f32 * fx) as u32, (((x + 1) as f32 * fx) as u32).clamp(1, b.w).max((x as f32 * fx) as u32 + 1));
            let mut s = [0u32; 3];
            let mut n = 0u32;
            // höchstens 3×3 Stützstellen (schnell genug für 30 B/s)
            let sx = ((x1 - x0) / 3).max(1);
            let sy = ((y1 - y0) / 3).max(1);
            let mut yy = y0;
            while yy < y1.min(b.h) {
                let mut xx = x0;
                while xx < x1.min(b.w) {
                    let i = ((yy * b.w + xx) * 4) as usize;
                    s[0] += b.bgra[i] as u32;
                    s[1] += b.bgra[i + 1] as u32;
                    s[2] += b.bgra[i + 2] as u32;
                    n += 1;
                    xx += sx;
                }
                yy += sy;
            }
            let o = ((y * w + x) * 4) as usize;
            let n = n.max(1);
            aus[o] = (s[0] / n) as u8;
            aus[o + 1] = (s[1] / n) as u8;
            aus[o + 2] = (s[2] / n) as u8;
            aus[o + 3] = 255;
        }
    }
    Bild { w, h, bgra: aus }
}

pub fn fabrik() -> Result<IWICImagingFactory, String> {
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).map_err(|e| format!("WIC: {e}")) }
}

fn strom_lesen(s: &IStream) -> Result<Vec<u8>, String> {
    unsafe {
        let mut st = STATSTG::default();
        s.Stat(&mut st, STATFLAG_NONAME).map_err(|e| e.to_string())?;
        let n = st.cbSize as usize;
        s.Seek(0, STREAM_SEEK_SET, None).map_err(|e| e.to_string())?;
        let mut v = vec![0u8; n];
        let mut gelesen = 0u32;
        s.Read(v.as_mut_ptr() as _, n as u32, Some(&mut gelesen)).ok().map_err(|e| e.to_string())?;
        v.truncate(gelesen as usize);
        Ok(v)
    }
}

/// Bild als JPEG (Qualität 0..1)
pub fn jpeg_kodieren(f: &IWICImagingFactory, b: &Bild, qualitaet: f32) -> Result<Vec<u8>, String> {
    unsafe {
        let strom = windows::Win32::UI::Shell::SHCreateMemStream(None).ok_or("Speicher")?;
        let kod = f.CreateEncoder(&GUID_ContainerFormatJpeg, std::ptr::null()).map_err(|e| e.to_string())?;
        kod.Initialize(&strom, WICBitmapEncoderNoCache).map_err(|e| e.to_string())?;
        let mut rahmen: Option<IWICBitmapFrameEncode> = None;
        let mut optionen: Option<IPropertyBag2> = None;
        kod.CreateNewFrame(&mut rahmen, &mut optionen).map_err(|e| e.to_string())?;
        let rahmen = rahmen.ok_or("Rahmen")?;
        if let Some(o) = &optionen {
            let mut name: Vec<u16> = "ImageQuality".encode_utf16().chain(std::iter::once(0)).collect();
            let pb = PROPBAG2 { pstrName: PWSTR(name.as_mut_ptr()), ..Default::default() };
            let wert = windows::core::VARIANT::from(qualitaet.clamp(0.05, 1.0));
            let _ = o.Write(1, &pb, &wert);
        }
        rahmen.Initialize(optionen.as_ref()).map_err(|e| e.to_string())?;
        rahmen.SetSize(b.w, b.h).map_err(|e| e.to_string())?;
        let mut format: GUID = GUID_WICPixelFormat24bppBGR;
        rahmen.SetPixelFormat(&mut format).map_err(|e| e.to_string())?;
        // BGRA -> BGR (24 Bit)
        let mut bgr = Vec::with_capacity((b.w * b.h * 3) as usize);
        for p in b.bgra.chunks_exact(4) {
            bgr.extend_from_slice(&p[..3]);
        }
        rahmen.WritePixels(b.h, b.w * 3, &bgr).map_err(|e| e.to_string())?;
        rahmen.Commit().map_err(|e| e.to_string())?;
        kod.Commit().map_err(|e| e.to_string())?;
        strom_lesen(&strom)
    }
}

pub fn jpeg_dekodieren(f: &IWICImagingFactory, daten: &[u8]) -> Result<Bild, String> {
    unsafe {
        let strom = windows::Win32::UI::Shell::SHCreateMemStream(Some(daten)).ok_or("Speicher")?;
        let dek = f.CreateDecoderFromStream(&strom, std::ptr::null(), WICDecodeMetadataCacheOnDemand).map_err(|e| e.to_string())?;
        let rahmen = dek.GetFrame(0).map_err(|e| e.to_string())?;
        let q: IWICBitmapSource = rahmen.cast().map_err(|e| e.to_string())?;
        let bgra_quelle = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &q).map_err(|e| e.to_string())?;
        let (mut w, mut h) = (0u32, 0u32);
        bgra_quelle.GetSize(&mut w, &mut h).map_err(|e| e.to_string())?;
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return Err("Bildgröße".into());
        }
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        bgra_quelle.CopyPixels(std::ptr::null(), w * 4, &mut bgra).map_err(|e| e.to_string())?;
        Ok(Bild { w, h, bgra })
    }
}

/// Laufender Video-Sender
pub struct Sender {
    stop: Arc<AtomicBool>,
    faden: Option<thread::JoinHandle<()>>,
    pub quelle: String,
    pub fps: u32,
}

impl Sender {
    pub fn stoppen(mut self) {
        self.stop.store(true, Relaxed);
        if let Some(f) = self.faden.take() {
            let _ = f.join();
        }
    }
}

/// Bitrate nach dem Zustand des Tons: Verluste oder wachsender Puffer bei der Gegenstelle = zurücknehmen
struct Automatik {
    kbit: f32,
    puffer_min: f32,
    ruhig_seit: Instant,
    pause_bis: Option<Instant>,
    t: Instant,
}

impl Automatik {
    fn neu() -> Self {
        Automatik { kbit: 500.0, puffer_min: f32::MAX, ruhig_seit: Instant::now(), pause_bis: None, t: Instant::now() }
    }

    /// einmal je Sekunde; liefert (kbit/s, Pause, Hinweis)
    fn takt(&mut self, g: &Geteilt) -> (f32, bool, &'static str) {
        let a = &g.anzeige;
        if self.t.elapsed() >= Duration::from_secs(1) {
            self.t = Instant::now();
            let verlust = a.partner_verlust.get();
            let puffer = a.partner_puffer_ms.get();
            if puffer > 0.0 {
                self.puffer_min = self.puffer_min.min(puffer);
            }
            let stau = puffer > 0.0 && self.puffer_min < f32::MAX && puffer > self.puffer_min + 3.0;
            if verlust > 0.5 || stau {
                if self.kbit <= MIN_KBIT + 1.0 {
                    // auch ganz wenig ist zu viel: 15 s Pause, der Ton geht vor
                    self.pause_bis = Some(Instant::now() + Duration::from_secs(15));
                }
                self.kbit = (self.kbit * 0.6).max(MIN_KBIT);
                self.ruhig_seit = Instant::now();
                // Pufferbasis neu lernen (die Gegenstelle passt ihren Puffer an)
                self.puffer_min = f32::MAX;
            } else if self.ruhig_seit.elapsed() > Duration::from_secs(4) {
                self.kbit = (self.kbit * 1.15).min(MAX_KBIT);
                self.ruhig_seit = Instant::now();
            }
        }
        let pause = self.pause_bis.is_some_and(|t| Instant::now() < t);
        let hinweis = if pause {
            "Video pausiert – der Ton braucht die Leitung"
        } else if self.kbit < MAX_KBIT * 0.5 {
            "Automatik: Video gedrosselt"
        } else {
            ""
        };
        (self.kbit, pause, hinweis)
    }
}

/// Video-Sender starten: `quelle` = "bildschirm" oder "kamera:<Name>", `fps` Bilder je Sekunde
pub fn starten(quelle: String, fps: u32, g: Arc<Geteilt>) -> Sender {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let q = quelle.clone();
    let fps = fps.clamp(1, 30);
    let faden = thread::Builder::new()
        .name("video".into())
        .spawn(move || unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            if let Err(e) = laufen(&q, fps, &g, &s) {
                *g.video_status.lock().unwrap() = e;
            }
            *g.video_eigen.lock().unwrap() = None;
            *g.video_raus.lock().unwrap() = None;
            g.video_kbit.set(0.0);
        })
        .ok();
    Sender { stop, faden, quelle, fps }
}

unsafe fn laufen(quelle: &str, fps: u32, g: &Geteilt, stop: &AtomicBool) -> Result<(), String> {
    let wic = fabrik()?;
    let mut kamera = match quelle.strip_prefix("kamera:") {
        Some(name) => Some(Kamera::oeffnen(name)?),
        None => None,
    };
    let bildschirm_modus = kamera.is_none();
    if bildschirm_modus {
        return bildschirm_laufen(fps, g, stop, &wic);
    }
    let mut breite: u32 = 640;
    let mut qualitaet = 0.6f32;
    let mut auto = Automatik::neu();
    let abstand = Duration::from_secs_f64(1.0 / fps as f64);
    let mut naechstes = Instant::now();
    *g.video_status.lock().unwrap() = String::new();
    while !stop.load(Relaxed) {
        // Kamera liefert in ihrem Takt (lesen hält sie aktuell), Bildschirm nur zum Zeitpunkt
        let roh = match &mut kamera {
            Some(k) => Some(k.bild()?),
            None => {
                let jetzt = Instant::now();
                if jetzt < naechstes {
                    thread::sleep((naechstes - jetzt).min(Duration::from_millis(20)));
                    continue;
                }
                bildschirm(breite.max(640) * 2)
            }
        };
        if Instant::now() < naechstes {
            continue;
        }
        naechstes += abstand;
        if naechstes < Instant::now() {
            naechstes = Instant::now() + abstand;
        }
        let Some(roh) = roh else { continue };
        let (kbit, pause, hinweis) = auto.takt(g);
        g.video_kbit.set(if pause { 0.0 } else { kbit });
        let bild = skalieren(&roh, breite);
        *g.video_eigen.lock().unwrap() = Some(skalieren(&bild, 320));
        if pause {
            *g.video_status.lock().unwrap() = hinweis.to_string();
            continue;
        }
        let jpeg = jpeg_kodieren(&wic, &bild, qualitaet)?;
        // Qualität/Auflösung so wählen, dass ein Bild in sein Zeitfenster passt
        let ziel = kbit * 1000.0 / 8.0 / fps as f32;
        let verh = ziel / jpeg.len().max(1) as f32;
        qualitaet = (qualitaet * verh.powf(0.5)).clamp(0.15, 0.85);
        let max_breite = if bildschirm_modus { 1280 } else { 640 };
        if qualitaet <= 0.16 && verh < 0.8 && breite > 320 {
            breite = (breite * 4 / 5).max(320);
        } else if qualitaet >= 0.6 && verh > 1.5 && breite < max_breite {
            breite = (breite * 5 / 4).min(max_breite);
        }
        *g.video_status.lock().unwrap() = format!("{} × {} · {} kbit/s{}{}", bild.w, bild.h, kbit.round(), if hinweis.is_empty() { "" } else { " · " }, hinweis);
        // höchstens 64 Teile à 1100 Bytes; zu große Bilder auslassen
        if jpeg.len() <= 64 * 1100 {
            *g.video_raus.lock().unwrap() = Some(jpeg);
        }
    }
    Ok(())
}

/// Bildschirm in voller Auflösung als Kacheln. Bei knapper Bitrate werden pro Bild nur so viele
/// Kacheln verschickt, wie hineinpassen – der Rest folgt in den nächsten Bildern (lieber langsamer
/// als unscharf). Höchstens 60 KB je Nachricht.
unsafe fn bildschirm_laufen(fps: u32, g: &Geteilt, stop: &AtomicBool, wic: &IWICImagingFactory) -> Result<(), String> {
    let mut kacheln = Kacheln::neu();
    let mut auto = Automatik::neu();
    let abstand = Duration::from_secs_f64(1.0 / fps as f64);
    let mut naechstes = Instant::now();
    let mut zuletzt = Instant::now() - Duration::from_secs(5);
    *g.video_status.lock().unwrap() = String::new();
    while !stop.load(Relaxed) {
        let jetzt = Instant::now();
        if jetzt < naechstes {
            thread::sleep((naechstes - jetzt).min(Duration::from_millis(20)));
            continue;
        }
        naechstes += abstand;
        if naechstes < Instant::now() {
            naechstes = Instant::now() + abstand;
        }
        let (kbit, pause, hinweis) = auto.takt(g);
        g.video_kbit.set(if pause { 0.0 } else { kbit });
        // Nachricht noch unterwegs: dieses Bild auslassen (sonst gingen Kacheln verloren)
        if g.video_raus.lock().unwrap().is_some() {
            continue;
        }
        let Some(b) = bildschirm_voll() else { continue };
        *g.video_eigen.lock().unwrap() = Some(skalieren(&b, 320));
        if pause {
            *g.video_status.lock().unwrap() = hinweis.to_string();
            continue;
        }
        let budget = ((kbit * 1000.0 / 8.0 / fps as f32) as usize).clamp(1500, 60_000);
        let (m, offen) = kacheln.nachricht(wic, &b, budget, 0.8)?;
        let n = u16::from_le_bytes([m[5], m[6]]);
        // nichts geändert: höchstens einmal je Sekunde ein Lebenszeichen
        if n > 2 || zuletzt.elapsed() > Duration::from_secs(1) {
            *g.video_raus.lock().unwrap() = Some(m);
            zuletzt = Instant::now();
        }
        let rest = if offen > 0 { format!(" · {offen} Kacheln folgen") } else { String::new() };
        *g.video_status.lock().unwrap() = format!("Bildschirm {} × {} · {} kbit/s{rest}{}{}", b.w, b.h, kbit.round(), if hinweis.is_empty() { "" } else { " · " }, hinweis);
    }
    Ok(())
}

/// Prüfwerkzeug: `--video [kamera|bildschirm] [sek]` – nimmt auf, kodiert und speichert das letzte Bild
pub fn probe(args: &[String]) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }
    let liste = kameras();
    println!("Kameras: {liste:?}");
    let art = args.first().cloned().unwrap_or_else(|| "kamera".into());
    let sek: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(3);
    let wic = fabrik().unwrap();
    if art == "kacheln" {
        let mut k = Kacheln::neu();
        let start = Instant::now();
        let mut runde = 0;
        while start.elapsed() < Duration::from_secs(sek) {
            let t = Instant::now();
            let Some(b) = (unsafe { bildschirm_voll() }) else { println!("kein Bildschirm"); return };
            let t_auf = t.elapsed();
            let (m, offen) = k.nachricht(&wic, &b, 10_000_000, 0.8).unwrap();
            if runde < 3 || runde % 10 == 0 {
                println!("{} × {}: Aufnahme {:.1} ms, gesamt {:.1} ms, {} Kacheln, {} Bytes, offen {offen}", b.w, b.h, t_auf.as_secs_f64() * 1000.0, t.elapsed().as_secs_f64() * 1000.0, u16::from_le_bytes([m[5], m[6]]), m.len());
            }
            runde += 1;
            thread::sleep(Duration::from_millis(100));
        }
        return;
    }
    let mut kamera = if art == "kamera" {
        match unsafe { Kamera::oeffnen(liste.first().map(|s| s.as_str()).unwrap_or("")) } {
            Ok(k) => {
                println!("Kamera geöffnet: {} × {}, Schrittweite {}", k.w, k.h, k.schritt);
                Some(k)
            }
            Err(e) => {
                println!("Fehler: {e}");
                return;
            }
        }
    } else {
        None
    };
    let start = Instant::now();
    let mut n = 0;
    let mut letztes = None;
    while start.elapsed() < Duration::from_secs(sek) {
        let b = match &mut kamera {
            Some(k) => unsafe { k.bild() },
            None => unsafe { bildschirm(1280) }.ok_or("Bildschirm".to_string()),
        };
        match b {
            Ok(b) => {
                let t = Instant::now();
                let klein = skalieren(&b, 640);
                let j = jpeg_kodieren(&wic, &klein, 0.6).unwrap();
                n += 1;
                if n % 10 == 1 {
                    println!("Bild {n}: {} × {} -> {} × {}, JPEG {} Bytes, Skalieren+Kodieren {:.1} ms", b.w, b.h, klein.w, klein.h, j.len(), t.elapsed().as_secs_f64() * 1000.0);
                }
                letztes = Some(j);
            }
            Err(e) => {
                println!("Fehler: {e}");
                return;
            }
        }
        if kamera.is_none() {
            thread::sleep(Duration::from_millis(66));
        }
    }
    println!("{n} Bilder in {sek} s");
    if let Some(j) = letztes {
        let p = std::env::temp_dir().join("jamcenter_video.jpg");
        let _ = std::fs::write(&p, j);
        println!("gespeichert: {}", p.display());
    }
}

/// Bild in ein Rechteck einpassen und zeichnen (Seitenverhältnis bleibt, Rand schwarz)
pub unsafe fn zeichnen(hdc: HDC, b: &Bild, r: &windows::Win32::Foundation::RECT) {
    let (rw, rh) = (r.right - r.left, r.bottom - r.top);
    if rw <= 0 || rh <= 0 || b.w == 0 || b.h == 0 {
        return;
    }
    let f = (rw as f32 / b.w as f32).min(rh as f32 / b.h as f32);
    let (w, h) = ((b.w as f32 * f) as i32, (b.h as f32 * f) as i32);
    let (x, y) = (r.left + (rw - w) / 2, r.top + (rh - h) / 2);
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: b.w as i32, biHeight: -(b.h as i32), biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() },
        ..Default::default()
    };
    SetStretchBltMode(hdc, HALFTONE);
    let _ = SetBrushOrgEx(hdc, 0, 0, None);
    StretchDIBits(hdc, x, y, w, h, 0, 0, b.w as i32, b.h as i32, Some(b.bgra.as_ptr() as _), &bmi, DIB_RGB_COLORS, SRCCOPY);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jpeg_hin_und_zurueck() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let f = fabrik().unwrap();
        let w = 320u32;
        let h = 180u32;
        let bgra: Vec<u8> = (0..w * h).flat_map(|i| [(i % w) as u8, (i / w) as u8, 128, 255]).collect();
        let b = Bild { w, h, bgra };
        let j = jpeg_kodieren(&f, &b, 0.7).unwrap();
        assert!(j.len() > 500 && j.len() < 40_000, "{}", j.len());
        let z = jpeg_dekodieren(&f, &j).unwrap();
        assert_eq!((z.w, z.h), (w, h));
        let i = ((90 * w + 200) * 4) as usize;
        assert!((z.bgra[i] as i32 - 200).abs() < 12 && (z.bgra[i + 1] as i32 - 90).abs() < 12);
        let k = skalieren(&b, 160);
        assert_eq!((k.w, k.h), (160, 90));
        // geringere Qualität = kleiner
        assert!(jpeg_kodieren(&f, &b, 0.2).unwrap().len() < j.len());
    }

    #[test]
    fn kacheln_nur_aenderungen() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let f = fabrik().unwrap();
        let (w, h) = (300u32, 200u32);
        let mut b = Bild { w, h, bgra: (0..w * h).flat_map(|i| [(i % 7 * 30) as u8, 80, 160, 255]).collect() };
        let mut k = Kacheln::neu();
        let mut leinwand = None;
        // erste Nachricht: alle 5 × 4 Kacheln
        let (m, offen) = k.nachricht(&f, &b, 1_000_000, 0.9).unwrap();
        assert_eq!(offen, 0);
        assert_eq!(u16::from_le_bytes([m[5], m[6]]), 20);
        assert!(kacheln_anwenden(&f, &mut leinwand, &m));
        let l = leinwand.as_ref().unwrap();
        assert_eq!((l.w, l.h), (w, h));
        // unverändert: nur die zwei Auffrischungs-Kacheln
        let (m, _) = k.nachricht(&f, &b, 1_000_000, 0.9).unwrap();
        assert_eq!(u16::from_le_bytes([m[5], m[6]]), 2);
        // ein Pixel unten rechts geändert: diese Kachel (+ Auffrischung) kommt an
        let i = (((h - 1) * w + w - 1) * 4) as usize;
        b.bgra[i..i + 3].copy_from_slice(&[255, 255, 255]);
        let (m, _) = k.nachricht(&f, &b, 1_000_000, 0.9).unwrap();
        assert!(u16::from_le_bytes([m[5], m[6]]) >= 1 && u16::from_le_bytes([m[5], m[6]]) <= 3);
        assert!(kacheln_anwenden(&f, &mut leinwand, &m));
        let l = leinwand.as_ref().unwrap();
        assert!(l.bgra[i] > 200 && l.bgra[i + 1] > 200);
        // knappes Budget: nicht alles auf einmal, Rest folgt
        let mut k2 = Kacheln::neu();
        let (_, offen) = k2.nachricht(&f, &b, 1500, 0.9).unwrap();
        assert!(offen > 0);
    }
}
