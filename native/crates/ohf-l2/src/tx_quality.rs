//! Transmitter cleanliness check from peer-reported EVM on wide bursts (`docs/13-spectrum-results.md`).
//!
//! Direct port of `modem/open_hf_l2/tx_quality.py`.

use std::sync::Mutex;

use chrono::Utc;
use ohf_proto::{GearId, TxCheckStatus};

pub const CLEAN_EVM_DB: f64 = -26.0;
pub const POOR_EVM_DB: f64 = -20.0;
pub const MIN_REPORTS_FOR_HINT: u64 = 10;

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

    /// Add one peer EVM report for a burst we sent in `gear`.
    /// Returns `true` if this report is the first to confirm the transmitter clean (`<= -26 dB`).
    pub fn record(&self, evm_db: Option<f64>, gear: GearId, peer: Option<&str>) -> bool {
        if !gear.is_wide() {
            return false;
        }
        let Some(evm) = evm_db else {
            return false;
        };
        if !(-64.0 < evm && evm < 0.0) {
            return false;
        }
        let mut g = self.inner.lock().unwrap();
        let was_confirmed = g.best.as_ref().is_some_and(|b| b.evm_db <= CLEAN_EVM_DB);
        g.reports += 1;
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
                best_evm_db: None,
                best_peer: None,
                best_gear: None,
                best_utc: None,
                hint: None,
            };
        };
        let confirmed = best.evm_db <= CLEAN_EVM_DB;
        let state = if confirmed {
            "confirmed"
        } else {
            "not_confirmed"
        };
        let hint = if confirmed {
            None
        } else if g.reports >= MIN_REPORTS_FOR_HINT && best.evm_db > POOR_EVM_DB {
            Some(format!(
                "No peer has measured your signal better than {:.0} dB EVM. If the other stations hear you strongly, your transmitter may be distorting: lower the radio's drive (USB MOD level) or check for RF feedback.",
                POOR_EVM_DB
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
            best_evm_db: Some(((best.evm_db * 10.0).round() / 10.0) as f32),
            best_peer: best.peer.clone(),
            best_gear: Some(best.gear_id.as_str().to_owned()),
            best_utc: Some(best.utc.clone()),
            hint,
        }
    }
}
