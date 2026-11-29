//! Stimmgerät: Tonhöhe nach YIN (de Cheveigné & Kawahara) und Notenname mit Cent-Abweichung.
//! Läuft in der Oberfläche auf einer Kopie des Eingangs – nichts davon liegt im Echtzeitweg.

/// Grundfrequenz und Klarheit (0..1) eines Signalausschnitts, None bei Stille/Rauschen
pub fn tonhoehe(x: &[f32], rate: f32) -> Option<(f32, f32)> {
    let n = x.len();
    if n < 256 || rate < 8000.0 {
        return None;
    }
    // zu leise: nichts anzeigen (ca. −50 dBFS)
    let rms = (x.iter().map(|v| v * v).sum::<f32>() / n as f32).sqrt();
    if rms < 0.003 {
        return None;
    }
    let w = n / 2;
    let tau_min = ((rate / 1500.0) as usize).max(2);
    let tau_max = ((rate / 38.0) as usize).min(w - 1);
    if tau_max <= tau_min + 2 {
        return None;
    }
    // Differenzfunktion und kumulativ normierte Differenz
    let mut d = vec![0.0f32; tau_max + 1];
    for (tau, dt) in d.iter_mut().enumerate().skip(1) {
        let mut s = 0.0f32;
        for j in 0..w {
            let e = x[j] - x[j + tau];
            s += e * e;
        }
        *dt = s;
    }
    let mut summe = 0.0f32;
    let mut cmnd = vec![1.0f32; tau_max + 1];
    for tau in 1..=tau_max {
        summe += d[tau];
        cmnd[tau] = if summe > 0.0 { d[tau] * tau as f32 / summe } else { 1.0 };
    }
    // erster Einbruch unter die Schwelle, dort bis zum lokalen Minimum
    let schwelle = 0.15;
    let mut tau = tau_min;
    let mut gefunden = None;
    while tau < tau_max {
        if cmnd[tau] < schwelle {
            while tau + 1 < tau_max && cmnd[tau + 1] < cmnd[tau] {
                tau += 1;
            }
            gefunden = Some(tau);
            break;
        }
        tau += 1;
    }
    let tau = gefunden?;
    // parabolische Interpolation
    let (a, b, c) = (cmnd[tau - 1], cmnd[tau], cmnd[tau + 1]);
    let nenner = a - 2.0 * b + c;
    let verschiebung = if nenner.abs() > 1e-9 { 0.5 * (a - c) / nenner } else { 0.0 };
    let periode = tau as f32 + verschiebung.clamp(-1.0, 1.0);
    Some((rate / periode, (1.0 - b).clamp(0.0, 1.0)))
}

const NAMEN: [&str; 12] = ["C", "C♯", "D", "D♯", "E", "F", "F♯", "G", "G♯", "A", "A♯", "H"];

/// Nächste Note zur Frequenz: (Name, Oktave, Abweichung in Cent)
pub fn note(freq: f32, a4: f32) -> (&'static str, i32, f32) {
    let halbtoene = 12.0 * (freq / a4).log2() + 69.0;
    let midi = halbtoene.round();
    let cent = (halbtoene - midi) * 100.0;
    let m = midi as i32;
    (NAMEN[m.rem_euclid(12) as usize], m.div_euclid(12) - 1, cent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sinus(f: f32, rate: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| 0.5 * (std::f32::consts::TAU * f * i as f32 / rate).sin() + 0.2 * (2.0 * std::f32::consts::TAU * f * i as f32 / rate).sin()).collect()
    }

    #[test]
    fn erkennt_toene() {
        for f in [41.2f32, 82.41, 110.0, 196.0, 440.0, 659.3, 1046.5] {
            let (g, k) = tonhoehe(&sinus(f, 48_000.0, 4096), 48_000.0).unwrap_or((0.0, 0.0));
            assert!((g - f).abs() / f < 0.003, "{f} Hz erkannt als {g} Hz");
            assert!(k > 0.8);
        }
        assert!(tonhoehe(&vec![0.0; 4096], 48_000.0).is_none());
        assert_eq!(note(440.0, 440.0), ("A", 4, 0.0));
        let (n, o, c) = note(82.41, 440.0);
        assert_eq!((n, o), ("E", 2));
        assert!(c.abs() < 1.0);
        let (n, _, c) = note(446.0, 440.0);
        assert_eq!(n, "A");
        assert!((c - 23.4).abs() < 0.5, "{c}");
    }
}
