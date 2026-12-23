//! Transmitter cleanliness check from peer-reported EVM on wide bursts (`docs/13-spectrum-results.md`).
//!
//! Direct port of `modem/open_hf_l2/tx_quality.py`.

use std::sync::Mutex;

use chrono::Utc;
use ohf_proto::{GearId, TxCheckStatus};

pub const CLEAN_EVM_DB: f64 = -26.0;
pub const POOR_EVM_DB: f64 = -20.0;
pub const MIN_REPORTS_FOR_HINT: u64 = 10;
/// Minimum peer-reported SNR (dB) before a poor-EVM report counts toward the distortion warning.
/// Below ~20 dB SNR, AWGN noise alone limits a clean transmitter's EVM above `-20 dB`.
pub const STRONG_SNR_FOR_HINT_DB: f64 = 20.0;
/// Minimum `snr_db + evm_db` divergence (dB) on a strong report before treating EVM as TX distortion
/// rather than normal pilot/equalizer noise floor (`|EVM| ≈ SNR` on a linear channel).
pub const MIN_SNR_EVM_DIVERGENCE_DB: f64 = 3.5;

#[derive(Debug, Clone)]
struct BestReport {
    evm_db: f64,
    peer: Option<String>,
    gear_id: GearId,
    utc: String,
}

#[derive(Debug, Default)]
struct Inner {
    best: Option<BestReport>,
    reports: u64,
    strong_reports: u64,
}

/// Tracks the best EVM peers have reported for our wide-gear bursts (`G1`–`G7`). Thread-safe.
#[derive(Debug, Default)]
pub struct TxQualityMonitor {
    inner: Mutex<Inner>,
}

