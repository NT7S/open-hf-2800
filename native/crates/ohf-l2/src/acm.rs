//! Closed-Loop Adaptive Coding & Modulation (ACM) controller for open-hf-2800 gears `G0`–`G7` / `N1`–`N3`.
//!
//! Direct port of `modem/open_hf_l2/acm.py`.

use ohf_proto::GearId;

/// Operational ACM thresholds, PHY rates, and burst-aggregation limits for each gear.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GearProfile {
    pub gear_id: GearId,
    pub narrow_mode: bool,
    pub net_bps: u32,
    pub min_snr_db: f64,
    pub upshift_snr_db: f64,
    pub max_chunk_bytes: usize,
    pub max_subframes: usize,
}

pub const GEAR_LADDER: [GearProfile; 8] = [
    GearProfile { gear_id: GearId::G0, narrow_mode: true,  net_bps: 80,    min_snr_db: -10.0, upshift_snr_db: -99.0, max_chunk_bytes: 48,   max_subframes: 1 },
    GearProfile { gear_id: GearId::G1, narrow_mode: false, net_bps: 600,   min_snr_db: -2.0,  upshift_snr_db: 0.0,   max_chunk_bytes: 128,  max_subframes: 2 },
    GearProfile { gear_id: GearId::G2, narrow_mode: false, net_bps: 1800,  min_snr_db: 4.5,   upshift_snr_db: 6.5,   max_chunk_bytes: 256,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G3, narrow_mode: false, net_bps: 3600,  min_snr_db: 10.0,  upshift_snr_db: 12.0,  max_chunk_bytes: 448,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G4, narrow_mode: false, net_bps: 5400,  min_snr_db: 14.5,  upshift_snr_db: 16.5,  max_chunk_bytes: 640,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G5, narrow_mode: false, net_bps: 7500,  min_snr_db: 18.5,  upshift_snr_db: 20.5,  max_chunk_bytes: 832,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G6, narrow_mode: false, net_bps: 9000,  min_snr_db: 21.5,  upshift_snr_db: 23.0,  max_chunk_bytes: 960,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G7, narrow_mode: false, net_bps: 10500, min_snr_db: 24.0,  upshift_snr_db: 25.5,  max_chunk_bytes: 1080, max_subframes: 6 },
];

pub const NARROW_GEAR_LADDER: [GearProfile; 4] = [
    GearProfile { gear_id: GearId::G0, narrow_mode: true, net_bps: 80,  min_snr_db: 0.0,  upshift_snr_db: -99.0, max_chunk_bytes: 48,  max_subframes: 1 },
    GearProfile { gear_id: GearId::N1, narrow_mode: true, net_bps: 240, min_snr_db: 5.0,  upshift_snr_db: 6.5,   max_chunk_bytes: 96,  max_subframes: 1 },
    GearProfile { gear_id: GearId::N2, narrow_mode: true, net_bps: 480, min_snr_db: 10.0, upshift_snr_db: 11.5,  max_chunk_bytes: 160, max_subframes: 2 },
    GearProfile { gear_id: GearId::N3, narrow_mode: true, net_bps: 720, min_snr_db: 14.0, upshift_snr_db: 15.5,  max_chunk_bytes: 224, max_subframes: 2 },
];

pub fn gear_profile(gear: GearId) -> GearProfile {
    match gear {
        GearId::G0 => NARROW_GEAR_LADDER[0],
        GearId::G1 => GEAR_LADDER[1],
        GearId::G2 => GEAR_LADDER[2],
        GearId::G3 => GEAR_LADDER[3],
        GearId::G4 => GEAR_LADDER[4],
        GearId::G5 => GEAR_LADDER[5],
        GearId::G6 => GEAR_LADDER[6],
        GearId::G7 => GEAR_LADDER[7],
        GearId::N1 => NARROW_GEAR_LADDER[1],
        GearId::N2 => NARROW_GEAR_LADDER[2],
        GearId::N3 => NARROW_GEAR_LADDER[3],
    }
}

/// Recommend best 500 Hz Narrow gear (`G0`, `N1`–`N3`) for a measured SNR/EVM.
pub fn recommend_narrow_gear_for_snr(snr_db: f64, evm_db: Option<f64>) -> GearId {
    let mut eff_snr = snr_db;
    if let Some(evm) = evm_db {
        if evm < -1.0 {
            eff_snr = eff_snr.min(-evm + 1.5);
        }
    }
    let mut best = NARROW_GEAR_LADDER[0].gear_id;
    for gp in &NARROW_GEAR_LADDER {
        if eff_snr >= gp.upshift_snr_db {
            best = gp.gear_id;
        }
    }
    best
}

