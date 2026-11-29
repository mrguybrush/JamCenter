//! Jamcenter-Relay: Treffpunkt und Weiterleitung für die Audio-App.
//!
//! - Apps melden sich mit einer Raumkennung an (Hash aus Raumname + Passwort).
//! - Der Server nennt jeder App die öffentliche und lokale Adresse des Gegenübers,
//!   damit beide eine direkte Verbindung (UDP-Lochstanzen) versuchen können.
//! - Klappt das nicht, leitet er die verschlüsselten Audiopakete unverändert weiter.
//!
//! Absichtlich ohne Async-Laufzeit: je Port ein Thread mit blockierendem recv_from,
//! das ist die kürzeste mögliche Weiterleitungszeit (wenige Mikrosekunden).

mod aufnahme;

use protokoll::*;
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::net::{SocketAddr, UdpSocket};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ZEITLIMIT: Duration = Duration::from_secs(6);
const MAX_RAEUME: usize = 500;
/// Metronom eines neuen Raums: 100 BPM im 4er-Takt (aus)
const METRONOM_VORGABE: Metronom = Metronom { an: false, bpm: 100.0, takt: 4, start_us: 0, stand: 0 };
/// so viele Räume darf eine IP-Adresse gleichzeitig belegen
const MAX_RAEUME_JE_IP: usize = 8;
/// so viele Pakete je Sekunde nimmt ein Socket von einer IP-Adresse an (Ton ≈ 400–800/s je App;
/// mehrere Teilnehmer hinter einem Router teilen sich die Adresse)
const MAX_PAKETE_JE_IP: u32 = 8000;
/// Chat-Verlauf eines leeren Raums so lange aufheben
const CHAT_AUFHEBEN: Duration = Duration::from_secs(12 * 3600);

/// Chat eines Raums (Inhalte verschlüsselt – der Server kann sie nicht lesen)
struct ChatVerlauf {
    eintraege: std::collections::VecDeque<ChatEintrag>,
    seq: u32,
    zuletzt: Instant,
}

struct Mitglied {
    sitzung: u64,
    /// beim Beitritt vergeben; nur wer es kennt, darf die Sitzung auf eine neue Adresse umziehen
    geheim: u64,
    /// Ablage-Ordner, den die App meldet (Aufnahmen/Spuren nur dorthin)
    ordner: [u8; 32],
    adresse: SocketAddr,
    sock: usize,
    name: String,
    lokal: Vec<SocketAddr>,
    zuletzt: Instant,
}

#[derive(Default)]
struct Zustand {
    raeume: HashMap<[u8; 32], Vec<Mitglied>>,
    sitzungen: HashMap<u64, [u8; 32]>,
    metronome: HashMap<[u8; 32], Metronom>,
    aufnahmen: HashMap<[u8; 32], Aufnahme>,
    /// Spur je Raum und der Startpunkt (ms) des letzten Wunsches (doppelte Wünsche erkennen)
    spuren: HashMap<[u8; 32], (Spur, u32, Instant)>,
    chats: HashMap<[u8; 32], ChatVerlauf>,
}

impl Zustand {
    fn chat_seq(&self, raum: &[u8; 32]) -> u32 {
        self.chats.get(raum).map_or(0, |c| c.seq)
    }
}

struct Server {
    socks: Vec<Arc<UdpSocket>>,
    zustand: Mutex<Zustand>,
    geheim: RandomState,
    max: usize,
    /// Bezugspunkt der Serveruhr (µs seit Start)
    beginn: Instant,
    aufnehmer: SyncSender<aufnahme::Auftrag>,
}

fn kurz(raum: &[u8; 32]) -> String {
    raum[..4].iter().map(|b| format!("{b:02x}")).collect()
}

fn sock_oeffnen(port: u16) -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    // DSCP EF (Expedited Forwarding) – in WLANs mit WMM landet das in der Sprach-Warteschlange
    let _ = s.set_tos(0xB8);
    let _ = s.set_recv_buffer_size(1 << 20);
    let _ = s.set_send_buffer_size(1 << 20);
    s.bind(&SocketAddr::from(([0, 0, 0, 0], port)).into())?;
    Ok(s.into())
}