impl TxQualityMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one peer EVM report (and optional peer-reported SNR) for a burst we sent in `gear`.
    /// Returns `true` if this report is the first to confirm the transmitter clean (`<= -26 dB`).
    pub fn record(
        &self,
        evm_db: Option<f64>,
        gear: GearId,
        peer: Option<&str>,
        snr_db: Option<f64>,
    ) -> bool {
        if !gear.is_wide() {
            return false;
        }
        let Some(evm) = evm_db else {
            return false;
        };
        if !(-64.0 < evm && evm < 0.0) {
            return false;
        }
        let counts_as_strong = match snr_db {
            None => false,
            Some(snr) => {
                snr.is_finite()
                    && snr >= STRONG_SNR_FOR_HINT_DB
                    && (snr + evm) >= MIN_SNR_EVM_DIVERGENCE_DB
            }
        };
        let mut g = self.inner.lock().unwrap();
        let was_confirmed = g.best.as_ref().is_some_and(|b| b.evm_db <= CLEAN_EVM_DB);
        g.reports += 1;
        if counts_as_strong {
            g.strong_reports += 1;
        }
        if g.best.as_ref().is_none_or(|b| evm < b.evm_db) {
            g.best = Some(BestReport {
                evm_db: evm,
                peer: peer.map(ToOwned::to_owned),
                gear_id: gear,
                utc: Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            });
        }
        !was_confirmed && g.best.as_ref().is_some_and(|b| b.evm_db <= CLEAN_EVM_DB)
    }

    pub fn status(&self) -> TxCheckStatus {
        let g = self.inner.lock().unwrap();
        let Some(best) = &g.best else {
            return TxCheckStatus {
                state: "no_reports".to_owned(),
                reports: 0,
                strong_reports: 0,
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                poor_suspected: false,
                hint: None,
            };
        };
        let confirmed = best.evm_db <= CLEAN_EVM_DB;
        let state = if confirmed {
            "confirmed"
        } else {
            "not_confirmed"
        };
        let poor_suspected =
            !confirmed && g.strong_reports >= MIN_REPORTS_FOR_HINT && best.evm_db > POOR_EVM_DB;
        let hint = if confirmed {
            None
        } else if poor_suspected {
            Some(format!(
                "No peer has measured your signal better than {:.0} dB EVM despite strong SNR (>= {:.0} dB). Your transmitter may be distorting: lower the radio's drive (USB MOD level) or check for RF feedback.",
                POOR_EVM_DB, STRONG_SNR_FOR_HINT_DB
            ))
        } else {
            Some(format!(
                "Not yet confirmed (needs a peer report of {:.0} dB EVM or better). Work a strong station, or receive your own signal into a dummy load on a second receiver.",
                CLEAN_EVM_DB
            ))
        };
        TxCheckStatus {
            state: state.to_owned(),
            reports: g.reports,
            strong_reports: g.strong_reports,
            best_evm_db: Some(((best.evm_db * 10.0).round() / 10.0) as f32),
            best_peer: best.peer.clone(),
            best_gear: Some(best.gear_id.as_str().to_owned()),
            best_utc: Some(best.utc.clone()),
            poor_suspected,
            hint,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weak_path_poor_evm_does_not_suspect_distortion() {
        // Reproduces issue #124 (HB9BRJ -> HB9AK-1 at +5.5 dB SNR / -0.5 dB EVM on a clean K4).
        let tq = TxQualityMonitor::new();
        for _ in 0..25 {
            assert!(!tq.record(Some(-0.5), GearId::G1, Some("HB9AK-1"), Some(5.5)));
        }
        let st = tq.status();
        assert_eq!(st.state, "not_confirmed");
        assert_eq!(st.reports, 25);
        assert_eq!(st.strong_reports, 0);
        assert!(!st.poor_suspected);
        assert!(
            st.hint.as_deref().unwrap_or("").contains("Not yet confirmed"),
            "weak-path reports must stay neutral, got: {:?}",
            st.hint
        );
    }

    #[test]
    fn moderate_snr_small_divergence_does_not_suspect_distortion() {
        // Clean TX right around +20.5 dB SNR naturally measures ~-18.5 dB EVM (divergence +2.0 dB < 3.5 dB).
        let tq = TxQualityMonitor::new();
        for _ in 0..15 {
            assert!(!tq.record(Some(-18.5), GearId::G3, Some("W7AW"), Some(20.5)));
        }
        let st = tq.status();
        assert_eq!(st.reports, 15);
        assert_eq!(st.strong_reports, 0);
        assert!(!st.poor_suspected);
    }

    #[test]
    fn strong_path_poor_evm_triggers_distortion_warning_and_clears_on_better_report() {
        let tq = TxQualityMonitor::new();
        for _ in 0..(MIN_REPORTS_FOR_HINT - 1) {
            assert!(!tq.record(Some(-16.5), GearId::G4, Some("W7AW"), Some(23.5)));
        }
        assert!(!tq.status().poor_suspected);
        assert!(!tq.record(Some(-16.5), GearId::G4, Some("W7AW"), Some(23.5)));
        let st = tq.status();
        assert_eq!(st.strong_reports, MIN_REPORTS_FOR_HINT);
        assert!(st.poor_suspected);
        assert!(st.hint.as_deref().unwrap_or("").contains("may be distorting"));

        // One report better than -20 dB clears poor_suspected back to neutral.
        assert!(!tq.record(Some(-21.0), GearId::G4, Some("W7AW"), Some(25.0)));
        let st2 = tq.status();
        assert!(!st2.poor_suspected);
        assert!(st2.hint.as_deref().unwrap_or("").contains("Not yet confirmed"));
    }

    #[test]
    fn missing_snr_never_triggers_distortion_warning() {
        let tq = TxQualityMonitor::new();
        for _ in 0..MIN_REPORTS_FOR_HINT {
            assert!(!tq.record(Some(-16.5), GearId::G4, Some("W7AW"), None));
        }
        let st = tq.status();
        assert_eq!(st.reports, MIN_REPORTS_FOR_HINT);
        assert_eq!(st.strong_reports, 0);
        assert!(!st.poor_suspected);
        assert!(!st.is_poor_suspected());
        assert!(st.hint.as_deref().unwrap_or("").contains("Not yet confirmed"));
    }
}
