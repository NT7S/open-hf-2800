//! Pure-Rust, zero-dependency ML Adaptive Coding & Modulation (ACM) inference engine.
//!
//! Predicts per-gear next-burst RV0 and RV0+RV1 decode probabilities from causal physical-layer
//! measurements (`HarqRxResult`) and per-session rolling channel history (`RxChannelTracker`),
//! then selects the candidate gear maximizing expected renewal-reward IR-HARQ goodput subject to
//! deterministic survival and bandplan guardrails.
//!
//! Model weights live in `ml_acm_weights.rs` (generated offline by `tools/ml-acm/train_acm.py`
//! from physically simulated Watterson/QSB/QRN/CW-QRM/PA/IF-filter trajectories — strictly
//! disjoint from the 27 held-out `ohf-scorecard` scenarios).

use std::collections::VecDeque;

use ohf_phy::HarqRxResult;
use ohf_proto::GearId;
use serde::{Deserialize, Serialize};

use crate::acm::{GearProfile, GEAR_LADDER_LEGACY, NARROW_GEAR_LADDER, NARROW_GEAR_LADDER_LEGACY};
use crate::engine::NARROW_SNR_OFFSET_DB;

/// Number of causal input features fed into the compiled GBDT models.
pub const ML_ACM_NUM_FEATURES: usize = 28;

/// Human-readable feature names (exact order matching `extract_ml_features` and `train_acm.py`).
pub const ML_ACM_FEATURE_NAMES: [&str; ML_ACM_NUM_FEATURES] = [
    "est_snr_db",
    "evm_db",
    "snr_plus_evm",
    "delay_spread_ms",
    "doppler_coherence",
    "est_doppler_hz",
    "blanked_fraction",
    "cw_notched_bins",
    "h_span_db",
    "h_edge_rolloff_db",
    "h_std_db",
    "rx_payload_ok",
    "rx_rv",
    "snr_ewma",
    "evm_ewma",
    "snr_trend_db",
    "snr_std_recent",
    "evm_std_recent",
    "recent_rv0_rate",
    "recent_fail_rate",
    "dt_since_prev_sec",
    "narrow_only",
    "cand_gear_idx",
    "cand_min_snr_db",
    "snr_margin_vs_cand",
    "ewma_margin_vs_cand",
    "extended_narrow",
    "cand_net_bps",
];

/// Runtime ACM policy mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcmMode {
    /// Classic rule-based ACM (v0.6.0 exact behavior).
    #[default]
    Classic,
    /// Run ML predictor alongside Classic ACM and log `ml_rec_gear` / `ml_p_rv0` into `acm_step`,
    /// while executing Classic transitions unchanged.
    Shadow,
    /// Active ML-assisted ACM (GBDT channel predictor + deterministic safety guardrails).
    Ml,
}

impl AcmMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Shadow => "shadow",
            Self::Ml => "ml",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "classic" | "rule" | "rules" | "off" => Some(Self::Classic),
            "shadow" | "log" | "eval" => Some(Self::Shadow),
            "ml" | "active" | "on" => Some(Self::Ml),
            _ => None,
        }
    }
}

/// Compact compiled binary decision-tree node (12 bytes; `feature == 0xFF` marks a leaf).
#[derive(Debug, Clone, Copy)]
pub struct GbdtNode {
    /// Feature index `0..ML_ACM_NUM_FEATURES`, or `0xFF` for a leaf node.
    pub feature: u8,
    /// Split threshold (for internal nodes) or leaf contribution (for leaf nodes).
    pub value: f32,
    /// Child node index when `x[feature] <= value` (unused for leaf).
    pub left: u16,
    /// Child node index when `x[feature] > value` (unused for leaf).
    pub right: u16,
}

/// Compiled gradient-boosted binary classifier (`sigmoid(base_score + sum_t tree_t(x))`).
#[derive(Debug, Clone, Copy)]
pub struct GbdtModel {
    pub base_score: f32,
    /// `(start_idx, len)` slices into `nodes` for each tree in the ensemble.
    pub trees: &'static [(u32, u16)],
    pub nodes: &'static [GbdtNode],
}

impl GbdtModel {
    /// Evaluate raw log-odds margin for a feature vector.
    ///
    /// Uses checked slice/index lookups so even a caller-constructed malformed table can never panic.
    #[inline]
    pub fn predict_margin(&self, features: &[f32; ML_ACM_NUM_FEATURES]) -> f32 {
        let mut sum = self.base_score;
        for &(start, len) in self.trees {
            let Some(end) = (start as usize).checked_add(len as usize) else {
                continue;
            };
            let Some(slice) = self.nodes.get(start as usize..end) else {
                continue;
            };
            if slice.is_empty() {
                continue;
            }
            let mut idx = 0usize;
            // Bounded loop guarantees termination even if a table were malformed.
            for _ in 0..32 {
                let Some(&node) = slice.get(idx) else {
                    break;
                };
                if node.feature == 0xFF {
                    if node.value.is_finite() {
                        sum += node.value;
                    }
                    break;
                }
                let Some(&fval) = features.get(node.feature as usize) else {
                    break;
                };
                let next = if fval <= node.value {
                    node.left as usize
                } else {
                    node.right as usize
                };
                if next >= slice.len() {
                    break;
                }
                idx = next;
            }
        }
        sum
    }

