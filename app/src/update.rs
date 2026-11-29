//! Update über die GitHub-Releases des öffentlichen Repos: neueste Version abfragen, exe laden,
//! Prüfsumme (von GitHub) prüfen, laufende exe umbenennen, neue an ihre Stelle, neu starten.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Networking::WinHttp::*;

pub const REPO: &str = "mrguybrush/JamCenter";
/// Name der Programmdatei im Release
pub const DATEI: &str = "Jamcenter.exe";

#[derive(Clone, Debug)]
pub struct Neu {
    pub version: String,
    pub url: String,
    pub sha256: Option<String>,
}

/// HTTPS-Abruf mit WinHTTP (folgt Weiterleitungen, z. B. von GitHub zum Datei-Server)
fn holen(url: &str) -> Result<Vec<u8>, String> {
    let rest = url.strip_prefix("https://").ok_or("nur https")?;
    let (host, pfad) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, "/".into()));
    unsafe {
        let sitzung = WinHttpOpen(&HSTRING::from(format!("Jamcenter/{}", env!("CARGO_PKG_VERSION"))), WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, PCWSTR::null(), PCWSTR::null(), 0);
        if sitzung.is_null() {
            return Err("WinHTTP nicht verfügbar".into());
        }
        let ergebnis = (|| -> Result<Vec<u8>, String> {
            let verbindung = WinHttpConnect(sitzung, &HSTRING::from(host), 443, 0);
            if verbindung.is_null() {
                return Err(format!("{host} nicht erreichbar"));
            }
            let anfrage = WinHttpOpenRequest(verbindung, &HSTRING::from("GET"), &HSTRING::from(pfad), PCWSTR::null(), PCWSTR::null(), std::ptr::null(), WINHTTP_FLAG_SECURE);
            let aus = (|| -> Result<Vec<u8>, String> {
                if anfrage.is_null() {
                    return Err("Anfrage".into());
                }
                let kopf: Vec<u16> = "Accept: */*\r\n".encode_utf16().collect();
                WinHttpSendRequest(anfrage, Some(&kopf), None, 0, 0, 0).map_err(|e| format!("Download fehlgeschlagen: {}", e.message()))?;
                WinHttpReceiveResponse(anfrage, std::ptr::null_mut()).map_err(|e| format!("Download fehlgeschlagen: {}", e.message()))?;
                let mut status = 0u32;
                let mut laenge = 4u32;
                let _ = WinHttpQueryHeaders(anfrage, WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER, PCWSTR::null(), Some(&mut status as *mut u32 as _), &mut laenge, std::ptr::null_mut());
                if status != 200 {
                    return Err(format!("Server antwortet mit {status}"));
                }
                let mut daten = Vec::new();
                loop {
                    let mut n = 0u32;
                    WinHttpQueryDataAvailable(anfrage, &mut n).map_err(|e| e.message().to_string())?;
                    if n == 0 {
                        break;
                    }
                    let alt = daten.len();
                    daten.resize(alt + n as usize, 0);
                    let mut gelesen = 0u32;
                    WinHttpReadData(anfrage, daten[alt..].as_mut_ptr() as _, n, &mut gelesen).map_err(|e| e.message().to_string())?;
                    daten.truncate(alt + gelesen as usize);
                    if daten.len() > 200_000_000 {
                        return Err("Datei zu groß".into());
                    }
                }
                Ok(daten)
            })();
            if !anfrage.is_null() {
                let _ = WinHttpCloseHandle(anfrage);
            }
            let _ = WinHttpCloseHandle(verbindung);
            aus
        })();
        let _ = WinHttpCloseHandle(sitzung);
        ergebnis
    }
}

fn laden(url: &str, ziel: &Path) -> Result<(), String> {
    let daten = holen(url)?;
    std::fs::write(ziel, daten).map_err(|e| e.to_string())
}

/// Versionsnummer als Zahlen (v1.9.3 -> [1, 9, 3])
fn zahlen(v: &str) -> Vec<u32> {
    v.trim().trim_start_matches(['v', 'V']).split('.').map(|t| t.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().unwrap_or(0)).collect()
}

pub fn neuer(a: &str, b: &str) -> bool {
    let (x, y) = (zahlen(a), zahlen(b));
    for i in 0..x.len().max(y.len()) {
        let (p, q) = (x.get(i).copied().unwrap_or(0), y.get(i).copied().unwrap_or(0));
        if p != q {
            return p > q;
        }
    }
    false
}

/// Text des ersten `"schluessel":"…"` ab `ab`
fn wert(json: &str, schluessel: &str, ab: usize) -> Option<(String, usize)> {
    let muster = format!("\"{schluessel}\":");
    let i = json[ab..].find(&muster)? + ab + muster.len();
    let rest = json[i..].trim_start();
    let start = i + (json[i..].len() - rest.len());
    let rest = rest.strip_prefix('"')?;
    let ende = rest.find('"')?;
    Some((rest[..ende].to_string(), start + 1 + ende))
}

