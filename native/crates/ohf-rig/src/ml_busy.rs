//! Pure-Rust compiled GBDT Channel-Busy Classifier (`busy-gbdt-v1`, zero runtime ML dependencies).
//!
//! Operates directly on 24 strictly causal, level-invariant spectral and temporal features computed
//! inside [`crate::busy::ChannelBusyDetector::process_frame`], with three selectable policies:
//! - [`BusyMlMode::Classic`] (default): unchanged `fix11` rule-based detector.
//! - [`BusyMlMode::Shadow`]: runs GBDT inference alongside `fix11` and logs predictions into
//!   `busy_snapshot` telemetry while keeping on-air BUSY decisions bit-identical to Classic.
//! - [`BusyMlMode::Ml`]: active GBDT classifier with deterministic strong-signal and cold-start
//!   safety guardrails plus smooth sensitivity-offset integration.

use std::collections::VecDeque;

/// Number of strictly causal, level-invariant features per BUSY detector hop.
pub const ML_BUSY_NUM_FEATURES: usize = 24;

/// Exact feature schema shared across live `ChannelBusyDetector`, `ohf-busy-datagen`, and
/// `tools/ml-busy/train_busy.py`.
pub const ML_BUSY_FEATURE_NAMES: [&str; ML_BUSY_NUM_FEATURES] = [
    "tonal_db",
    "peak_db",
    "wide_excess_db",
    "tonal_margin_db",
    "peak_margin_db",
    "wide_margin_db",
    "slow_contrast_db",
    "slow_margin_db",
    "slow_confirm_db",
    "spectral_flatness",
    "active_sub_spread_db",
    "frac_sub_ge_3db",
    "frac_sub_ge_6db",
    "sub_peak_concentration",
    "crest_db",
    "sustained_energy",
    "impulsive_static_flag",
    "signal_evidence_flag",
    "hop_pwr_jump_db",
    "sub_flux_db",
    "tonal_ema_db",
    "wide_excess_ema_db",
    "wide_excess_std_db",
    "crest_ema_db",
];

/// Operator-selectable channel-busy classification policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BusyMlMode {
    /// Default deterministic `fix11` rule-based channel-busy detector.
    #[default]
    Classic,
    /// Run ML BUSY classifier alongside Classic and log `ml_busy_prob`/`ml_busy_pred` into
    /// `busy_snapshot` telemetry while executing Classic BUSY decisions unchanged.
    Shadow,
    /// Active ML-assisted channel-busy classifier with deterministic strong-signal guardrails.
    Ml,
}

impl BusyMlMode {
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
pub struct BusyGbdtNode {
    /// Feature index `0..ML_BUSY_NUM_FEATURES`, or `0xFF` for a leaf node.
    pub feature: u8,
    /// Split threshold (internal node) or learning-rate-scaled leaf value (leaf node).
    pub value: f32,
    /// Child node index when `x[feature] <= value` (unused for leaf).
    pub left: u16,
    /// Child node index when `x[feature] > value` (unused for leaf).
    pub right: u16,
}

/// Compiled gradient-boosted binary classifier (`sigmoid(base_score + sum_t tree_t(x))`).
#[derive(Debug, Clone, Copy)]
pub struct BusyGbdtModel {
    pub base_score: f32,
    /// `(start_idx, len)` slices into `nodes` for each tree in the ensemble.
    pub trees: &'static [(u32, u16)],
    pub nodes: &'static [BusyGbdtNode],
}

impl BusyGbdtModel {
    /// Evaluate raw log-odds margin for a feature vector.
    ///
    /// Uses checked slice/index lookups so even a caller-constructed malformed table can never panic.
    #[inline]
    pub fn predict_margin(&self, features: &[f32; ML_BUSY_NUM_FEATURES]) -> f32 {
        let mut sum = if self.base_score.is_finite() {
            self.base_score
        } else {
            0.0
        };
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

    /// Evaluate calibrated busy probability in `(0.0, 1.0)`.
    #[inline]
    pub fn predict_proba(&self, features: &[f32; ML_BUSY_NUM_FEATURES]) -> f32 {
        let margin = self.predict_margin(features);
        let z = if margin.is_finite() {
            margin.clamp(-20.0, 20.0)
        } else {
            0.0
        };
        1.0 / (1.0 + (-z).exp())
    }
}

#[allow(clippy::excessive_precision)]
mod weights {
    use super::{BusyGbdtModel, BusyGbdtNode};
    include!("ml_busy_weights.rs");
}
pub use weights::{ML_BUSY_MODEL, ML_BUSY_MODEL_VERSION};

/// Causal per-hop temporal context tracker (~0.26 s rolling window at 21.3 ms/hop).
#[derive(Debug, Clone)]
pub struct BusyMlTracker {
    wide_hist: VecDeque<f32>,
    tonal_ema: Option<f32>,
    wide_ema: Option<f32>,
    crest_ema: Option<f32>,
    prev_sub_db: Vec<f64>,
}

impl Default for BusyMlTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl BusyMlTracker {
    const MAX_HIST: usize = 12;