impl Server {
    fn senden(&self, sock: usize, buf: &[u8], an: SocketAddr) {
        let _ = self.socks[sock].send_to(buf, an);
    }

    fn uhr(&self) -> u64 {
        self.beginn.elapsed().as_micros() as u64
    }

    /// Stand an ein Mitglied (andere = übrige Mitglieder des Raums)
    #[allow(clippy::too_many_arguments)]
    fn stand_fuer(&self, mitglieder: &[Mitglied], fuer: &Mitglied, metronom: Metronom, aufnahme: &Aufnahme, spur: &Spur, chat: u32, zeit_app: u64, antwort: &mut Vec<u8>) {
        let andere = mitglieder
            .iter()
            .filter(|m| m.sitzung != fuer.sitzung)
            .map(|m| Teilnehmer { sitzung: m.sitzung, name: m.name.clone(), oeffentlich: m.adresse, lokal: m.lokal.clone() })
            .collect();
        Stand { status: STATUS_OK, du: fuer.adresse, andere, zeit_app, zeit_server: self.uhr(), metronom, aufnahme: aufnahme.clone(), spur: spur.clone(), chat: Some(chat), geheim: fuer.geheim }.schreiben(antwort);
    }

    /// Kopie der Mitglieder eines Raums (zum Senden ohne gehaltene Sperre)
    fn mitglieder_kopie(z: &Zustand, raum: &[u8; 32]) -> Vec<Mitglied> {
        z.raeume
            .get(raum)
            .map(|m| m.iter().map(|x| Mitglied { sitzung: x.sitzung, geheim: x.geheim, ordner: x.ordner, adresse: x.adresse, sock: x.sock, name: x.name.clone(), lokal: x.lokal.clone(), zuletzt: x.zuletzt }).collect())
            .unwrap_or_default()
    }

    /// Allen im Raum sofort den neuen Stand schicken
    fn stand_an_alle(&self, raum: &[u8; 32], antwort: &mut Vec<u8>) {
        let z = self.zustand.lock().unwrap();
        let liste = Self::mitglieder_kopie(&z, raum);
        let metronom = z.metronome.get(raum).copied().unwrap_or(METRONOM_VORGABE);
        let aufnahme = z.aufnahmen.get(raum).cloned().unwrap_or_default();
        let spur = z.spuren.get(raum).map(|s| s.0.clone()).unwrap_or_default();
        let chat = z.chat_seq(raum);
        drop(z);
        for m in &liste {
            self.stand_fuer(&liste, m, metronom, &aufnahme, &spur, chat, 0, antwort);
            self.senden(m.sock, antwort, m.adresse);
        }
    }

    /// Ablage-Ordner des Mitglieds (aus seinem Hallo)
    fn ordner_von(z: &Zustand, raum: &[u8; 32], sitzung: u64) -> Option<[u8; 32]> {
        z.raeume.get(raum)?.iter().find(|m| m.sitzung == sitzung).map(|m| m.ordner)
    }

    /// Raum der Sitzung, wenn das Paket wirklich von ihr kommt
    fn raum_von(&self, z: &Zustand, von: SocketAddr, sitzung: u64) -> Option<[u8; 32]> {
        let raum = z.sitzungen.get(&sitzung).copied()?;
        z.raeume.get(&raum)?.iter().any(|m| m.sitzung == sitzung && m.adresse == von).then_some(raum)
    }

