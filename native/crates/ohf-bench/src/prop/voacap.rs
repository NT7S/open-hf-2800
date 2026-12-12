//! Optional external `voacapl` CLI adapter (strictly unbundled; never linked into MIT binary).
//!
//! Invoked ONLY when the operator explicitly passes `--voacap` and has `voacapl` + `~/itshfbc`
//! installed locally. Clearly labels results as monthly-median climatology (VOACAP has no
//! daily geomagnetic Kp / storm model).

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::{Datelike, Utc};

use serde::{Deserialize, Serialize};

use crate::prop::geomagnetic::{parse_maidenhead, PropagationQuery};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoacapClimatology {
    pub freq_mhz: f64,
    pub utc_hour: u32,
    pub ssn_used: f64,
    pub median_snr_db: f64,
    pub reliability_pct: f64,
    pub note: String,
}

/// Build the VOACAP Method 30 input deck for `q`. Returns `(deck, voacap_hour, ssn_used)`.
fn build_voacap_deck(
    q: &PropagationQuery,
    (lat1, lon1): (f64, f64),
    (lat2, lon2): (f64, f64),
) -> (String, u32, f64) {
    let ns1 = if lat1 >= 0.0 { 'N' } else { 'S' };
    let ew1 = if lon1 >= 0.0 { 'E' } else { 'W' };
    let ns2 = if lat2 >= 0.0 { 'N' } else { 'S' };
    let ew2 = if lon2 >= 0.0 { 'E' } else { 'W' };
    let kw = (q.tx_power_w / 1000.0).clamp(0.001, 10.0);
    // VOACAP hours run 1..=24, with 24 = midnight UTC.
    let h = (q.utc_hour.round() as i64).rem_euclid(24) as u32;
    let utc_h = if h == 0 { 24 } else { h };
    let (year, month) = q.utc_year_month.unwrap_or_else(|| {
        let now = Utc::now();
        (now.year(), now.month())
    });
    let month = month.clamp(1, 12);
    let ssn = q.space_weather.ssn.clamp(1.0, 250.0);

    // Standard VOACAP 80-column Method 30 deck
    let deck = format!(
        "LINEMAX      55       number of lines-per-page\n\
COEFFS    CCIR\n\
TIME          {utc_h:2}   {utc_h:2}    1    1\n\
MONTH     {year:5}{month_f:5.2}\n\
SUNSPOT   {ssn:5.1}\n\
LABEL     TX                  RX\n\
CIRCUIT   {a1:5.2}{ns1}   {o1:6.2}{ew1}    {a2:5.2}{ns2}   {o2:6.2}{ew2}  S     0\n\
SYSTEM       1. 145. 3.00  90. 38.0 3.00 0.10\n\
FPROB      1.00 1.00 1.00 0.00\n\
ANTENNA       1    1    2   30     0.000[samples/sample.00     ]  0.0    {kw:6.4}\n\
ANTENNA       2    2    2   30     0.000[samples/sample.00     ]  0.0    0.0000\n\
FREQUENCY {f:5.2} 0.00 0.00 0.00 0.00 0.00 0.00 0.00 0.00 0.00 0.00\n\
METHOD       30    0\n\
EXECUTE\n\
QUIT\n",
        a1 = lat1.abs(),
        o1 = lon1.abs(),
        a2 = lat2.abs(),
        o2 = lon2.abs(),
        f = q.freq_mhz.clamp(2.0, 30.0),
        month_f = f64::from(month)
    );
    (deck, utc_h, ssn)
}