/// Closed-loop ACM state machine with asymmetric hysteresis and HARQ feedback.
#[derive(Debug, Clone)]
pub struct AcmController {
    pub narrow_only: bool,
    pub min_idx: usize,
    pub max_idx: usize,
    pub current_idx: usize,
    pub ewma_alpha: f64,
    pub snr_ewma_db: Option<f64>,
    pub evm_ewma_db: Option<f64>,
    pub consecutive_rv0_acks: u32,
    pub consecutive_failures: u32,
}

impl AcmController {
    pub fn new(
        initial_gear: GearId,
        min_gear: GearId,
        max_gear: GearId,
        allow_narrow_fallback: bool,
        narrow_only: bool,
        ewma_alpha: f64,
    ) -> Self {
        let ladder: &[GearProfile] = if narrow_only {
            &NARROW_GEAR_LADDER
        } else {
            &GEAR_LADDER
        };
        let find_idx = |g: GearId| ladder.iter().position(|p| p.gear_id == g);

        let (min_idx, max_idx, current_idx) = if narrow_only {
            let min_i = find_idx(min_gear).unwrap_or(0);
            let max_i = find_idx(max_gear).unwrap_or(NARROW_GEAR_LADDER.len() - 1);
            let init_i = find_idx(initial_gear).unwrap_or(1); // N1
            (min_i, max_i.max(min_i), init_i.clamp(min_i, max_i.max(min_i)))
        } else {
            let raw_min = find_idx(min_gear).unwrap_or(0);
            let min_i = if allow_narrow_fallback {
                raw_min
            } else {
                raw_min.max(1)
            };
            let max_i = find_idx(max_gear).unwrap_or(GEAR_LADDER.len() - 1).max(min_i);
            let init_i = find_idx(initial_gear).unwrap_or(2).clamp(min_i, max_i);
            (min_i, max_i, init_i)
        };

        Self {
            narrow_only,
            min_idx,
            max_idx,
            current_idx,
            ewma_alpha,
            snr_ewma_db: None,
            evm_ewma_db: None,
            consecutive_rv0_acks: 0,
            consecutive_failures: 0,
        }
    }

