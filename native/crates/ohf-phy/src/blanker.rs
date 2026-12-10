//! Kurtosis-gated pre-FFT time-domain QRN impulse blanker / soft clipper.
//!
//! Direct bit-exact port of `sim/open_hf_sim/blanker.py`.

use num_complex::Complex64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlankerMode {
    SoftClip,
    ZeroBlank,
}

#[derive(Debug, Clone, Copy)]
pub struct BlankerConfig {
    pub enabled: bool,
    pub mode: BlankerMode,
    pub threshold_sigma: f64,
    pub adaptive_kurtosis: bool,
    pub kurtosis_gate: f64,
    pub llr_clip: f64,
}

impl Default for BlankerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: BlankerMode::SoftClip,
            threshold_sigma: 3.0,
            adaptive_kurtosis: true,
            kurtosis_gate: 2.5,
            llr_clip: 20.0,
        }
    }
}

/// Robust complex RMS estimator using `median(|x|) / sqrt(ln 2)`.
pub fn robust_rms_estimate(x: &[Complex64]) -> f64 {
    if x.is_empty() {
        return 1e-12;
    }
    let mut mags: Vec<f64> = x.iter().map(|v| v.norm()).collect();
    mags.sort_by(f64::total_cmp);
    let n = mags.len();
    let med = if n % 2 == 1 {
        mags[n / 2]
    } else {
        0.5 * (mags[n / 2 - 1] + mags[n / 2])
    };
    (med / 0.832_554_611_157_697_7).max(1e-12)
}

/// Complex excess kurtosis `E[|x|^4] / (E[|x|^2])^2 - 2.0`.
pub fn complex_excess_kurtosis(x: &[Complex64]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let n = x.len() as f64;
    let mut sum_p = 0.0f64;
    let mut sum_p2 = 0.0f64;
    for v in x {
        let p = v.norm_sqr();
        sum_p += p;
        sum_p2 += p * p;
    }
    let m2 = sum_p / n;
    if m2 <= 1e-18 {
        return 0.0;
    }
    let m4 = sum_p2 / n;
    (m4 / (m2 * m2)) - 2.0
}

/// Apply kurtosis-gated time-domain QRN blanker/soft-clipper, returning `(cleaned, blanked_fraction)`.
pub fn apply_qrn_blanker(x: &[Complex64], cfg: &BlankerConfig) -> (Vec<Complex64>, f64) {
    if !cfg.enabled || x.is_empty() {
        return (x.to_vec(), 0.0);
    }
    if cfg.adaptive_kurtosis && complex_excess_kurtosis(x) < cfg.kurtosis_gate {
        return (x.to_vec(), 0.0);
    }
    let rms = robust_rms_estimate(x);
    let thresh = cfg.threshold_sigma * rms;
    let mut out = x.to_vec();
    let mut count = 0usize;
    for v in &mut out {
        let mag = v.norm();
        if mag > thresh {
            count += 1;
            match cfg.mode {
                BlankerMode::ZeroBlank => *v = Complex64::new(0.0, 0.0),
                BlankerMode::SoftClip => *v *= thresh / mag,
            }
        }
    }
    (out, (count as f64) / (x.len() as f64))
}