    /// Aufnahme starten oder stoppen (gilt für den ganzen Raum)
    fn aufnahme(&self, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some((an, _, name, klang)) = aufnahme_wunsch_lesen(buf) else { return };
        let jetzt = self.uhr();
        let mut z = self.zustand.lock().unwrap();
        let Some(raum) = self.raum_von(&z, von, sitzung) else { return };
        // Aufnahmen landen immer im Ablage-Ordner des Raums (nicht in einem beliebigen)
        let Some(kennung) = Self::ordner_von(&z, &raum, sitzung) else { return };
        if an && aufnahme::platz_voll() {
            println!("Raum {}: Aufnahme abgelehnt (Speicher voll)", kurz(&raum));
            return;
        }
        let laeuft = z.aufnahmen.get(&raum).is_some_and(|a| a.an);
        if an && !laeuft {
            let name: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(40).collect();
            let name = if name.is_empty() { "Aufnahme".to_string() } else { name };
            z.aufnahmen.insert(raum, Aufnahme { an: true, start_us: jetzt, name: name.clone() });
            let metronom = klang.map(|k| (k, z.metronome.get(&raum).copied().unwrap_or(METRONOM_VORGABE)));
            let spur = z.spuren.get(&raum).map(|s| s.0.clone()).filter(|s| s.an);
            let _ = self.aufnehmer.try_send(aufnahme::Auftrag::Start { raum, kennung, name, start_us: jetzt, metronom, spur });
            println!("Raum {}: Aufnahme gestartet", kurz(&raum));
        } else if !an && laeuft {
            z.aufnahmen.remove(&raum);
            let _ = self.aufnehmer.send(aufnahme::Auftrag::Stop { raum });
            println!("Raum {}: Aufnahme gestoppt", kurz(&raum));
        }
        drop(z);
        self.stand_an_alle(&raum, antwort);
    }

    /// Spur für den ganzen Raum starten/stoppen. Start mit 2 s Vorlauf, damit alle Apps die Datei
    /// holen können (wer später fertig ist, steigt an der richtigen Stelle ein).
    fn spur(&self, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some((an, kennung, datei, ab_ms)) = spur_wunsch_lesen(buf) else { return };
        if an && (!aufnahme::datei_ok(&datei) || !aufnahme::basis().join(aufnahme::hex(&kennung)).join(&datei).is_file()) {
            return;
        }
        let jetzt = self.uhr();
        let mut z = self.zustand.lock().unwrap();
        let Some(raum) = self.raum_von(&z, von, sitzung) else { return };
        if an && Self::ordner_von(&z, &raum, sitzung) != Some(kennung) {
            return;
        }
        let (alt, alt_ab, alt_t) = z.spuren.get(&raum).cloned().unwrap_or_else(|| (Spur::default(), 0, Instant::now()));
        // derselbe Wunsch noch einmal (Wiederholung bis zur Bestätigung): nichts ändern.
        // Später derselbe Wunsch = neu starten (z. B. Spur noch einmal von vorn).
        let gleich = alt.an == an && (!an || (alt.datei == datei && alt.kennung == kennung && alt_ab == ab_ms && alt_t.elapsed() < Duration::from_millis(3500)));
        if !gleich {
            let neu = Spur {
                an,
                kennung: if an { kennung } else { alt.kennung },
                datei: if an { datei } else { alt.datei.clone() },
                start_us: if an { (jetzt + 2_000_000).saturating_sub(ab_ms as u64 * 1000) } else { alt.start_us },
                stand: alt.stand.wrapping_add(1),
            };
            println!("Raum {}: Spur {} {}", kurz(&raum), if an { "startet" } else { "gestoppt" }, neu.datei);
            if z.aufnahmen.get(&raum).is_some_and(|a| a.an) {
                let _ = self.aufnehmer.try_send(aufnahme::Auftrag::Spur { raum, spur: neu.clone(), jetzt });
            }
            z.spuren.insert(raum, (neu, ab_ms, Instant::now()));
        }
        drop(z);
        self.stand_an_alle(&raum, antwort);
    }

    /// Ton einer App für die laufende Aufnahme in die Warteschlange (blockiert nie)
    fn aufnahme_ton(&self, buf: &[u8], von: SocketAddr, sitzung: u64) {
        let Some(t) = aufnahme_ton_lesen(buf) else { return };
        let raum = {
            let z = self.zustand.lock().unwrap();
            let Some(raum) = self.raum_von(&z, von, sitzung) else { return };
            let Some(a) = z.aufnahmen.get(&raum).filter(|a| a.an) else { return };
            // Zeitstempel nur kurz vor Beginn bis kurz nach „jetzt“ (sonst Gigabytes an Stille)
            if t.zeit_us + 2_000_000 < a.start_us || t.zeit_us > self.uhr() + 2_000_000 {
                return;
            }
            raum
        };
        let _ = self.aufnehmer.try_send(aufnahme::Auftrag::Ton {
            raum,
            sitzung,
            seq: t.seq,
            zeit_us: t.zeit_us,
            rate: t.rate,
            kanaele: t.kanaele,
            daten: t.daten.to_vec(),
        });
    }