    /// Evaluate calibrated probability in `(0.0, 1.0)`.
    #[inline]
    pub fn predict_proba(&self, features: &[f32; ML_ACM_NUM_FEATURES]) -> f32 {
        let margin = self.predict_margin(features);
        let z = if margin.is_finite() {
            margin.clamp(-20.0, 20.0)
        } else {
            0.0
        };
        1.0 / (1.0 + (-z).exp())
    }
}

#[allow(clippy::excessive_precision, clippy::approx_constant)]
mod weights {
    use super::{GbdtModel, GbdtNode};
    include!("ml_acm_weights.rs");
}
pub use weights::{ML_ACM_MODEL_VERSION, ML_ACM_RV01_MODEL, ML_ACM_RV0_MODEL};

/// Single causal observation stored by `RxChannelTracker` at the receiver.
#[derive(Debug, Clone, Copy)]
pub struct RxObs {
    pub t_sec: f64,
    pub snr_db: f32,
    pub evm_db: f32,
    pub payload_ok: bool,
    pub rv: u8,
}

/// Per-session rolling receiver channel history (strictly causal — updated only after RX).
#[derive(Debug, Clone)]
pub struct RxChannelTracker {
    history: VecDeque<RxObs>,
    snr_ewma: Option<f32>,
    evm_ewma: Option<f32>,
    last_t_sec: Option<f64>,
    ewma_alpha: f32,
}

impl Default for RxChannelTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl RxChannelTracker {
    const MAX_HIST: usize = 6;

    pub fn new() -> Self {
        Self {
            history: VecDeque::with_capacity(Self::MAX_HIST),
            snr_ewma: None,
            evm_ewma: None,
            last_t_sec: None,
            ewma_alpha: 0.35,
        }
    }

    pub fn reset(&mut self) {
        self.history.clear();
        self.snr_ewma = None;
        self.evm_ewma = None;
        self.last_t_sec = None;
    }

    pub fn len(&self) -> usize {
        self.history.len()
    }

    pub fn is_empty(&self) -> bool {
        self.history.is_empty()
    }

    /// Normalize `(est_snr_db, evm_db)` onto the session's active bandwidth scale
    /// (2500 Hz wide scale when `!use_narrow`, 400 Hz narrow scale when `use_narrow`).
    pub fn normalize_snr_evm(
        est_snr_db: f64,
        evm_db: f64,
        heard_narrow: bool,
        use_narrow: bool,
    ) -> (f32, f32) {
        let mut snr = if est_snr_db.is_finite() {
            est_snr_db
        } else {
            -10.0
        };
        let mut evm = if evm_db.is_finite() { evm_db } else { 0.0 };
        if use_narrow && !heard_narrow {
            snr += NARROW_SNR_OFFSET_DB;
            evm -= NARROW_SNR_OFFSET_DB;
        } else if !use_narrow && heard_narrow {
            snr -= NARROW_SNR_OFFSET_DB;
            evm += NARROW_SNR_OFFSET_DB;
        }
        (snr.clamp(-25.0, 45.0) as f32, evm.clamp(-40.0, 15.0) as f32)
    }