    pub fn new() -> Self {
        Self {
            wide_hist: VecDeque::with_capacity(Self::MAX_HIST),
            tonal_ema: None,
            wide_ema: None,
            crest_ema: None,
            prev_sub_db: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.wide_hist.clear();
        self.tonal_ema = None;
        self.wide_ema = None;
        self.crest_ema = None;
        self.prev_sub_db.clear();
    }

    /// Update rolling causal statistics from the current hop and return
    /// `(sub_flux_db, tonal_ema_db, wide_excess_ema_db, wide_excess_std_db, crest_ema_db)`.
    pub fn update(
        &mut self,
        sub_db: &[f64],
        nba_idx: &[usize],
        tonal_db: f32,
        wide_excess_db: f32,
        crest_db: f32,
    ) -> (f32, f32, f32, f32, f32) {
        let tonal_db = clean_f32_val(tonal_db, -10.0, 45.0, 0.0);
        let wide_excess_db = clean_f32_val(wide_excess_db, -15.0, 45.0, 0.0);
        let crest_db = clean_f32_val(crest_db, 0.0, 40.0, 0.0);
        let sub_flux = if self.prev_sub_db.len() == sub_db.len() && !nba_idx.is_empty() {
            let mut sum = 0.0_f64;
            let mut cnt = 0usize;
            for &i in nba_idx {
                let a = sub_db[i];
                let b = self.prev_sub_db[i];
                if a.is_finite() && b.is_finite() {
                    sum += (a - b).abs();
                    cnt += 1;
                }
            }
            if cnt > 0 {
                (sum / (cnt as f64)).clamp(0.0, 30.0) as f32
            } else {
                0.0
            }
        } else {
            0.0
        };
        if self.prev_sub_db.len() != sub_db.len() {
            self.prev_sub_db = sub_db.to_vec();
        } else {
            self.prev_sub_db.copy_from_slice(sub_db);
        }

        let tonal_ema = match self.tonal_ema {
            None => tonal_db,
            Some(prev) => 0.75 * prev + 0.25 * tonal_db,
        };
        self.tonal_ema = Some(tonal_ema);

        let wide_ema = match self.wide_ema {
            None => wide_excess_db,
            Some(prev) => 0.75 * prev + 0.25 * wide_excess_db,
        };
        self.wide_ema = Some(wide_ema);

        let crest_ema = match self.crest_ema {
            None => crest_db,
            Some(prev) => 0.80 * prev + 0.20 * crest_db,
        };
        self.crest_ema = Some(crest_ema);

        if self.wide_hist.len() >= Self::MAX_HIST {
            self.wide_hist.pop_front();
        }
        self.wide_hist.push_back(wide_excess_db);

        let wide_std = if self.wide_hist.len() >= 2 {
            let n = self.wide_hist.len() as f32;
            let mean: f32 = self.wide_hist.iter().sum::<f32>() / n;
            let var: f32 = self
                .wide_hist
                .iter()
                .map(|&v| {
                    let d = v - mean;
                    d * d
                })
                .sum::<f32>()
                / n;
            var.sqrt().clamp(0.0, 25.0)
        } else {
            0.0
        };

        (sub_flux, tonal_ema, wide_ema, wide_std, crest_ema)
    }
}

/// Instantaneous hop measurements gathered by `ChannelBusyDetector::process_frame`.
#[derive(Debug, Clone, Copy)]
pub struct BusyHopInputs {
    pub tonal_db: f64,
    pub peak_db: f64,
    pub wide_excess_db: f64,
    pub tonal_margin_db: f64,
    pub peak_margin_db: f64,
    pub wide_margin_db: f64,
    pub slow_contrast_db: f64,
    pub slow_margin_db: f64,
    pub slow_confirm_db: f64,
    pub spectral_flatness: f64,
    pub active_sub_spread_db: f64,
    pub frac_sub_ge_3db: f64,
    pub frac_sub_ge_6db: f64,
    pub sub_peak_concentration: f64,
    pub crest_db: f64,
    pub sustained_energy: bool,
    pub impulsive_static_flag: bool,
    pub signal_evidence_flag: bool,
    pub hop_pwr_jump_db: f64,
    pub sub_flux_db: f32,
    pub tonal_ema_db: f32,
    pub wide_excess_ema_db: f32,
    pub wide_excess_std_db: f32,
    pub crest_ema_db: f32,
}

#[inline]
fn clean_f32(v: f64, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        (v as f32).clamp(lo, hi)
    } else {
        fallback
    }
}

#[inline]
fn clean_f32_val(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

/// Extract the exact 24-element level-invariant feature vector for GBDT classification.
pub fn extract_busy_ml_features(inp: &BusyHopInputs) -> [f32; ML_BUSY_NUM_FEATURES] {
    [
        clean_f32(inp.tonal_db, -10.0, 45.0, 0.0),
        clean_f32(inp.peak_db, -10.0, 45.0, 0.0),
        clean_f32(inp.wide_excess_db, -15.0, 45.0, 0.0),
        clean_f32(inp.tonal_margin_db, -20.0, 35.0, -10.0),
        clean_f32(inp.peak_margin_db, -20.0, 35.0, -10.0),
        clean_f32(inp.wide_margin_db, -20.0, 35.0, -10.0),
        clean_f32(inp.slow_contrast_db, -5.0, 35.0, 0.0),
        clean_f32(inp.slow_margin_db, -20.0, 35.0, -10.0),
        clean_f32(inp.slow_confirm_db, -5.0, 35.0, 0.0),
        clean_f32(inp.spectral_flatness, 0.0, 1.0, 0.5),
        clean_f32(inp.active_sub_spread_db, 0.0, 40.0, 0.0),
        clean_f32(inp.frac_sub_ge_3db, 0.0, 1.0, 0.0),
        clean_f32(inp.frac_sub_ge_6db, 0.0, 1.0, 0.0),
        clean_f32(inp.sub_peak_concentration, 0.0, 1.0, 0.0),
        clean_f32(inp.crest_db, 0.0, 40.0, 0.0),
        if inp.sustained_energy { 1.0 } else { 0.0 },
        if inp.impulsive_static_flag { 1.0 } else { 0.0 },
        if inp.signal_evidence_flag { 1.0 } else { 0.0 },
        clean_f32(inp.hop_pwr_jump_db, -20.0, 25.0, 0.0),
        clean_f32_val(inp.sub_flux_db, 0.0, 30.0, 0.0),
        clean_f32_val(inp.tonal_ema_db, -10.0, 45.0, 0.0),
        clean_f32_val(inp.wide_excess_ema_db, -15.0, 45.0, 0.0),
        clean_f32_val(inp.wide_excess_std_db, 0.0, 25.0, 0.0),
        clean_f32_val(inp.crest_ema_db, 0.0, 40.0, 0.0),
    ]
}

/// Output of one hop's ML channel-busy classification.
#[derive(Debug, Clone, Copy)]
pub struct BusyMlDecision {
    pub ml_busy: bool,
    pub prob: f32,
    /// Raw GBDT log-odds margin before operator sensitivity threshold shift.
    pub margin: f32,
    /// Effective log-odds margin above the active sensitivity cutoff (`margin - eff_logit_thresh`).
    pub eff_margin: f32,
    pub guardrail_forced: bool,
}

/// Classify a single hop using the compiled `busy-gbdt-v1` model + deterministic safety guardrails.
///
/// - `strong_guardrail`: when `true`, an unmistakably strong non-impulsive signal is present and
///   BUSY is forced `true` regardless of ML score so the detector can never suppress a clear QSO.
/// - `threshold_offset_db`: operator sensitivity offset (`0 dB` normal, `+3 dB` low, plus optional
///   extra offset trim), mapped smoothly to a log-odds cutoff (`0.35 * offset_db`).
pub fn ml_classify_busy_hop(
    features: &[f32; ML_BUSY_NUM_FEATURES],
    threshold_offset_db: f64,
    strong_guardrail: bool,
) -> BusyMlDecision {
    ml_classify_busy_hop_with_model(&ML_BUSY_MODEL, features, threshold_offset_db, strong_guardrail)
}

pub(crate) fn ml_classify_busy_hop_with_model(
    model: &BusyGbdtModel,
    features: &[f32; ML_BUSY_NUM_FEATURES],
    threshold_offset_db: f64,
    strong_guardrail: bool,
) -> BusyMlDecision {
    let raw_margin = model.predict_margin(features);
    let margin = if raw_margin.is_finite() {
        raw_margin.clamp(-20.0, 20.0)
    } else {
        0.0
    };
    let prob = (1.0 / (1.0 + (-margin).exp())).clamp(0.0, 1.0);
    let off = if threshold_offset_db.is_finite() {
        (threshold_offset_db as f32).clamp(-15.0, 25.0)
    } else {
        0.0
    };
    let eff_logit_thresh = 0.35 * off;
    let eff_margin = margin - eff_logit_thresh;
    if strong_guardrail {
        return BusyMlDecision {
            ml_busy: true,
            prob,
            margin,
            eff_margin,
            guardrail_forced: true,
        };
    }
    BusyMlDecision {
        ml_busy: eff_margin >= 0.0,
        prob,
        margin,
        eff_margin,
        guardrail_forced: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_ml_mode_parses_canonical_and_aliases() {
        assert_eq!(BusyMlMode::parse("classic"), Some(BusyMlMode::Classic));
        assert_eq!(BusyMlMode::parse("OFF"), Some(BusyMlMode::Classic));
        assert_eq!(BusyMlMode::parse("shadow"), Some(BusyMlMode::Shadow));
        assert_eq!(BusyMlMode::parse("eval"), Some(BusyMlMode::Shadow));
        assert_eq!(BusyMlMode::parse("ml"), Some(BusyMlMode::Ml));
        assert_eq!(BusyMlMode::parse("active"), Some(BusyMlMode::Ml));
        assert_eq!(BusyMlMode::parse("bogus"), None);
    }

    #[test]
    fn malformed_busy_gbdt_and_strong_guardrail_never_panic_or_suppress() {
        static BAD_TREES: &[(u32, u16)] = &[(0, 9), (0, 2), (u32::MAX, 4)];
        static BAD_NODES: &[BusyGbdtNode] = &[
            BusyGbdtNode {
                feature: 200,
                value: 0.0,
                left: 1,
                right: 1,
            },
            BusyGbdtNode {
                feature: 0xFF,
                value: f32::NAN,
                left: 0,
                right: 0,
            },
        ];
        let bad = BusyGbdtModel {
            base_score: f32::NAN,
            trees: BAD_TREES,
            nodes: BAD_NODES,
        };
        let feats = [0.0f32; ML_BUSY_NUM_FEATURES];
        let p = bad.predict_proba(&feats);
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));

        // Strong-signal guardrail forces BUSY even when model outputs strongly negative margin.
        let always_clear = BusyGbdtModel {
            base_score: -6.0,
            trees: &[],
            nodes: &[],
        };
        let d_forced = ml_classify_busy_hop_with_model(&always_clear, &feats, 15.0, true);
        assert!(d_forced.ml_busy && d_forced.guardrail_forced);

        // Positive threshold_offset_db ("low" sensitivity) raises the required logit cleanly.
        let borderline = BusyGbdtModel {
            base_score: 0.8,
            trees: &[],
            nodes: &[],
        };
        let d_norm = ml_classify_busy_hop_with_model(&borderline, &feats, 0.0, false);
        let d_low = ml_classify_busy_hop_with_model(&borderline, &feats, 3.0, false);
        assert!(d_norm.ml_busy && d_norm.eff_margin > 0.0);
        assert!(!d_low.ml_busy && d_low.eff_margin < 0.0);
        // Negative offset yields positive eff_margin whenever ML trips even if raw margin < 0.
        let neg_margin = BusyGbdtModel {
            base_score: -0.4,
            trees: &[],
            nodes: &[],
        };
        let d_neg = ml_classify_busy_hop_with_model(&neg_margin, &feats, -3.0, false);
        assert!(d_neg.ml_busy && d_neg.eff_margin > 0.0);
    }

    #[test]
    fn nan_inputs_in_tracker_and_extractor_always_produce_finite_features() {
        let mut tr = BusyMlTracker::new();
        let (flux, t_ema, w_ema, w_std, c_ema) =
            tr.update(&[f64::NAN, 1.0], &[0, 1], f32::NAN, f32::INFINITY, f32::NEG_INFINITY);
        assert!(flux.is_finite() && t_ema.is_finite() && w_ema.is_finite() && w_std.is_finite() && c_ema.is_finite());

        let inp = BusyHopInputs {
            tonal_db: f64::NAN,
            peak_db: f64::INFINITY,
            wide_excess_db: f64::NEG_INFINITY,
            tonal_margin_db: f64::NAN,
            peak_margin_db: f64::NAN,
            wide_margin_db: f64::NAN,
            slow_contrast_db: f64::NAN,
            slow_margin_db: f64::NAN,
            slow_confirm_db: f64::NAN,
            spectral_flatness: f64::NAN,
            active_sub_spread_db: f64::NAN,
            frac_sub_ge_3db: f64::NAN,
            frac_sub_ge_6db: f64::NAN,
            sub_peak_concentration: f64::NAN,
            crest_db: f64::NAN,
            sustained_energy: false,
            impulsive_static_flag: false,
            signal_evidence_flag: false,
            hop_pwr_jump_db: f64::NAN,
            sub_flux_db: f32::NAN,
            tonal_ema_db: f32::INFINITY,
            wide_excess_ema_db: f32::NEG_INFINITY,
            wide_excess_std_db: f32::NAN,
            crest_ema_db: f32::NAN,
        };
        let feats = extract_busy_ml_features(&inp);
        assert!(feats.iter().all(|v| v.is_finite()), "all 24 features must be finite: {feats:?}");
    }

    #[test]
    #[allow(clippy::excessive_precision)]
    fn rust_f32_busy_gbdt_evaluator_matches_sklearn_validation_fixtures() {
        assert_ne!(ML_BUSY_MODEL_VERSION, "stub-v0");
        assert!(!ML_BUSY_MODEL.trees.is_empty());
        // 3 clear (y=0) + 3 busy (y=1) validation rows from train_busy.py covering both
        // early-session and steady-state (>60 s) regimes and both low/high probabilities.
        let fixtures: [([f32; ML_BUSY_NUM_FEATURES], f32); 6] = [
            ([6.23138, 3.00090, 0.59980, -2.76862, -4.99910, -5.40020, 2.78483, -11.21517, 2.04877, 0.75006, 7.75565, 0.20690, 0.03448, 0.25159, 1.05682, 0.00000, 0.00000, 0.00000, -0.51876, 3.36224, 5.96361, 0.62361, 0.63735, 1.05946], 0.004638_f32),
            ([5.45864, 2.20334, 2.28012, -4.50279, -5.79666, -3.71988, 2.66176, -2.33824, 5.84531, 0.70317, 9.07185, 0.23529, 0.08824, 0.26935, 3.11736, 0.00000, 0.00000, 0.00000, 0.79205, 3.71688, 5.45942, 1.84752, 0.47664, 3.02508], 0.005171_f32),
            ([3.29237, 3.10300, -0.11351, -6.80644, -4.89700, -6.11351, 8.15287, -3.29539, 19.66967, 0.79943, 7.56153, 0.11111, 0.00000, 0.24166, 1.66652, 0.00000, 0.00000, 0.00000, -0.54821, 3.37442, 4.99417, -0.01877, 0.54146, 1.61164], 0.009737_f32),
            ([6.86552, 2.17281, 0.12054, -2.13448, -5.82719, -5.87946, 2.16181, -11.83819, 20.11090, 0.63538, 11.03978, 0.17241, 0.03448, 0.29608, 1.14136, 0.00000, 0.00000, 0.00000, -0.04827, 3.90150, 5.50474, 0.32932, 0.75886, 1.16467], 0.004574_f32),
            ([21.12385, 17.98266, 6.91107, 11.21403, 9.98266, 0.91107, 14.78337, 9.78337, 14.86883, 0.20548, 7.10072, 0.23529, 0.05882, 0.81770, 6.49474, 0.00000, 0.00000, 1.00000, 0.57023, 2.93720, 18.45227, 5.30596, 2.82381, 6.40034], 0.991504_f32),
            ([25.73509, 26.74854, 14.90370, 16.73509, 18.74854, 8.90370, 30.79938, 19.40249, 34.31697, 0.03961, 9.07742, 0.22222, 0.07407, 0.97408, 4.16484, 0.00000, 0.00000, 1.00000, 0.06289, 2.85823, 24.87986, 13.64483, 2.79876, 4.04540], 0.990086_f32),
        ];
        for (i, (feats, exp_p)) in fixtures.iter().enumerate() {
            let got = ML_BUSY_MODEL.predict_proba(feats);
            assert!(
                (got - exp_p).abs() < 1e-4,
                "row {i} busy parity mismatch: rust={got:.6} sklearn={exp_p:.6}"
            );
        }
    }
}