    /// Jemand im Raum stellt das Metronom um: Tempo-/Taktwechsel am nächsten Taktanfang,
    /// Start mit 0,3 s Vorlauf. Danach bekommen alle im Raum sofort einen neuen Stand.
    fn metronom(&self, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some((an, bpm, takt)) = metronom_wunsch_lesen(buf) else { return };
        if !bpm.is_finite() {
            return;
        }
        let jetzt = self.uhr();
        let mut z = self.zustand.lock().unwrap();
        let Some(raum) = z.sitzungen.get(&sitzung).copied() else { return };
        let Some(mitglieder) = z.raeume.get(&raum) else { return };
        if !mitglieder.iter().any(|m| m.sitzung == sitzung && m.adresse == von) {
            return;
        }
        let alt = z.metronome.get(&raum).copied().unwrap_or(METRONOM_VORGABE);
        let bpm = bpm.clamp(20.0, 300.0);
        let takt = takt.clamp(1, 12);
        // Gleicher Wunsch noch einmal (z. B. wiederholt, weil die Bestätigung unterwegs war):
        // nichts ändern – sonst begänne das Metronom neu und Schläge fielen aus
        if alt.an == an && (!an || (alt.bpm == bpm && alt.takt == takt)) {
            drop(z);
            self.stand_an_alle(&raum, antwort);
            return;
        }
        let start_us = if !an {
            alt.start_us
        } else if alt.an && alt.bpm > 0.0 {
            let takt_us = 60e6 / alt.bpm as f64 * alt.takt.max(1) as f64;
            let seit = (jetzt + 150_000).saturating_sub(alt.start_us) as f64;
            alt.start_us + ((seit / takt_us).ceil() * takt_us) as u64
        } else {
            jetzt + 300_000
        };
        let neu = Metronom { an, bpm, takt, start_us, stand: alt.stand.wrapping_add(1) };
        z.metronome.insert(raum, neu);
        if z.aufnahmen.get(&raum).is_some_and(|a| a.an) {
            let _ = self.aufnehmer.try_send(aufnahme::Auftrag::Metronom { raum, metronom: neu, jetzt });
        }
        drop(z);
        println!("Raum {}: Metronom {} {} bpm, {}er-Takt", kurz(&raum), if an { "an" } else { "aus" }, bpm, takt);
        self.stand_an_alle(&raum, antwort);
    }

    fn keks(&self, von: SocketAddr, sitzung: u64) -> u64 {
        self.geheim.hash_one((von, sitzung)) | 1
    }