    /// Record a received burst from the active peer and return `(snr_ewma, evm_ewma, snr_trend,
    /// snr_std, evm_std, rv0_rate, fail_rate, dt_sec)` for feature extraction.
    pub fn observe(
        &mut self,
        t_sec: f64,
        rx: &HarqRxResult,
        use_narrow: bool,
    ) -> RxHistorySummary {
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let (snr, evm) = Self::normalize_snr_evm(rx.est_snr_db, rx.evm_db, heard_narrow, use_narrow);
        let prev_snr = self.history.back().map(|o| o.snr_db);
        let (safe_t, dt_sec) = if t_sec.is_finite() {
            let dt = self
                .last_t_sec
                .filter(|lt| lt.is_finite())
                .map(|lt| (t_sec - lt).clamp(0.0, 30.0) as f32)
                .unwrap_or(0.0);
            self.last_t_sec = Some(t_sec);
            (t_sec, dt)
        } else {
            (self.last_t_sec.unwrap_or(0.0), 0.0)
        };

        let snr_ewma = match self.snr_ewma {
            None => snr,
            Some(prev) => {
                let a = if rx.payload_ok && rx.rv == 0 && snr >= prev + 6.0 {
                    0.65
                } else {
                    self.ewma_alpha
                };
                (1.0 - a) * prev + a * snr
            }
        };
        self.snr_ewma = Some(snr_ewma);

        let evm_ewma = match self.evm_ewma {
            None => evm,
            Some(prev) => (1.0 - self.ewma_alpha) * prev + self.ewma_alpha * evm,
        };
        self.evm_ewma = Some(evm_ewma);

        if self.history.len() >= Self::MAX_HIST {
            self.history.pop_front();
        }
        self.history.push_back(RxObs {
            t_sec: safe_t,
            snr_db: snr,
            evm_db: evm,
            payload_ok: rx.payload_ok,
            rv: rx.rv,
        });

        let snr_trend_db = prev_snr
            .map(|p| (snr - p).clamp(-20.0, 20.0))
            .unwrap_or(0.0);
        let n = self.history.len() as f32;
        let (snr_std, evm_std) = if self.history.len() >= 2 {
            let mean_s: f32 = self.history.iter().map(|o| o.snr_db).sum::<f32>() / n;
            let mean_e: f32 = self.history.iter().map(|o| o.evm_db).sum::<f32>() / n;
            let var_s: f32 = self
                .history
                .iter()
                .map(|o| {
                    let d = o.snr_db - mean_s;
                    d * d
                })
                .sum::<f32>()
                / n;
            let var_e: f32 = self
                .history
                .iter()
                .map(|o| {
                    let d = o.evm_db - mean_e;
                    d * d
                })
                .sum::<f32>()
                / n;
            (var_s.sqrt(), var_e.sqrt())
        } else {
            (0.0, 0.0)
        };
        let rv0_cnt = self
            .history
            .iter()
            .filter(|o| o.payload_ok && o.rv == 0)
            .count() as f32;
        // Non-RV0 rate (HARQ repair or payload failure: `!payload_ok || rv >= 1`).
        // Matches `ohf-ml-datagen.rs` and `train_acm.py` feature `recent_fail_rate`.
        let fail_cnt = self
            .history
            .iter()
            .filter(|o| !o.payload_ok || o.rv >= 1)
            .count() as f32;

        RxHistorySummary {
            norm_snr_db: snr,
            norm_evm_db: evm,
            snr_ewma,
            evm_ewma,
            snr_trend_db,
            snr_std_recent: snr_std,
            evm_std_recent: evm_std,
            recent_rv0_rate: rv0_cnt / n.max(1.0),
            recent_fail_rate: fail_cnt / n.max(1.0),
            dt_since_prev_sec: dt_sec,
        }
    }
}

/// Causal rolling statistics computed by `RxChannelTracker::observe`.
#[derive(Debug, Clone, Copy)]
pub struct RxHistorySummary {
    pub norm_snr_db: f32,
    pub norm_evm_db: f32,
    pub snr_ewma: f32,
    pub evm_ewma: f32,
    pub snr_trend_db: f32,
    pub snr_std_recent: f32,
    pub evm_std_recent: f32,
    pub recent_rv0_rate: f32,
    pub recent_fail_rate: f32,
    pub dt_since_prev_sec: f32,
}

/// Compute `(span_db, edge_rolloff_db, std_db)` from the 16-bin `|H(f)|` profile.
pub fn h_profile_stats(h_db: &[f32]) -> (f32, f32, f32) {
    let vals: Vec<f32> = h_db.iter().copied().filter(|v| v.is_finite()).collect();
    if vals.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut mn = f32::INFINITY;
    let mut mx = f32::NEG_INFINITY;
    let mut sum = 0.0f32;
    for &v in &vals {
        if v < mn {
            mn = v;
        }
        if v > mx {
            mx = v;
        }
        sum += v;
    }
    let n = vals.len() as f32;
    let mean = sum / n;
    let var = vals.iter().map(|&v| (v - mean) * (v - mean)).sum::<f32>() / n;
    let span_raw = mx - mn;
    let span = if span_raw.is_finite() {
        span_raw.clamp(0.0, 40.0)
    } else {
        40.0
    };
    // Anchor outer/center bins to the original `h_db` spectrum indices (filtering non-finite
    // bins in-place) so a NaN bin never shifts the edge/center band boundaries.
    let edge_rolloff = if h_db.len() >= 8 {
        let len = h_db.len();
        let outer_bins = [h_db[0], h_db[1], h_db[len - 2], h_db[len - 1]];
        let outer_f: Vec<f32> = outer_bins.into_iter().filter(|v| v.is_finite()).collect();
        let c_lo = len / 4;
        let c_hi = len - c_lo;
        let center_f: Vec<f32> = h_db[c_lo..c_hi]
            .iter()
            .copied()
            .filter(|v| v.is_finite())
            .collect();
        if !outer_f.is_empty() && !center_f.is_empty() {
            let outer = outer_f.iter().sum::<f32>() / (outer_f.len() as f32);
            let center = center_f.iter().sum::<f32>() / (center_f.len() as f32);
            let diff = center - outer;
            if diff.is_finite() {
                diff.clamp(-20.0, 30.0)
            } else {
                0.0
            }
        } else {
            0.0
        }
    } else {
        0.0
    };
    let std_raw = var.sqrt();
    let std = if std_raw.is_finite() {
        std_raw.clamp(0.0, 20.0)
    } else {
        20.0
    };
    (span, edge_rolloff, std)
}

