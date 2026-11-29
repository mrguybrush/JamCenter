//! H.264 für die Bildschirmübertragung: Encoder und Decoder sind die von Windows mitgelieferten
//! Media-Foundation-Transformen (CMSH264EncoderMFT/DecoderMFT, synchron). Ein ruhiger Bildschirm
//! kostet fast nichts, jedes Bild kommt vollständig an (kein stückweiser Aufbau).

use crate::video::Bild;
use std::mem::ManuallyDrop;
use windows::core::{Interface, VARIANT};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;

fn fehler(e: windows::core::Error) -> String {
    format!("H.264: {}", e.message())
}

unsafe fn videotyp(untertyp: &windows::core::GUID, w: u32, h: u32, fps: u32) -> Result<IMFMediaType, String> {
    let t = MFCreateMediaType().map_err(fehler)?;
    t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).map_err(fehler)?;
    t.SetGUID(&MF_MT_SUBTYPE, untertyp).map_err(fehler)?;
    t.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64).map_err(fehler)?;
    t.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1).map_err(fehler)?;
    t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1).map_err(fehler)?;
    // progressiv
    t.SetUINT32(&MF_MT_INTERLACE_MODE, 2).map_err(fehler)?;
    Ok(t)
}

unsafe fn probe_mit(daten: &[u8], zeit: i64, dauer: i64) -> Result<IMFSample, String> {
    let puffer = MFCreateMemoryBuffer(daten.len() as u32).map_err(fehler)?;
    let mut p: *mut u8 = std::ptr::null_mut();
    puffer.Lock(&mut p, None, None).map_err(fehler)?;
    std::ptr::copy_nonoverlapping(daten.as_ptr(), p, daten.len());
    let _ = puffer.Unlock();
    puffer.SetCurrentLength(daten.len() as u32).map_err(fehler)?;
    let s = MFCreateSample().map_err(fehler)?;
    s.AddBuffer(&puffer).map_err(fehler)?;
    s.SetSampleTime(zeit).map_err(fehler)?;
    s.SetSampleDuration(dauer).map_err(fehler)?;
    Ok(s)
}

unsafe fn probe_leer(groesse: u32) -> Result<IMFSample, String> {
    let s = MFCreateSample().map_err(fehler)?;
    let b = MFCreateMemoryBuffer(groesse).map_err(fehler)?;
    s.AddBuffer(&b).map_err(fehler)?;
    Ok(s)
}

unsafe fn probe_bytes(s: &IMFSample) -> Result<Vec<u8>, String> {
    let b = s.ConvertToContiguousBuffer().map_err(fehler)?;
    let mut p: *mut u8 = std::ptr::null_mut();
    let mut n = 0u32;
    b.Lock(&mut p, None, Some(&mut n)).map_err(fehler)?;
    let v = std::slice::from_raw_parts(p, n as usize).to_vec();
    let _ = b.Unlock();
    Ok(v)
}

/// Ein Ausgabe-Puffer abholen: Ok(Some) = Probe, Ok(None) = braucht mehr Eingabe
unsafe fn ausgabe(mft: &IMFTransform, eigene: bool, groesse: u32) -> Result<Option<IMFSample>, windows::core::Error> {
    let probe = if eigene { probe_leer(groesse).ok() } else { None };
    let mut ob = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(probe), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
    let mut status = 0u32;
    let r = mft.ProcessOutput(0, &mut ob, &mut status);
    if std::env::var("JC_H264_DEBUG").is_ok() {
        eprintln!("ProcessOutput eigene={eigene} -> {:?} status {status} dwStatus {}", r.as_ref().map_err(|e| e.code()), ob[0].dwStatus);
    }
    let probe = ManuallyDrop::take(&mut ob[0].pSample);
    ManuallyDrop::drop(&mut ob[0].pEvents);
    match r {
        Ok(()) => Ok(probe),
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
        Err(e) => Err(e),
    }
}

