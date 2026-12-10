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

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn kurtosis_gate_bypasses_constant_modulus_signal() {
        // Constant-modulus complex tone has excess kurtosis = -1.0 (< 2.5 gate)
        let sig: Vec<Complex64> = (0..1024)
            .map(|i| {
                let ang = 2.0 * PI * 0.07 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        assert!(complex_excess_kurtosis(&sig) < 0.0);
        let cfg = BlankerConfig::default();
        let (out, frac) = apply_qrn_blanker(&sig, &cfg);
        assert_eq!(frac, 0.0);
        assert_eq!(out, sig);
    }

    #[test]
    fn impulsive_qrn_triggers_soft_clip_and_zero_blank() {
        let mut sig: Vec<Complex64> = (0..2048)
            .map(|i| {
                let ang = 2.0 * PI * 0.03 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        // Inject 6 huge QRN spikes (~30x amplitude)
        for &idx in &[100usize, 400, 700, 1100, 1500, 1900] {
            sig[idx] = Complex64::new(30.0, -25.0);
        }
        assert!(complex_excess_kurtosis(&sig) > 10.0);
        // Robust RMS should ignore the 6 outliers and stay near 1/sqrt(ln 2)
        let rms = robust_rms_estimate(&sig);
        assert!((rms - 1.0 / 0.832_554_611_157_697_7).abs() < 0.05);

        let cfg_clip = BlankerConfig::default();
        let (clipped, frac_c) = apply_qrn_blanker(&sig, &cfg_clip);
        assert!(frac_c > 0.0 && frac_c < 0.01);
        let thresh = cfg_clip.threshold_sigma * rms;
        assert!((clipped[100].norm() - thresh).abs() < 1e-9);
        // Phase preserved by soft clipper
        assert!((clipped[100].arg() - sig[100].arg()).abs() < 1e-12);

        let cfg_zero = BlankerConfig {
            mode: BlankerMode::ZeroBlank,
            ..BlankerConfig::default()
        };
        let (blanked, frac_z) = apply_qrn_blanker(&sig, &cfg_zero);
        assert_eq!(frac_z, frac_c);
        assert_eq!(blanked[100], Complex64::new(0.0, 0.0));
    }
}