/// Extract the exact 28-element causal feature vector for `(rx, hist, candidate_gear)`.
pub fn extract_ml_features(
    rx: &HarqRxResult,
    hist: &RxHistorySummary,
    use_narrow: bool,
    extended_narrow: bool,
    cand_idx: usize,
    cand_profile: &GearProfile,
) -> [f32; ML_ACM_NUM_FEATURES] {
    let (h_span, h_edge, h_std) = h_profile_stats(&rx.ch_h_profile_db);
    let delay_ms = if rx.delay_spread_ms.is_finite() {
        rx.delay_spread_ms.clamp(0.0, 10.0) as f32
    } else {
        0.0
    };
    let dop_coh = if rx.doppler_coherence.is_finite() {
        rx.doppler_coherence.clamp(0.0, 1.0) as f32
    } else {
        1.0
    };
    let dop_hz = if rx.est_doppler_hz.is_finite() {
        rx.est_doppler_hz.clamp(0.0, 20.0) as f32
    } else {
        0.0
    };
    let blanked = if rx.blanked_fraction.is_finite() {
        rx.blanked_fraction.clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let cw_bins = (rx.cw_notched_bins as f32).clamp(0.0, 64.0);
    let cand_min_snr = cand_profile.min_snr_db as f32;
    let ext_narrow = use_narrow && extended_narrow;

    [
        hist.norm_snr_db,
        hist.norm_evm_db,
        (hist.norm_snr_db + hist.norm_evm_db).clamp(-20.0, 35.0),
        delay_ms,
        dop_coh,
        dop_hz,
        blanked,
        cw_bins,
        h_span,
        h_edge,
        h_std,
        if rx.payload_ok { 1.0 } else { 0.0 },
        (rx.rv as f32).clamp(0.0, 3.0),
        hist.snr_ewma,
        hist.evm_ewma,
        hist.snr_trend_db,
        hist.snr_std_recent,
        hist.evm_std_recent,
        hist.recent_rv0_rate,
        hist.recent_fail_rate,
        hist.dt_since_prev_sec,
        if use_narrow { 1.0 } else { 0.0 },
        cand_idx as f32,
        cand_min_snr,
        hist.norm_snr_db - cand_min_snr,
        hist.snr_ewma - cand_min_snr,
        if ext_narrow { 1.0 } else { 0.0 },
        cand_profile.net_bps as f32,
    ]
}

/// Full `DATA_BURST` (`max_subframes * max_chunk_bytes`) payload bytes and realistic v0.6.2
/// round-trip air + fast-turnaround + SACK cycle duration (seconds) for renewal-reward scoring.
fn expected_cycle_sec(gear: GearId, narrow_session: bool, extended_narrow: bool) -> (f64, f64) {
    // (full_burst_payload_bytes, single_rv0_round_trip_sec)
    // - Wide v0.6.2 uses FLAG_FAST_TURN (~0.45 s turnarounds + ~0.85 s G1/G2 SACK).
    // - Phase B narrow (extended_narrow = true) uses Compact Narrow Short-SACK (~1.54 s + ~0.9 s turn).
    // - Legacy narrow (extended_narrow = false) uses full N1 L2 SACK (~4.34 s + ~1.2 s turn).
    // Note: in a wide session, N1 carries extra narrow-bridge turnaround/fallback overhead
    // relative to wide G1, intentionally biasing wide sessions to prefer G1 when both decode.
    let ext_narrow = narrow_session && extended_narrow;
    match gear {
        GearId::G0 => {
            if ext_narrow {
                (112.0, 15.2)
            } else if narrow_session {
                (96.0, 17.5)
            } else {
                (48.0, 12.8)
            }
        }
        GearId::N0 => (304.0, 17.8),
        GearId::N1 => {
            if ext_narrow {
                (408.0, 17.6)
            } else if narrow_session {
                (384.0, 20.5)
            } else {
                (256.0, 11.4)
            }
        }
        GearId::N1H => (820.0, 18.2),
        GearId::N2 => (800.0, 20.8),
        GearId::N2H => (1440.0, 18.5),
        GearId::N3 => (1344.0, 22.0),
        GearId::N4 => (1920.0, 18.6),
        GearId::N5 => (2880.0, 18.6),
        GearId::G1 => (256.0, 4.9),
        GearId::G1H => (576.0, 5.2),
        GearId::G2 => (1024.0, 5.9),
        GearId::G3 => (1792.0, 5.3),
        GearId::G4 => (3200.0, 6.0),
        GearId::G5 => (4160.0, 5.9),
        GearId::G6 => (4800.0, 5.4),
        GearId::G7 => (6480.0, 6.1),
    }
}

/// Output of one receiver-side ML gear evaluation.
#[derive(Debug, Clone, Copy)]
pub struct MlAcmDecision {
    pub rec_gear: GearId,
    pub p_rv0: f32,
    pub p_rv01: f32,
    pub expected_goodput_bps: f32,
}

/// Evaluate all allowed candidate gears on the active ladder `[min_idx..=max_idx]` using the
/// compiled GBDT models and return the expected-goodput-optimal gear subject to survival guardrails.
/// (Wide sessions and legacy 4-rung narrow sessions; see [`ml_recommend_gear_ext`] for Phase B.)
pub fn ml_recommend_gear(
    rx: &HarqRxResult,
    hist: &RxHistorySummary,
    use_narrow: bool,
    min_idx: usize,
    max_idx: usize,
) -> MlAcmDecision {
    ml_recommend_gear_ext(rx, hist, use_narrow, false, min_idx, max_idx)
}

/// Evaluate all allowed candidate gears on the active ladder (`GEAR_LADDER`,
/// `NARROW_GEAR_LADDER_LEGACY`, or Phase B `NARROW_GEAR_LADDER` when `use_narrow && extended_narrow`).
pub fn ml_recommend_gear_ext(
    rx: &HarqRxResult,
    hist: &RxHistorySummary,
    use_narrow: bool,
    extended_narrow: bool,
    min_idx: usize,
    max_idx: usize,
) -> MlAcmDecision {
    ml_recommend_gear_with_models(
        &ML_ACM_RV0_MODEL,
        &ML_ACM_RV01_MODEL,
        rx,
        hist,
        use_narrow,
        extended_narrow,
        min_idx,
        max_idx,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn ml_recommend_gear_with_models(
    rv0_model: &GbdtModel,
    rv01_model: &GbdtModel,
    rx: &HarqRxResult,
    hist: &RxHistorySummary,
    use_narrow: bool,
    extended_narrow: bool,
    min_idx: usize,
    max_idx: usize,
) -> MlAcmDecision {
    let ext_narrow = use_narrow && extended_narrow;
    let ladder: &[GearProfile] = if use_narrow {
        if ext_narrow {
            &NARROW_GEAR_LADDER
        } else {
            &NARROW_GEAR_LADDER_LEGACY
        }
    } else {
        // gbdt-v2 was trained on the 9-rung legacy wide ladder (`cand_gear_idx` 0..=8);
        // keep indexing aligned until Wave 1 PR 3 retrains `gbdt-v3` with `G1H`.
        &GEAR_LADDER_LEGACY
    };
    let lo = min_idx.min(ladder.len() - 1);
    let hi = max_idx.min(ladder.len() - 1).max(lo);

    // Hard physical safety guardrail: delay spread >= 3.25 ms exceeds the v0.6.2 wide 6.25 ms
    // equalizer horizon (same invariant as Classic ACM's long-path echo narrow hold in `engine.rs`).
    let mut eff_hi = hi;
    if !use_narrow && rx.delay_spread_ms.is_finite() && rx.delay_spread_ms >= 3.25 {
        if let Some(n1_i) = ladder.iter().position(|g| g.gear_id == GearId::N1) {
            eff_hi = eff_hi.min(n1_i.max(lo));
        } else {
            eff_hi = lo;
        }
    }

    let mut best_safe: Option<(usize, f64, f32, f32)> = None;

    for (idx, gp) in ladder.iter().enumerate().take(eff_hi + 1).skip(lo) {
        let feats = extract_ml_features(rx, hist, use_narrow, ext_narrow, idx, gp);
        let p0_raw = rv0_model.predict_proba(&feats);
        let p0 = if p0_raw.is_finite() {
            p0_raw.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let p01_raw = rv01_model.predict_proba(&feats);
        let p01 = if p01_raw.is_finite() {
            p01_raw.max(p0).min(1.0)
        } else {
            p0
        };

        let (bytes, t0) = expected_cycle_sec(gp.gear_id, use_narrow, ext_narrow);
        let p_fail = (1.0 - p01 as f64).max(0.0);
        // Renewal-reward expected goodput (bps): Type-II IR-HARQ RV1 sends punctured incremental
        // redundancy (~0.58x air time + SACK/turnaround ≈ 0.65 * t0 across wide & Phase B narrow),
        // while RV2+/timeout failures still carry a steep penalty to avoid link-drop cliffs.
        let exp_time = t0 + (1.0 - p0 as f64) * (0.65 * t0) + p_fail * (1.8 * t0 + 4.5);
        let exp_bps = (bytes * 8.0 * (p01 as f64)) / exp_time.max(0.5);

        // Survival guardrail: require solid RV0+RV1 reliability and non-trivial RV0 chance
        // for any gear above the floor (`lo`), calibrated for full multi-subframe `DATA_BURST`
        // probabilities. `idx == lo` is always eligible.
        let safe = idx == lo || (p01 >= 0.60 && p0 >= 0.25);
        if safe && best_safe.is_none_or(|(_, b, _, _)| exp_bps > b) {
            best_safe = Some((idx, exp_bps, p0, p01));
        }
    }

    let (chosen_idx, exp_bps, p0, p01) = best_safe.unwrap_or((lo, 0.0, 0.5, 0.5));
    MlAcmDecision {
        rec_gear: ladder[chosen_idx].gear_id,
        p_rv0: p0,
        p_rv01: p01,
        expected_goodput_bps: exp_bps as f32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_rx(
        snr: f64,
        evm: f64,
        tau_ms: f64,
        coh: f64,
        blanked: f64,
        cw_notches: usize,
        h_prof: Vec<f32>,
    ) -> HarqRxResult {
        HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: tau_ms,
            doppler_coherence: coh,
            est_doppler_hz: if coh < 0.99 { (1.0 - coh) * 20.0 } else { 0.0 },
            ch_h_profile_db: h_prof,
            est_noise_var: 0.01,
            blanked_fraction: blanked,
            cw_notched_bins: cw_notches,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        }
    }

    #[test]
    fn trained_gbdt_orders_clean_high_snr_above_weak_and_respects_guardrails() {
        assert_ne!(ML_ACM_MODEL_VERSION, "stub-v0");
        assert!(!ML_ACM_RV0_MODEL.trees.is_empty());
        assert!(!ML_ACM_RV01_MODEL.trees.is_empty());

        // 1. Clean +28 dB AWGN / DPD -> picks high APSK gear (G6/G7) with high confidence.
        let mut tr_hi = RxChannelTracker::new();
        let rx_hi = make_rx(28.0, -28.0, 0.0, 1.0, 0.0, 0, vec![0.0; 16]);
        let h_hi = tr_hi.observe(1.0, &rx_hi, false);
        let d_hi = ml_recommend_gear(&rx_hi, &h_hi, false, 0, GEAR_LADDER_LEGACY.len() - 1);
        assert!(
            matches!(d_hi.rec_gear, GearId::G6 | GearId::G7),
            "expected G6/G7 at +28 dB clean, got {:?}",
            d_hi
        );
        assert!(
            d_hi.p_rv0 > 0.65 && d_hi.p_rv01 > 0.85,
            "expected high RV0/RV01 confidence at +28 dB: {d_hi:?}"
        );

        // 2. Weak -4 dB channel -> picks survival floor (G0/N1).
        let mut tr_lo = RxChannelTracker::new();
        let rx_lo = make_rx(-4.0, 2.0, 0.5, 0.95, 0.0, 0, vec![0.0; 16]);
        let h_lo = tr_lo.observe(1.0, &rx_lo, false);
        let d_lo = ml_recommend_gear(&rx_lo, &h_lo, false, 0, GEAR_LADDER_LEGACY.len() - 1);
        assert!(
            matches!(d_lo.rec_gear, GearId::G0 | GearId::N1),
            "expected G0/N1 at -4 dB, got {:?}",
            d_lo
        );

        // 3. Long-path echo (>= 3.25 ms) hard guardrail holds narrow (G0/N1) even at +20 dB.
        let mut tr_lp = RxChannelTracker::new();
        let rx_lp = make_rx(20.0, -14.0, 3.5, 0.96, 0.0, 0, vec![0.0; 16]);
        let h_lp = tr_lp.observe(1.0, &rx_lp, false);
        let d_lp = ml_recommend_gear(&rx_lp, &h_lp, false, 0, GEAR_LADDER_LEGACY.len() - 1);
        assert!(
            matches!(d_lp.rec_gear, GearId::G0 | GearId::N1),
            "long-path 3.5 ms echo must hold G0/N1, got {:?}",
            d_lp
        );

        // 4. Bandplan min/max bounds are never violated.
        let d_capped = ml_recommend_gear(&rx_hi, &h_hi, false, 2, 4); // G1..G3 only
        assert!(
            matches!(d_capped.rec_gear, GearId::G1 | GearId::G2 | GearId::G3),
            "must respect max_idx=4 (G3), got {:?}",
            d_capped
        );

        // 5. Legacy narrow-only session stays on legacy narrow ladder (G0..N3).
        let mut tr_n = RxChannelTracker::new();
        let h_n = tr_n.observe(1.0, &rx_hi, true);
        let d_n = ml_recommend_gear(&rx_hi, &h_n, true, 0, NARROW_GEAR_LADDER_LEGACY.len() - 1);
        assert!(d_n.rec_gear.is_narrow(), "narrow_only must return narrow gear: {d_n:?}");
        assert_eq!(d_n.rec_gear, GearId::N3);

        // 6. Phase B narrow-only session (`extended_narrow = true`) reaches N5 at high clean SNR
        //    and holds G0/N0 at weak SNR.
        let d_pb_hi = ml_recommend_gear_ext(&rx_hi, &h_n, true, true, 0, NARROW_GEAR_LADDER.len() - 1);
        assert!(
            matches!(d_pb_hi.rec_gear, GearId::N4 | GearId::N5),
            "Phase B narrow at high clean SNR should pick N4/N5, got {:?}",
            d_pb_hi
        );
        let mut tr_pb_lo = RxChannelTracker::new();
        // `make_rx` has `header: None` (wide-scale SNR), so -10 dB wide -> ~-2 dB in 400 Hz narrow.
        let rx_pb_lo = make_rx(-10.0, 4.0, 0.5, 0.96, 0.0, 0, vec![0.0; 16]);
        let h_pb_lo = tr_pb_lo.observe(1.0, &rx_pb_lo, true);
        let d_pb_lo = ml_recommend_gear_ext(&rx_pb_lo, &h_pb_lo, true, true, 0, NARROW_GEAR_LADDER.len() - 1);
        assert!(
            matches!(d_pb_lo.rec_gear, GearId::G0 | GearId::N0 | GearId::N1),
            "Phase B narrow at weak SNR (-2 dB narrow) should hold survival floor (G0/N0/N1), got {:?}",
            d_pb_lo
        );
    }

    #[test]
    fn h_profile_stats_detects_if_edge_rolloff() {
        let mut prof = vec![0.0f32; 16];
        prof[0] = -12.0;
        prof[1] = -9.0;
        prof[14] = -10.0;
        prof[15] = -14.0;
        let (span, edge, std) = h_profile_stats(&prof);
        assert!(span >= 13.9);
        assert!(edge >= 10.0, "expected strong edge rolloff, got {edge}");
        assert!(std > 3.0);
    }

    #[test]
    fn malformed_gbdt_and_nan_timestamps_do_not_panic_or_poison_tracker() {
        static BAD_TREES: &[(u32, u16)] = &[
            (0, 10),   // out-of-bounds slice
            (0, 2),    // invalid feature index 200
            (u32::MAX, 5), // u32 overflow on start+len
        ];
        static BAD_NODES: &[GbdtNode] = &[
            GbdtNode {
                feature: 200,
                value: 0.0,
                left: 1,
                right: 1,
            },
            GbdtNode {
                feature: 0xFF,
                value: f32::NAN,
                left: 0,
                right: 0,
            },
        ];
        let bad_model = GbdtModel {
            base_score: 0.0,
            trees: BAD_TREES,
            nodes: BAD_NODES,
        };
        let feats = [0.0f32; ML_ACM_NUM_FEATURES];
        let p = bad_model.predict_proba(&feats);
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));

        let mut tr = RxChannelTracker::new();
        let rx = make_rx(18.0, -18.0, 0.2, 0.99, 0.0, 0, vec![0.0; 16]);
        let h1 = tr.observe(10.0, &rx, false);
        assert_eq!(h1.dt_since_prev_sec, 0.0);
        let h_nan = tr.observe(f64::NAN, &rx, false);
        assert_eq!(h_nan.dt_since_prev_sec, 0.0);
        let h2 = tr.observe(16.0, &rx, false);
        assert!(
            (h2.dt_since_prev_sec - 6.0).abs() < 1e-4,
            "NaN timestamp must not poison last_t_sec: got {}",
            h2.dt_since_prev_sec
        );
    }

    #[test]
    #[allow(clippy::excessive_precision)]
    fn rust_f32_gbdt_evaluator_matches_sklearn_validation_fixtures() {
        // Exact validation rows + float64 scikit-learn `predict_proba` outputs from
        // `train_acm.py` on the same training dataset that produced `ml_acm_weights.rs`.
        let fixtures: [([f32; ML_ACM_NUM_FEATURES], f32, f32); 6] = [
            (
                [18.22033, -9.56345, 8.65687, 0.49488, 0.66784, 5.36289, 0.00000, 1.00000, 7.90000, 3.05000, 1.86983, 1.00000, 0.00000, 18.22033, -9.56345, 0.00000, 0.00000, 0.00000, 1.00000, 0.00000, 0.00000, 0.00000, 0.00000, -10.00000, 28.22033, 28.22033, 0.00000, 80.00000],
                0.824796_f32,
                0.711015_f32,
            ),
            (
                [3.43420, -3.98893, -0.55472, 0.00000, 1.00000, 0.00000, 0.00000, 0.00000, 1.10000, -0.13750, 0.32590, 0.00000, 0.00000, 3.76263, -3.86271, -0.56654, 0.28117, 0.21458, 0.80000, 0.20000, 19.88393, 1.00000, 4.00000, 11.40000, -7.96580, -7.63737, 1.00000, 762.00000],
                0.013111_f32,
                0.021748_f32,
            ),
            (
                [24.88494, -20.18948, 4.69546, 1.25659, 0.91225, 2.55786, 0.00175, 0.00000, 1.50000, -0.02500, 0.55099, 1.00000, 0.00000, 24.72311, -20.07145, -0.89121, 0.93397, 1.31949, 0.83333, 0.16667, 7.31398, 0.00000, 2.00000, -2.00000, 26.88494, 26.72311, 0.00000, 600.00000],
                0.986407_f32,
                0.989974_f32,
            ),
            (
                [20.42638, -16.18160, 4.24478, 0.49736, 0.96037, 1.69731, 0.00000, 0.00000, 2.80000, 0.38750, 0.76883, 1.00000, 0.00000, 19.24856, -13.63193, 3.87238, 3.52859, 4.07173, 0.80000, 0.20000, 6.40752, 0.00000, 2.00000, -2.00000, 22.42638, 21.24856, 0.00000, 600.00000],
                0.987897_f32,
                0.990520_f32,
            ),
            (
                [16.25942, -14.65896, 1.60046, 2.00044, 0.97471, 1.35089, 0.00000, 0.00000, 6.80000, 0.55000, 2.11538, 1.00000, 0.00000, 16.35923, -12.21020, -0.15356, 0.07678, 1.88366, 1.00000, 0.00000, 7.06652, 0.00000, 0.00000, -10.00000, 26.25942, 26.35923, 0.00000, 80.00000],
                0.988076_f32,
                0.989816_f32,
            ),
            (
                [-4.04303, 6.17390, 2.13087, 1.24191, 0.99875, 0.15904, 0.00000, 0.00000, 13.20000, -1.18750, 4.20548, 1.00000, 1.00000, -6.05025, 9.30172, 3.11874, 1.45918, 2.29443, 0.33333, 0.66667, 13.79348, 0.00000, 2.00000, -2.00000, -2.04303, -4.05025, 0.00000, 600.00000],
                0.032806_f32,
                0.115941_f32,
            ),
        ];
        for (i, (feats, exp_p0, exp_p01)) in fixtures.iter().enumerate() {
            let got_p0 = ML_ACM_RV0_MODEL.predict_proba(feats);
            let got_p01 = ML_ACM_RV01_MODEL.predict_proba(feats);
            assert!(
                (got_p0 - exp_p0).abs() < 1e-4,
                "row {i} rv0 parity mismatch: rust={got_p0:.6} sklearn={exp_p0:.6}"
            );
            assert!(
                (got_p01 - exp_p01).abs() < 1e-4,
                "row {i} rv01 parity mismatch: rust={got_p01:.6} sklearn={exp_p01:.6}"
            );
        }
    }

    #[test]
    fn survival_guardrail_rejects_below_threshold_gears_and_dt_sensitivity_is_bounded() {
        let logit = |p: f32| (p / (1.0 - p)).ln();
        let const_model = |p: f32| GbdtModel {
            base_score: logit(p),
            trees: &[],
            nodes: &[],
        };
        let mut tr = RxChannelTracker::new();
        let rx = make_rx(20.0, -20.0, 0.0, 1.0, 0.0, 0, vec![0.0; 16]);
        let hist = tr.observe(1.0, &rx, false);

        // p01 = 0.59 (< 0.60) must reject every gear above floor (`lo = 0` -> G0)
        let d_low_p01 = ml_recommend_gear_with_models(
            &const_model(0.50),
            &const_model(0.59),
            &rx,
            &hist,
            false,
            false,
            0,
            GEAR_LADDER_LEGACY.len() - 1,
        );
        assert_eq!(d_low_p01.rec_gear, GearId::G0);

        // p0 = 0.24 (< 0.25) must reject every gear above floor (`lo = 2` -> G1)
        let d_low_p0 = ml_recommend_gear_with_models(
            &const_model(0.24),
            &const_model(0.80),
            &rx,
            &hist,
            false,
            false,
            2,
            GEAR_LADDER_LEGACY.len() - 1,
        );
        assert_eq!(d_low_p0.rec_gear, GearId::G1);

        // Just above both thresholds (p0=0.26, p01=0.61) allows non-floor gears (G7 highest bps)
        let d_ok = ml_recommend_gear_with_models(
            &const_model(0.26),
            &const_model(0.61),
            &rx,
            &hist,
            false,
            false,
            0,
            GEAR_LADDER_LEGACY.len() - 1,
        );
        assert_eq!(d_ok.rec_gear, GearId::G7);

        // Phase B narrow (`extended_narrow = true`) allows up to N5 when above thresholds.
        let d_pb = ml_recommend_gear_with_models(
            &const_model(0.80),
            &const_model(0.95),
            &rx,
            &hist,
            true,
            true,
            0,
            NARROW_GEAR_LADDER.len() - 1,
        );
        assert_eq!(d_pb.rec_gear, GearId::N5);

        // Identical PHY features across dt = 0.2, 8.0, 20.0 s must not jump by more than 1 rung.
        let mut idxs = Vec::new();
        for dt in [0.2f32, 8.0, 20.0] {
            let mut h = hist;
            h.dt_since_prev_sec = dt;
            let d = ml_recommend_gear(&rx, &h, false, 0, GEAR_LADDER_LEGACY.len() - 1);
            let idx = GEAR_LADDER_LEGACY
                .iter()
                .position(|g| g.gear_id == d.rec_gear)
                .unwrap();
            idxs.push(idx);
        }
        let spread = idxs.iter().max().unwrap() - idxs.iter().min().unwrap();
        assert!(
            spread <= 1,
            "dt sensitivity spread exceeded 1 rung across 0.2/8/20s: idxs={idxs:?}"
        );
    }
}