pub struct Encoder {
    mft: IMFTransform,
    api: Option<ICodecAPI>,
    pub w: u32,
    pub h: u32,
    dauer: i64,
    zeit: i64,
    eigene: bool,
    groesse: u32,
    kbit: u32,
}

impl Encoder {
    pub unsafe fn neu(w: u32, h: u32, fps: u32, kbit: u32) -> Result<Encoder, String> {
        let mft: IMFTransform = CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER).map_err(fehler)?;
        // Einstellungen VOR den Typen: geringe Verzögerung (sonst puffert der Encoder Bilder),
        // konstante Bitrate, nur jede Minute ein Schlüsselbild (sonst wird das Bild regelmäßig kurz unscharf; bei Verlust fordert der Empfänger eins an)
        let api = mft.cast::<ICodecAPI>().ok();
        if let Some(a) = &api {
            let r = [
                a.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)),
                a.SetValue(&CODECAPI_AVEncCommonRateControlMode, &VARIANT::from(0u32)),
                a.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(kbit * 1000)),
                a.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(fps * 60)),
            ];
            if std::env::var("JC_H264_DEBUG").is_ok() {
                eprintln!("CodecAPI: {:?}", r.iter().map(|x| x.as_ref().map_err(|e| e.code())).collect::<Vec<_>>());
            }
        }
        let aus = videotyp(&MFVideoFormat_H264, w, h, fps)?;
        aus.SetUINT32(&MF_MT_AVG_BITRATE, kbit * 1000).map_err(fehler)?;
        aus.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Base.0 as u32).map_err(fehler)?;
        mft.SetOutputType(0, &aus, 0).map_err(fehler)?;
        let ein = videotyp(&MFVideoFormat_NV12, w, h, fps)?;
        mft.SetInputType(0, &ein, 0).map_err(fehler)?;
        let info = mft.GetOutputStreamInfo(0).map_err(fehler)?;
        let eigene = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0;
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        Ok(Encoder { mft, api, w, h, dauer: 10_000_000 / fps.max(1) as i64, zeit: 0, eigene, groesse: info.cbSize.max(w * h * 2), kbit })
    }

    /// Bitrate während des Laufs ändern (Automatik)
    pub unsafe fn bitrate(&mut self, kbit: u32) {
        if kbit.abs_diff(self.kbit) * 10 < self.kbit {
            return;
        }
        self.kbit = kbit;
        if let Some(a) = &self.api {
            let _ = a.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(kbit * 1000));
        }
    }

    /// Ein NV12-Bild kodieren; liefert die H.264-Daten (Annex B) und ob es ein Schlüsselbild ist
    pub unsafe fn kodieren(&mut self, nv12: &[u8], schluessel: bool) -> Result<Option<(Vec<u8>, bool)>, String> {
        if schluessel {
            if let Some(a) = &self.api {
                let _ = a.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
            }
        }
        let probe = probe_mit(nv12, self.zeit, self.dauer)?;
        self.zeit += self.dauer;
        self.mft.ProcessInput(0, &probe, 0).map_err(fehler)?;
        let mut daten = Vec::new();
        let mut key = false;
        while let Some(s) = ausgabe(&self.mft, self.eigene, self.groesse).map_err(fehler)? {
            key |= s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) == 1;
            daten.extend_from_slice(&probe_bytes(&s)?);
        }
        Ok((!daten.is_empty()).then_some((daten, key)))
    }
}

pub struct Decoder {
    mft: IMFTransform,
    /// Größe/Schrittweite der Ausgabe (Höhe ggf. auf 16 aufgerundet)
    aw: u32,
    ah: u32,
    schritt: u32,
    eigene: bool,
    groesse: u32,
    zeit: i64,
}

impl Decoder {
    pub unsafe fn neu(w: u32, h: u32) -> Result<Decoder, String> {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        let mft: IMFTransform = CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(fehler)?;
        if let Ok(a) = mft.GetAttributes() {
            let _ = a.SetUINT32(&MF_LOW_LATENCY, 1);
        }
        let ein = videotyp(&MFVideoFormat_H264, w, h, 30)?;
        mft.SetInputType(0, &ein, 0).map_err(fehler)?;
        let mut d = Decoder { mft, aw: w, ah: h, schritt: w, eigene: true, groesse: w * h * 2, zeit: 0 };
        d.ausgabe_waehlen()?;
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = d.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        Ok(d)
    }