    fn hallo(&self, idx: usize, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some(h) = Hallo::lesen(buf) else { return };
        let keks = self.keks(von, sitzung);
        if h.keks != keks {
            // Adressnachweis: Antwort ist kleiner als die Anfrage -> keine Verstärkung
            pruefung_schreiben(antwort, keks);
            self.senden(idx, antwort, von);
            return;
        }
        let jetzt = Instant::now();
        let mut z = self.zustand.lock().unwrap();
        // Raumwechsel derselben Sitzung
        if let Some(alt) = z.sitzungen.get(&sitzung).copied() {
            if alt != h.raum {
                if let Some(m) = z.raeume.get_mut(&alt) {
                    m.retain(|m| m.sitzung != sitzung);
                }
                z.sitzungen.remove(&sitzung);
            }
        }
        if !z.raeume.contains_key(&h.raum) {
            if z.raeume.len() >= MAX_RAEUME {
                return;
            }
            let ip = von.ip();
            let belegt = z.raeume.values().filter(|m| m.iter().any(|m| m.adresse.ip() == ip && m.sitzung != sitzung)).count();
            if belegt >= MAX_RAEUME_JE_IP {
                return;
            }
        }
        let max = self.max;
        let raum = z.raeume.entry(h.raum).or_default();
        raum.retain(|m| jetzt.duration_since(m.zuletzt) < ZEITLIMIT || m.sitzung == sitzung);
        let status;
        let mut neu = false;
        if let Some(m) = raum.iter_mut().find(|m| m.sitzung == sitzung) {
            // Umzug auf eine andere Adresse (NAT, WLAN-Wechsel) nur mit dem Geheimnis
            if m.adresse != von && h.geheim != m.geheim {
                return;
            }
            m.ordner = h.ordner;
            m.adresse = von;
            m.sock = idx;
            m.name = h.name.clone();
            m.lokal = h.lokal.clone();
            m.zuletzt = jetzt;
            status = STATUS_OK;
        } else if raum.len() >= max {
            status = STATUS_VOLL;
        } else {
            raum.push(Mitglied {
                sitzung,
                geheim: self.geheim.hash_one((sitzung, von, Instant::now(), "geheim")) | 1,
                ordner: h.ordner,
                adresse: von,
                sock: idx,
                name: h.name.clone(),
                lokal: h.lokal.clone(),
                zuletzt: jetzt,
            });
            status = STATUS_OK;
            neu = true;
        }
        let andere: Vec<Teilnehmer> = if status == STATUS_OK {
            raum.iter()
                .filter(|m| m.sitzung != sitzung)
                .map(|m| Teilnehmer {
                    sitzung: m.sitzung,
                    name: m.name.clone(),
                    oeffentlich: m.adresse,
                    lokal: m.lokal.clone(),
                })
                .collect()
        } else {
            Vec::new()
        };
        let anzahl = raum.len();
        if status == STATUS_OK {
            z.sitzungen.insert(sitzung, h.raum);
        }
        let metronom = z.metronome.get(&h.raum).copied().unwrap_or(METRONOM_VORGABE);
        let aufnahme = z.aufnahmen.get(&h.raum).cloned().unwrap_or_default();
        let spur = z.spuren.get(&h.raum).map(|s| s.0.clone()).unwrap_or_default();
        let chat = z.chat_seq(&h.raum);
        let geheim = z.raeume.get(&h.raum).and_then(|m| m.iter().find(|m| m.sitzung == sitzung)).map_or(0, |m| m.geheim);
        drop(z);
        if status == STATUS_OK {
            aufnahme::ordner_melden(h.ordner, von.ip());
        }
        if neu {
            println!("Raum {}: „{}“ beigetreten von {} (Port {}), jetzt {}", kurz(&h.raum), h.name, von, self.socks[idx].local_addr().map(|a| a.port()).unwrap_or(0), anzahl);
        } else if status == STATUS_VOLL {
            println!("Raum {}: „{}“ abgewiesen (Raum voll)", kurz(&h.raum), h.name);
        }
        Stand { status, du: von, andere, zeit_app: h.zeit, zeit_server: self.uhr(), metronom, aufnahme, spur, chat: Some(chat), geheim }.schreiben(antwort);
        self.senden(idx, antwort, von);
    }

    /// Chat-Nachricht speichern und sofort an alle im Raum (auch den Absender = Bestätigung)
    fn chat(&self, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some((id, inhalt)) = chat_lesen(buf) else { return };
        let mut z = self.zustand.lock().unwrap();
        let Some(raum) = self.raum_von(&z, von, sitzung) else { return };
        let liste = Self::mitglieder_kopie(&z, &raum);
        let c = z.chats.entry(raum).or_insert_with(|| ChatVerlauf { eintraege: Default::default(), seq: 0, zuletzt: Instant::now() });
        c.zuletzt = Instant::now();
        // Wiederholung (Bestätigung kam nicht an): nur noch einmal an den Absender
        if let Some(e) = c.eintraege.iter().find(|e| e.sitzung == sitzung && e.id == id) {
            chat_daten_schreiben(antwort, &[e]);
            drop(z);
            if let Some(m) = liste.iter().find(|m| m.sitzung == sitzung) {
                self.senden(m.sock, antwort, m.adresse);
            }
            return;
        }
        c.seq = c.seq.wrapping_add(1);
        let e = ChatEintrag { seq: c.seq, sitzung, id, inhalt };
        chat_daten_schreiben(antwort, &[&e]);
        c.eintraege.push_back(e);
        while c.eintraege.len() > CHAT_VERLAUF {
            c.eintraege.pop_front();
        }
        drop(z);
        for m in &liste {
            self.senden(m.sock, antwort, m.adresse);
        }
    }