/// Attempt to invoke an external user-installed `voacapl` binary for a monthly-median cross-check.
/// Returns `Err(reason)` gracefully if `voacapl` or `~/itshfbc` is unavailable.
pub fn run_optional_voacapl(q: &PropagationQuery) -> Result<VoacapClimatology, String> {
    let itshfbc = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("itshfbc"))
        .filter(|p| p.is_dir())
        .ok_or_else(|| "voacapl data directory ~/itshfbc not found".to_owned())?;

    let (lat1, lon1) = parse_maidenhead(&q.grid_tx).ok_or("invalid TX Maidenhead grid")?;
    let (lat2, lon2) = parse_maidenhead(&q.grid_rx).ok_or("invalid RX Maidenhead grid")?;

    static RUN_SEQ: AtomicUsize = AtomicUsize::new(0);
    let run_dir = std::env::temp_dir().join(format!(
        "ohf_voacap_{}_{}",
        std::process::id(),
        RUN_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::create_dir_all(&run_dir);
    let in_path = run_dir.join("ohf.dat");
    let out_path = run_dir.join("ohf.out");

    let (deck, utc_h, ssn) = build_voacap_deck(q, (lat1, lon1), (lat2, lon2));
    fs::write(&in_path, deck).map_err(|e| format!("write voacap deck: {e}"))?;

    let status = Command::new("voacapl")
        .arg("--silent")
        .arg(&itshfbc)
        .arg(&in_path)
        .arg(&out_path)
        .output()
        .map_err(|e| format!("failed to invoke optional external `voacapl`: {e}"))?;

    let out_txt = fs::read_to_string(&out_path).unwrap_or_default();
    let _ = fs::remove_dir_all(&run_dir);
    if !status.status.success() {
        return Err(format!("voacapl exited with {}", status.status));
    }

    // Parse SNR and REL rows from Method 30 output
    let mut snr_db = None;
    let mut rel_pct = None;
    for line in out_txt.lines() {
        let trimmed = line.trim();
        if trimmed.ends_with("SNR") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(v) = parts[1].parse::<f64>() {
                    snr_db = Some(v);
                }
            }
        } else if trimmed.ends_with("REL") {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(v) = parts[1].parse::<f64>() {
                    rel_pct = Some(v * 100.0);
                }
            }
        }
    }

    Ok(VoacapClimatology {
        freq_mhz: q.freq_mhz,
        utc_hour: utc_h,
        ssn_used: ssn,
        median_snr_db: snr_db.ok_or("could not parse SNR row from voacapl output")?,
        reliability_pct: rel_pct.unwrap_or(0.0),
        note: "VOACAP Method 30 monthly-median climatology (does not model daily Kp/storms)".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prop::itu_p372::NoiseEnvironment;
    use crate::prop::swpc::SpaceWeatherSnapshot;

    fn query(utc_hour: f64, ym: Option<(i32, u32)>) -> PropagationQuery {
        PropagationQuery {
            grid_tx: "CN85".to_owned(),
            grid_rx: "CN87".to_owned(),
            freq_mhz: 14.105,
            tx_power_w: 100.0,
            tx_ant_gain_dbi: 2.0,
            rx_ant_gain_dbi: 2.0,
            rx_noise_env: NoiseEnvironment::Rural,
            utc_hour,
            utc_year_month: ym,
            space_weather: SpaceWeatherSnapshot::default(),
        }
    }

    fn deck_line(deck: &str, card: &str) -> String {
        deck.lines().find(|l| l.starts_with(card)).unwrap().to_owned()
    }

    #[test]
    fn voacap_deck_uses_qso_month_and_midnight_hour() {
        let p = ((45.5, -122.0), (47.5, -122.0));
        let (deck, h, _) = build_voacap_deck(&query(18.0, Some((2026, 12))), p.0, p.1);
        assert_eq!(deck_line(&deck, "MONTH"), "MONTH      202612.00");
        assert_eq!(h, 18);
        let (deck, _, _) = build_voacap_deck(&query(18.0, Some((2027, 3))), p.0, p.1);
        assert_eq!(deck_line(&deck, "MONTH"), "MONTH      2027 3.00");

        // 00 UTC is VOACAP hour 24, not 1.
        let (deck, h, _) = build_voacap_deck(&query(0.2, Some((2026, 12))), p.0, p.1);
        assert_eq!(h, 24);
        assert_eq!(deck_line(&deck, "TIME"), "TIME          24   24    1    1");
        let (_, h, _) = build_voacap_deck(&query(23.7, Some((2026, 12))), p.0, p.1);
        assert_eq!(h, 24);
    }
}