    unsafe fn ausgabe_waehlen(&mut self) -> Result<(), String> {
        let mut i = 0;
        loop {
            let t = self.mft.GetOutputAvailableType(0, i).map_err(fehler)?;
            if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                self.mft.SetOutputType(0, &t, 0).map_err(fehler)?;
                if let Ok(g) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
                    self.aw = (g >> 32) as u32;
                    self.ah = g as u32;
                }
                self.schritt = t.GetUINT32(&MF_MT_DEFAULT_STRIDE).map(|s| s as i32).unwrap_or(self.aw as i32).unsigned_abs();
                let info = self.mft.GetOutputStreamInfo(0).map_err(fehler)?;
                self.eigene = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0;
                self.groesse = info.cbSize.max(self.schritt * self.ah * 3 / 2);
                return Ok(());
            }
            i += 1;
        }
    }

    /// H.264-Daten eines Bildes dekodieren; liefert das Bild (zugeschnitten auf w × h), falls fertig
    pub unsafe fn dekodieren(&mut self, daten: &[u8], w: u32, h: u32) -> Result<Option<Bild>, String> {
        let probe = probe_mit(daten, self.zeit, 333_333)?;
        self.zeit += 333_333;
        self.mft.ProcessInput(0, &probe, 0).map_err(fehler)?;
        let mut bild = None;
        loop {
            match ausgabe(&self.mft, self.eigene, self.groesse) {
                Ok(Some(s)) => {
                    let nv12 = probe_bytes(&s)?;
                    bild = Some(nv12_zu_bgra(&nv12, self.schritt as usize, self.ah as usize, w.min(self.aw) as usize, h.min(self.ah) as usize));
                }
                Ok(None) => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.ausgabe_waehlen()?,
                Err(e) => return Err(fehler(e)),
            }
        }
        Ok(bild)
    }
}

/// BGRA (oben nach unten) -> NV12 (BT.601, begrenzter Bereich); w, h gerade
pub fn bgra_zu_nv12(b: &Bild, w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let bw = b.w as usize;
    let mut out = vec![0u8; w * h * 3 / 2];
    let (y_teil, uv_teil) = out.split_at_mut(w * h);
    for y in 0..h {
        let zeile = &b.bgra[y * bw * 4..];
        let ziel = &mut y_teil[y * w..(y + 1) * w];
        for x in 0..w {
            let (bl, gr, rt) = (zeile[x * 4] as i32, zeile[x * 4 + 1] as i32, zeile[x * 4 + 2] as i32);
            ziel[x] = (((66 * rt + 129 * gr + 25 * bl + 128) >> 8) + 16) as u8;
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let mut s = [0i32; 3];
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let i = ((y + dy) * bw + x + dx) * 4;
                s[0] += b.bgra[i] as i32;
                s[1] += b.bgra[i + 1] as i32;
                s[2] += b.bgra[i + 2] as i32;
            }
            let (bl, gr, rt) = (s[0] / 4, s[1] / 4, s[2] / 4);
            let u = ((-38 * rt - 74 * gr + 112 * bl + 128) >> 8) + 128;
            let v = ((112 * rt - 94 * gr - 18 * bl + 128) >> 8) + 128;
            let i = (y / 2) * w + x;
            uv_teil[i] = u.clamp(0, 255) as u8;
            uv_teil[i + 1] = v.clamp(0, 255) as u8;
        }
    }
    out
}