    /// Nachrichten ab einer Folgenummer schicken (ein Paket; die App fragt bei Bedarf weiter)
    fn chat_holen(&self, idx: usize, buf: &[u8], von: SocketAddr, sitzung: u64, antwort: &mut Vec<u8>) {
        let Some(ab) = chat_holen_lesen(buf) else { return };
        let z = self.zustand.lock().unwrap();
        let Some(raum) = self.raum_von(&z, von, sitzung) else { return };
        let Some(c) = z.chats.get(&raum) else { return };
        let neu: Vec<&ChatEintrag> = c.eintraege.iter().filter(|e| e.seq > ab).collect();
        if neu.is_empty() {
            return;
        }
        chat_daten_schreiben(antwort, &neu);
        drop(z);
        self.senden(idx, antwort, von);
    }

    fn tschuess(&self, von: SocketAddr, sitzung: u64) {
        let mut z = self.zustand.lock().unwrap();
        let Some(raum) = z.sitzungen.get(&sitzung).copied() else { return };
        let mut weg = None;
        if let Some(m) = z.raeume.get_mut(&raum) {
            if let Some(pos) = m.iter().position(|m| m.sitzung == sitzung && m.adresse == von) {
                weg = Some(m.remove(pos).name);
            }
            if m.is_empty() {
                z.raeume.remove(&raum);
                z.metronome.remove(&raum);
                if z.aufnahmen.remove(&raum).is_some() {
                    let _ = self.aufnehmer.send(aufnahme::Auftrag::Stop { raum });
                }
            }
        }
        if let Some(name) = weg {
            z.sitzungen.remove(&sitzung);
            println!("Raum {}: „{}“ abgemeldet", kurz(&raum), name);
        }
    }

    /// Verschlüsseltes App-zu-App-Paket an die übrigen Raummitglieder weitergeben.
    fn weiterleiten(&self, buf: &[u8], von: SocketAddr, sitzung: u64) {
        let mut ziele: [(SocketAddr, usize); MAX_TEILNEHMER] = [(von, 0); MAX_TEILNEHMER];
        let mut n = 0;
        {
            let mut z = self.zustand.lock().unwrap();
            let Some(raum) = z.sitzungen.get(&sitzung).copied() else { return };
            let Some(mitglieder) = z.raeume.get_mut(&raum) else { return };
            let mut gueltig = false;
            for m in mitglieder.iter_mut() {
                if m.sitzung == sitzung {
                    if m.adresse != von {
                        return;
                    }
                    m.zuletzt = Instant::now();
                    gueltig = true;
                } else if n < ziele.len() {
                    ziele[n] = (m.adresse, m.sock);
                    n += 1;
                }
            }
            if !gueltig {
                return;
            }
        }
        for &(an, sock) in &ziele[..n] {
            self.senden(sock, buf, an);
        }
    }