    pub fn ladder(&self) -> &'static [GearProfile] {
        if self.narrow_only {
            &NARROW_GEAR_LADDER
        } else {
            &GEAR_LADDER
        }
    }

    pub fn index_of(&self, gear: GearId) -> Option<usize> {
        self.ladder().iter().position(|p| p.gear_id == gear)
    }

    pub fn current_gear(&self) -> GearProfile {
        self.ladder()[self.current_idx]
    }

    pub fn set_gear(&mut self, gear: GearId) -> bool {
        if let Some(idx) = self.index_of(gear) {
            self.current_idx = idx.clamp(self.min_idx, self.max_idx);
            true
        } else {
            false
        }
    }

    pub fn reset_to(&mut self, gear: GearId) {
        self.set_gear(gear);
        self.snr_ewma_db = None;
        self.evm_ewma_db = None;
        self.consecutive_rv0_acks = 0;
        self.consecutive_failures = 0;
    }

    /// Compute receiver-side recommended TX gear given measured link SNR & EVM.
    pub fn recommend_gear_for_snr(&self, snr_db: f64, evm_db: Option<f64>) -> GearId {
        let mut eff_snr = snr_db;
        if let Some(evm) = evm_db {
            if evm < -1.0 {
                eff_snr = eff_snr.min(-evm + 1.5);
            }
        }
        let ladder = self.ladder();
        let mut best = self.min_idx;
        for (idx, gp) in ladder
            .iter()
            .enumerate()
            .take(self.max_idx + 1)
            .skip(self.min_idx)
        {
            if eff_snr >= gp.upshift_snr_db {
                best = idx;
            }
        }
        ladder[best].gear_id
    }

    /// Update local TX gear from peer SACK/NACK telemetry and HARQ outcome.
    pub fn update_from_feedback(
        &mut self,
        rx_snr_db: Option<f64>,
        rx_evm_db: Option<f64>,
        peer_recommended_gear: Option<GearId>,
        acked: bool,
        rv_used: u8,
    ) -> GearId {
        if let Some(snr) = rx_snr_db {
            self.snr_ewma_db = Some(match self.snr_ewma_db {
                None => snr,
                Some(prev) => (1.0 - self.ewma_alpha) * prev + self.ewma_alpha * snr,
            });
        }
        if let Some(evm) = rx_evm_db {
            if evm < 0.0 {
                self.evm_ewma_db = Some(match self.evm_ewma_db {
                    None => evm,
                    Some(prev) => (1.0 - self.ewma_alpha) * prev + self.ewma_alpha * evm,
                });
            }
        }

        if !acked {
            self.consecutive_rv0_acks = 0;
            self.consecutive_failures += 1;
            if self.consecutive_failures == 1 {
                let step = if self.current_idx.saturating_sub(self.min_idx) >= 3 {
                    2
                } else {
                    1
                };
                self.current_idx = self.current_idx.saturating_sub(step).max(self.min_idx);
            } else if self.consecutive_failures == 2
                && self.current_idx.saturating_sub(self.min_idx) > 1
            {
                self.current_idx = (self.current_idx - 1).min(self.min_idx + 1);
            } else {
                self.current_idx = self.min_idx;
            }
            return self.current_gear().gear_id;
        }

        self.consecutive_failures = 0;
        if rv_used >= 2 {
            self.consecutive_rv0_acks = 0;
            self.current_idx = self.current_idx.saturating_sub(1).max(self.min_idx);
            return self.current_gear().gear_id;
        }
        if rv_used == 1 {
            self.consecutive_rv0_acks = 0;
            return self.current_gear().gear_id;
        }

        self.consecutive_rv0_acks += 1;

        let mut target_idx = self.current_idx;
        if let Some(peer_g) = peer_recommended_gear {
            if let Some(idx) = self.index_of(peer_g) {
                target_idx = idx;
            }
        } else if let Some(snr_e) = self.snr_ewma_db {
            let rec = self.recommend_gear_for_snr(snr_e, self.evm_ewma_db);
            if let Some(idx) = self.index_of(rec) {
                target_idx = idx;
            }
        }
        target_idx = target_idx.clamp(self.min_idx, self.max_idx);

        if target_idx < self.current_idx {
            self.current_idx = target_idx;
            self.consecutive_rv0_acks = 0;
        } else if target_idx > self.current_idx && self.consecutive_rv0_acks >= 2 {
            let ladder = self.ladder();
            let big_headroom = target_idx >= self.current_idx + 3
                && self.snr_ewma_db.is_some_and(|s| {
                    self.current_idx + 2 < ladder.len()
                        && s >= ladder[self.current_idx + 2].upshift_snr_db + 2.0
                });
            let step = if big_headroom { 2 } else { 1 };
            self.current_idx = (self.current_idx + step).min(target_idx);
            self.consecutive_rv0_acks = 0;
        }

        self.current_gear().gear_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acm_upshifts_after_consecutive_clean_acks_and_downshifts_immediately_on_failure() {
        let mut acm = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(acm.current_gear().gear_id, GearId::G2);

        // First clean ACK with high SNR recommendation should not jump immediately (hysteresis = 2)
        let g1 = acm.update_from_feedback(Some(22.0), Some(-28.0), Some(GearId::G6), true, 0);
        assert_eq!(g1, GearId::G2);
        // Second consecutive clean ACK climbs
        let g2 = acm.update_from_feedback(Some(22.0), Some(-28.0), Some(GearId::G6), true, 0);
        assert!(g2 as u8 > GearId::G2 as u8);

        // Single timeout failure steps down immediately
        let before = acm.current_idx;
        let g_fail = acm.update_from_feedback(None, None, None, false, 0);
        assert!(acm.current_idx < before);
        assert_eq!(g_fail, acm.current_gear().gear_id);
    }

    #[test]
    fn narrow_acm_stays_within_narrow_ladder_and_evm_caps_recommendation() {
        let mut acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert!(acm.current_gear().gear_id.is_narrow());
        // Wide gear recommendations are ignored on narrow ladder
        acm.update_from_feedback(Some(25.0), Some(-28.0), Some(GearId::G7), true, 0);
        acm.update_from_feedback(Some(25.0), Some(-28.0), Some(GearId::G7), true, 0);
        assert!(acm.current_gear().gear_id.is_narrow());

        // High SNR but poor EVM (-10 dB) must cap narrow recommendation below N3
        let rec = recommend_narrow_gear_for_snr(24.0, Some(-10.0));
        assert_ne!(rec, GearId::N3);
        assert_eq!(recommend_narrow_gear_for_snr(24.0, Some(-28.0)), GearId::N3);
    }
}