/// Antwort von /releases/latest auswerten
pub fn auswerten(json: &str) -> Option<Neu> {
    let (version, _) = wert(json, "tag_name", 0)?;
    let mut pos = 0;
    let mut vorher = 0;
    while let Some((url, p)) = wert(json, "browser_download_url", pos) {
        if url.rsplit('/').next().is_some_and(|n| n.eq_ignore_ascii_case(DATEI)) {
            // Prüfsumme steht im selben Eintrag vor der Adresse
            let abschnitt = &json[vorher..p];
            let sha = abschnitt.rfind("\"digest\":").and_then(|i| wert(abschnitt, "digest", i)).and_then(|(d, _)| d.strip_prefix("sha256:").map(|s| s.to_ascii_lowercase()));
            return Some(Neu { version, url, sha256: sha });
        }
        vorher = p;
        pos = p;
    }
    None
}

/// Neueste Version auf GitHub; None = man ist aktuell
pub fn pruefen() -> Result<Option<Neu>, String> {
    let datei = std::env::temp_dir().join("jamcenter_release.json");
    let zeit = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    laden(&format!("https://api.github.com/repos/{REPO}/releases/latest?t={zeit}"), &datei)?;
    let json = std::fs::read_to_string(&datei).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&datei);
    let neu = auswerten(&json).ok_or("Keine Programmdatei im neuesten Release gefunden")?;
    Ok(neuer(&neu.version, env!("CARGO_PKG_VERSION")).then_some(neu))
}

/// Prüfwerkzeug: `--update` zeigt das neueste Release (auch wenn es nicht neuer ist)
pub fn probe(args: &[String]) {
    let datei = std::env::temp_dir().join("jamcenter_release.json");
    match laden(&format!("https://api.github.com/repos/{REPO}/releases/latest"), &datei).and_then(|_| std::fs::read_to_string(&datei).map_err(|e| e.to_string())) {
        Ok(json) => {
            let neu = auswerten(&json);
            println!("neuestes Release: {neu:?} (diese Version {})", env!("CARGO_PKG_VERSION"));
            // `--update installieren`: diese exe durch das neueste Release ersetzen (zum Prüfen des Austauschs)
            if let (Some(n), Some("installieren")) = (neu, args.first().map(|s| s.as_str())) {
                println!("Installieren: {:?}", installieren(&n, &std::env::temp_dir()));
            }
        }
        Err(e) => println!("Fehler: {e}"),
    }
}

fn alt_pfad(exe: &Path) -> PathBuf {
    exe.with_file_name(format!("{}.alt", exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
}

/// Reste eines Updates entfernen (die alte exe läuft evtl. noch kurz)
pub fn aufraeumen() {
    let Ok(exe) = std::env::current_exe() else { return };
    let alt = alt_pfad(&exe);
    if alt.exists() {
        std::thread::spawn(move || {
            for _ in 0..20 {
                if std::fs::remove_file(&alt).is_ok() || !alt.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
    }
}

/// Laden und einsetzen; Ok(Pfad) = neue exe liegt bereit (an Stelle der alten oder, ohne
/// Schreibrecht, im Download-Ordner)
pub fn installieren(neu: &Neu, download_ordner: &Path) -> Result<(PathBuf, bool), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let tmp = std::env::temp_dir().join("Jamcenter.neu");
    laden(&neu.url, &tmp)?;
    let daten = std::fs::read(&tmp).map_err(|e| e.to_string())?;
    if daten.len() < 500_000 || &daten[..2] != b"MZ" {
        return Err("Die geladene Datei ist keine Programmdatei".into());
    }
    if let Some(soll) = &neu.sha256 {
        let ist: String = Sha256::digest(&daten).iter().map(|b| format!("{b:02x}")).collect();
        if &ist != soll {
            let _ = std::fs::remove_file(&tmp);
            return Err("Prüfsumme stimmt nicht – Update abgebrochen".into());
        }
    }
    // laufende exe umbenennen (geht unter Windows), neue an ihre Stelle
    let alt = alt_pfad(&exe);
    let _ = std::fs::remove_file(&alt);
    if std::fs::rename(&exe, &alt).is_ok() {
        if std::fs::copy(&tmp, &exe).is_ok() {
            let _ = std::fs::remove_file(&tmp);
            return Ok((exe, true));
        }
        let _ = std::fs::rename(&alt, &exe);
    }
    // kein Schreibrecht (z. B. Programme-Ordner): in Downloads ablegen
    let ziel = download_ordner.join(format!("Jamcenter {}.exe", neu.version.trim_start_matches(['v', 'V'])));
    std::fs::copy(&tmp, &ziel).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&tmp);
    Ok((ziel, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versionen_und_antwort() {
        assert!(neuer("v1.10.0", "1.9.9"));
        assert!(neuer("1.9.3", "1.9.2"));
        assert!(!neuer("v1.9.2", "1.9.2"));
        assert!(!neuer("1.8.0", "1.9.2"));
        let json = r#"{"tag_name": "v1.9.3","assets":[{"name":"x.zip","uploader":{"login":"a"},"digest":"sha256:AAA","browser_download_url":"https://github.com/x/releases/download/v1.9.3/x.zip"},{"name":"Jamcenter.exe","uploader":{"login":"a"},"digest":"sha256:ABCDEF","browser_download_url":"https://github.com/mrguybrush/JamCenter/releases/download/v1.9.3/Jamcenter.exe"}]}"#;
        let n = auswerten(json).unwrap();
        assert_eq!(n.version, "v1.9.3");
        assert!(n.url.ends_with("/Jamcenter.exe"));
        assert_eq!(n.sha256.as_deref(), Some("abcdef"));
    }
}
