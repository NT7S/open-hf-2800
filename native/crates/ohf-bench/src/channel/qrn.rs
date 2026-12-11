//! AWGN and Middleton Class A impulsive atmospheric QRN noise generators.
//!
//! Direct Rust port of `pep_noise_variance_per_sample` and `generate_noise` in
//! `sim/open_hf_sim/channels.py`.

use num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::channel::prng::Rng64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QrnPowerMode {
    /// Canonical Middleton Class A: `E[|w|^2] == sigma2_nominal`.
    TotalPower,
    /// Additive mode: Gaussian background floor is `sigma2_nominal`, impulsive adds `sigma2 / gamma`.
    Additive,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QrnConfig {
    pub name: String,
    pub enabled: bool,
    /// Overlap index `A` (smaller => rarer, spikier lightning crashes).
    pub overlap_a: f64,
    /// Ratio of Gaussian background power to impulsive power `sigma_G^2 / sigma_I^2`.
    pub gamma: f64,
    pub power_mode: QrnPowerMode,
    pub max_m: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QrnPreset {
    Clean,
    Summer40m,
    SevereStorm,
}

impl QrnPreset {
    pub fn config(self) -> QrnConfig {
        match self {
            Self::Clean => QrnConfig {
                name: "Gaussian Only (No QRN)".to_owned(),
                enabled: false,
                overlap_a: 0.05,
                gamma: 0.1,
                power_mode: QrnPowerMode::TotalPower,
                max_m: 12,
            },
            Self::Summer40m => QrnConfig {
                name: "Summer 40m QRN (A=0.02, gamma=0.05)".to_owned(),
                enabled: true,
                overlap_a: 0.02,
                gamma: 0.05,
                power_mode: QrnPowerMode::TotalPower,
                max_m: 12,
            },
            Self::SevereStorm => QrnConfig {
                name: "Severe Thunderstorm QRN (A=0.01, gamma=0.01)".to_owned(),
                enabled: true,
                overlap_a: 0.01,
                gamma: 0.01,
                power_mode: QrnPowerMode::TotalPower,
                max_m: 12,
            },
        }
    }
}

/// Complex baseband noise variance `E[|w[n]|^2]` at `fs_hz` for a PEP-referenced SNR in
/// `ref_noise_bw_hz` (standard HF reference: `2500.0 Hz`, `a_sat = 1.0` == rated PEP).
#[inline]
pub fn pep_noise_variance_per_sample(
    snr_pep_db: f64,
    fs_hz: f64,
    ref_noise_bw_hz: f64,
    a_sat: f64,
) -> f64 {
    let p_pep = a_sat * a_sat;
    let n0 = p_pep / (ref_noise_bw_hz * 10.0_f64.powf(snr_pep_db / 10.0));
    n0 * fs_hz
}

/// Generate complex baseband AWGN or Middleton Class A impulsive QRN.
///
/// Returns `(noise_samples, sigma2_gaussian_floor)`.
pub fn generate_noise(
    n_samples: usize,
    sigma2_nominal: f64,
    qrn: &QrnConfig,
    rng: &mut Rng64,
) -> (Vec<Complex64>, f64) {
    let mut out = Vec::with_capacity(n_samples);
    if !qrn.enabled {
        for _ in 0..n_samples {
            out.push(rng.complex_normal(sigma2_nominal));
        }
        return (out, sigma2_nominal);
    }

    let a = qrn.overlap_a.max(1e-6);
    let gamma = qrn.gamma.max(1e-6);
    let sigma2_floor = match qrn.power_mode {
        QrnPowerMode::TotalPower => sigma2_nominal * (gamma / (1.0 + gamma)),
        QrnPowerMode::Additive => sigma2_nominal,
    };

    for _ in 0..n_samples {
        let mut m = rng.poisson(a);
        if qrn.max_m > 0 && m > qrn.max_m {
            m = qrn.max_m;
        }
        let m_f = m as f64;
        let sigma_m2 = match qrn.power_mode {
            QrnPowerMode::TotalPower => sigma2_nominal * ((m_f / a) + gamma) / (1.0 + gamma),
            QrnPowerMode::Additive => sigma2_nominal * (1.0 + m_f / (a * gamma)),
        };
        out.push(rng.complex_normal(sigma_m2));
    }

    (out, sigma2_floor)
}