/// NV12 (Schrittweite `schritt`, Y-Ebene mit `ah` Zeilen) -> BGRA w × h
pub fn nv12_zu_bgra(d: &[u8], schritt: usize, ah: usize, w: usize, h: usize) -> Bild {
    let mut bgra = vec![255u8; w * h * 4];
    let uv = schritt * ah;
    if d.len() < uv + schritt * h.div_ceil(2) || schritt < w {
        return Bild { w: w as u32, h: h as u32, bgra };
    }
    let w2 = w & !1;
    for y in 0..h {
        let yz = &d[y * schritt..y * schritt + w];
        let uz = &d[uv + (y / 2) * schritt..uv + (y / 2) * schritt + w2];
        let ziel = &mut bgra[y * w * 4..(y + 1) * w * 4];
        for x in (0..w2).step_by(2) {
            let u = uz[x] as i32 - 128;
            let v = uz[x + 1] as i32 - 128;
            let (bu, gv, rv) = (516 * u + 128, -100 * u - 208 * v + 128, 409 * v + 128);
            for k in 0..2 {
                let c = 298 * (yz[x + k] as i32 - 16);
                let i = (x + k) * 4;
                ziel[i] = ((c + bu) >> 8).clamp(0, 255) as u8;
                ziel[i + 1] = ((c + gv) >> 8).clamp(0, 255) as u8;
                ziel[i + 2] = ((c + rv) >> 8).clamp(0, 255) as u8;
            }
        }
    }
    Bild { w: w as u32, h: h as u32, bgra }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn testbild(w: u32, h: u32, verschiebung: u32) -> Bild {
        // Text-ähnliche Streifen + Verlauf
        let bgra = (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let s = if ((x + verschiebung) / 8 + y / 12) % 3 == 0 { 20 } else { 230 };
                [s, ((x * 255) / w) as u8, ((y * 255) / h) as u8, 255]
            })
            .collect();
        Bild { w, h, bgra }
    }

    #[test]
    fn farben_hin_und_zurueck() {
        let b = testbild(64, 32, 0);
        let n = bgra_zu_nv12(&b, 64, 32);
        let z = nv12_zu_bgra(&n, 64, 32, 64, 32);
        let fehler: i32 = b.bgra.iter().zip(&z.bgra).map(|(a, c)| (*a as i32 - *c as i32).abs()).max().unwrap();
        // Farbunterabtastung: an Kanten größere Abweichungen, im Mittel klein
        let mittel: f32 = b.bgra.iter().zip(&z.bgra).map(|(a, c)| (*a as i32 - *c as i32).abs() as f32).sum::<f32>() / b.bgra.len() as f32;
        assert!(mittel < 12.0, "mittel {mittel} max {fehler}");
    }

    #[test]
    fn kodieren_und_dekodieren() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
            for (w, h) in [(1920u32, 1080u32), (2560, 1440)] {
                let mut e = Encoder::neu(w, h, 10, 1000).unwrap();
                let mut d = Decoder::neu(w, h).unwrap();
                let mut groessen = Vec::new();
                let mut letztes = None;
                for k in 0..12 {
                    // erstes Bild, dann kaum Änderung
                    let b = testbild(w, h, if k < 6 { 0 } else { 8 });
                    let t = std::time::Instant::now();
                    if let Some((daten, key)) = e.kodieren(&bgra_zu_nv12(&b, w, h), k == 0).unwrap() {
                        groessen.push((daten.len(), key, t.elapsed().as_millis()));
                        if let Some(z) = d.dekodieren(&daten, w, h).unwrap() {
                            letztes = Some((z, b.clone()));
                        }
                    }
                }
                println!("{w}×{h}: {groessen:?}");
                let (z, b) = letztes.expect("kein Bild dekodiert");
                assert_eq!((z.w, z.h), (w, h));
                let mittel: f32 = b.bgra.iter().zip(&z.bgra).map(|(a, c)| (*a as i32 - *c as i32).abs() as f32).sum::<f32>() / b.bgra.len() as f32;
                assert!(mittel < 25.0, "Abweichung {mittel}");
                assert!(groessen[0].1, "erstes Bild ist kein Schlüsselbild");
                // unveränderte Bilder kosten fast nichts
                assert!(groessen[3].0 < groessen[0].0 / 5, "{groessen:?}");
            }
        }
    }
}