    fn lauschen(self: Arc<Self>, idx: usize) {
        let sock = self.socks[idx].clone();
        let mut buf = [0u8; 2048];
        let mut antwort = Vec::with_capacity(512);
        // Pakete je IP in der laufenden Sekunde (Fluten früh verwerfen)
        let mut zaehler: HashMap<std::net::IpAddr, u32> = HashMap::new();
        let mut sekunde = Instant::now();
        loop {
            let (n, von) = match sock.recv_from(&mut buf) {
                Ok(x) => x,
                Err(_) => continue,
            };
            if sekunde.elapsed() >= Duration::from_secs(1) {
                zaehler.clear();
                sekunde = Instant::now();
            }
            let anzahl = zaehler.entry(von.ip()).or_insert(0);
            *anzahl += 1;
            if *anzahl > MAX_PAKETE_JE_IP {
                continue;
            }
            let paket = &buf[..n];
            let Some((typ, sitzung)) = kopf_lesen(paket) else {
                if veraltet_v1(paket, &von, &mut antwort) {
                    self.senden(idx, &antwort, von);
                }
                continue;
            };
            match typ {
                T_HALLO => self.hallo(idx, paket, von, sitzung, &mut antwort),
                T_TSCHUESS => self.tschuess(von, sitzung),
                T_METRONOM => self.metronom(paket, von, sitzung, &mut antwort),
                T_AUFNAHME => self.aufnahme(paket, von, sitzung, &mut antwort),
                T_AUFNAHME_TON => self.aufnahme_ton(paket, von, sitzung),
                T_SPUR => self.spur(paket, von, sitzung, &mut antwort),
                T_CHAT => self.chat(paket, von, sitzung, &mut antwort),
                T_CHAT_HOLEN => self.chat_holen(idx, paket, von, sitzung, &mut antwort),
                t if t >= 0x10 => self.weiterleiten(paket, von, sitzung),
                _ => {}
            }
        }
    }

    fn aufraeumen(&self) {
        let jetzt = Instant::now();
        let mut z = self.zustand.lock().unwrap();
        let mut weg = Vec::new();
        z.raeume.retain(|raum, m| {
            m.retain(|m| {
                let ok = jetzt.duration_since(m.zuletzt) < ZEITLIMIT;
                if !ok {
                    weg.push((m.sitzung, *raum, m.name.clone()));
                }
                ok
            });
            !m.is_empty()
        });
        let Zustand { raeume, metronome, aufnahmen, spuren, chats, .. } = &mut *z;
        metronome.retain(|r, _| raeume.contains_key(r));
        chats.retain(|r, c| {
            if raeume.contains_key(r) {
                c.zuletzt = jetzt;
            }
            jetzt.duration_since(c.zuletzt) < CHAT_AUFHEBEN
        });
        spuren.retain(|r, _| raeume.contains_key(r));
        aufnahmen.retain(|r, _| {
            let bleibt = raeume.contains_key(r);
            if !bleibt {
                let _ = self.aufnehmer.send(aufnahme::Auftrag::Stop { raum: *r });
            }
            bleibt
        });
        for (s, raum, name) in weg {
            z.sitzungen.remove(&s);
            println!("Raum {}: „{}“ getrennt (Zeitüberschreitung)", kurz(&raum), name);
        }
    }
}

fn main() {
    let mut ports: Vec<u16> = STANDARD_PORTS.to_vec();
    let mut max = MAX_TEILNEHMER;
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--ports" if i + 1 < args.len() => {
                ports = args[i + 1].split(',').filter_map(|p| p.trim().parse().ok()).collect();
                i += 1;
            }
            "--max" if i + 1 < args.len() => {
                max = args[i + 1].parse().unwrap_or(MAX_TEILNEHMER).clamp(2, MAX_TEILNEHMER);
                i += 1;
            }
            _ => {
                eprintln!("Aufruf: jamcenter-relay [--ports 3478,443,47800] [--max 2]");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let mut socks = Vec::new();
    for &p in &ports {
        match sock_oeffnen(p) {
            Ok(s) => {
                println!("Lausche auf UDP {p}");
                socks.push(Arc::new(s));
            }
            Err(e) => eprintln!("UDP {p} nicht verfügbar: {e}"),
        }
    }
    if socks.is_empty() {
        eprintln!("Kein Port verfügbar");
        std::process::exit(1);
    }
    let aufnehmer = aufnahme::starten();
    let server = Arc::new(Server { socks, zustand: Mutex::new(Zustand::default()), geheim: RandomState::new(), max, beginn: Instant::now(), aufnehmer });
    for idx in 0..server.socks.len() {
        let s = server.clone();
        thread::Builder::new()
            .name(format!("udp{idx}"))
            .spawn(move || s.lauschen(idx))
            .expect("Thread");
    }
    loop {
        thread::sleep(Duration::from_secs(1));
        server.aufraeumen();
    }
}
