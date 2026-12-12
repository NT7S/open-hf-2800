//! Shared pure-Rust HF channel capacity math (Shannon AWGN/fading, Polyanskiy-Poor-Verdu
//! finite-blocklength ceiling, and effective L2 `Eb/N0`).
//!
//! Hosted in `ohf-proto` so both `ohf-bench` and lightweight client crates (`ohf-app` / `ohf-gui`)
//! share one exact implementation without pulling DSP/FFT/CLI dependencies into desktop binaries.

use std::f64::consts::{E, PI};

/// Standard HF SNR reference bandwidth (2500 Hz, matching `sim/open_hf_sim/config.py`).
pub const REF_NOISE_BW_HZ: f64 = 2500.0;

/// `open-hf-2800` frozen QC-LDPC codeword length (bits).
pub const OHF_LDPC_N_BITS: usize = 576;

/// Target codeword error rate for finite-blocklength rate evaluation (`1e-2`).
pub const DEFAULT_TARGET_BLER: f64 = 1e-2;

/// High-precision `erf(x)` (Abramowitz & Stegun 7.1.26, max error < 1.5e-7).
pub fn erf_approx(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let ax = x.abs();
    if ax > 6.0 {
        return sign;
    }
    let t = 1.0 / (1.0 + 0.3275911 * ax);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    sign * (1.0 - poly * (-ax * ax).exp())
}

/// Inverse standard normal CDF `Phi^-1(p)` for `p in (0, 1)` refined by Newton iterations.
pub fn normal_inv_cdf(p: f64) -> f64 {
    let u = (2.0 * p.clamp(1e-15, 1.0 - 1e-15)) - 1.0;
    let mut z = 2.0_f64.sqrt()
        * u.signum()
        * (-(1.0 - u * u).max(1e-15).ln()).max(0.0).sqrt()
        * 0.7;
    let inv_sqrt2 = 1.0 / 2.0_f64.sqrt();
    let inv_sqrt2pi = 1.0 / (2.0 * PI).sqrt();
    for _ in 0..8 {
        let e = erf_approx(z * inv_sqrt2);
        let pdf = inv_sqrt2pi * (-0.5 * z * z).exp();
        if pdf < 1e-15 {
            break;
        }
        z -= (e - u) / (2.0 * pdf);
    }
    z
}

/// Flat AWGN Shannon capacity `B * log2(1 + SNR)` (bps) for occupied bandwidth `bw_hz`
/// and SNR `snr_in_bw_db` measured inside `bw_hz`.
#[inline]
pub fn shannon_awgn_bps(bw_hz: f64, snr_in_bw_db: f64) -> f64 {
    if bw_hz <= 0.0 || !snr_in_bw_db.is_finite() {
        return 0.0;
    }
    let snr_lin = 10.0_f64.powf(snr_in_bw_db / 10.0).max(0.0);
    bw_hz * (1.0 + snr_lin).log2()
}

/// Frequency-selective fading Shannon capacity:
/// `C = (B / K) * sum_{k=0..K-1} log2(1 + snr_lin * |H_k|^2 / mean(|H|^2))`.
///
/// When `h_power_bins` is empty, falls back to flat AWGN `shannon_awgn_bps`.
pub fn shannon_fading_bps(bw_hz: f64, snr_in_bw_db: f64, h_power_bins: &[f64]) -> f64 {
    if bw_hz <= 0.0 || !snr_in_bw_db.is_finite() {
        return 0.0;
    }
    if h_power_bins.is_empty() {
        return shannon_awgn_bps(bw_hz, snr_in_bw_db);
    }
    let mean_p = h_power_bins
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .sum::<f64>()
        / (h_power_bins.len() as f64);
    if mean_p <= 1e-18 {
        return shannon_awgn_bps(bw_hz, snr_in_bw_db);
    }
    let snr_lin = 10.0_f64.powf(snr_in_bw_db / 10.0).max(0.0);
    let df = bw_hz / (h_power_bins.len() as f64);
    let mut cap = 0.0f64;
    for &p in h_power_bins {
        let p_norm = p.max(0.0) / mean_p;
        cap += df * (1.0 + snr_lin * p_norm).log2();
    }
    cap
}

/// Frequency-selective Shannon capacity directly from a logged `h_profile_db` (`[f32; 16]`)
/// normalized around median = 0 dB, given SNR measured in `snr_ref_bw_hz` (2500 Hz wide or
/// 400 Hz narrow `est_snr_db`).
pub fn shannon_from_h_profile_db(
    occ_bw_hz: f64,
    snr_ref_db: f64,
    snr_ref_bw_hz: f64,
    h_profile_db: &[f32],
) -> f64 {
    let bw_shift_db = 10.0 * (snr_ref_bw_hz / occ_bw_hz.max(1.0)).log10();
    let snr_occ_db = snr_ref_db + bw_shift_db;
    if h_profile_db.is_empty() {
        return shannon_awgn_bps(occ_bw_hz, snr_occ_db);
    }
    let lin: Vec<f64> = h_profile_db
        .iter()
        .map(|&d| 10.0_f64.powf((d as f64) / 10.0))
        .collect();
    shannon_fading_bps(occ_bw_hz, snr_occ_db, &lin)
}

/// Effective L2 energy-per-useful-bit `Eb/N0` (dB) given SNR in `ref_bw_hz` and net goodput (bps).
/// Shannon's ultimate AWGN limit is `-1.59 dB`.
pub fn effective_eb_n0_db(snr_ref_db: f64, ref_bw_hz: f64, goodput_bps: f64) -> Option<f64> {
    if !snr_ref_db.is_finite() || goodput_bps <= 1e-6 || ref_bw_hz <= 0.0 {
        return None;
    }
    Some(snr_ref_db + 10.0 * (ref_bw_hz / goodput_bps).log10())
}

/// Compute the Polyanskiy-Poor-Verdu (PPV) finite-blocklength achievable rate (bps) for a
/// complex channel with occupied symbol bandwidth `bw_hz`, SNR `snr_in_bw_db` (inside `bw_hz`),
/// codeword blocklength `n_complex_symbols` complex symbols, target BLER `epsilon`, and pilot
/// symbol efficiency `uw_eff` (`96/128 = 0.75` wide, `24/40 = 0.60` narrow).
pub fn ppv_finite_block_bps(
    bw_hz: f64,
    snr_in_bw_db: f64,
    n_complex_symbols: f64,
    epsilon: f64,
    uw_eff: f64,
) -> f64 {
    if bw_hz <= 0.0 || n_complex_symbols < 16.0 || !snr_in_bw_db.is_finite() {
        return 0.0;
    }
    let gamma = 10.0_f64.powf(snr_in_bw_db / 10.0).max(0.0);
    let c_sym = (1.0 + gamma).log2();
    let log2_e = E.log2();
    let v_sym = (gamma * (gamma + 2.0) / ((gamma + 1.0) * (gamma + 1.0))) * (log2_e * log2_e);
    let q_inv = normal_inv_cdf(1.0 - epsilon.clamp(1e-9, 0.49));
    let n = n_complex_symbols;
    let r_sym = (c_sym - (v_sym / n).sqrt() * q_inv + n.log2() / (2.0 * n)).clamp(0.0, c_sym);
    bw_hz * uw_eff.clamp(0.0, 1.0) * r_sym
}

/// Convenience helper for `open-hf-2800` wide (`2400 Bd`, `0.75` UW eff) or narrow (`400 Bd`,
/// `0.60` UW eff), estimating complex channel uses per 576-bit codeword from achievable spectral
/// efficiency.
pub fn ohf_ppv_ceiling_bps(narrow_mode: bool, snr_in_bw_db: f64, h_power_bins: &[f64]) -> f64 {
    let (bw_hz, uw_eff) = if narrow_mode {
        (400.0, 24.0 / 40.0)
    } else {
        (2400.0, 96.0 / 128.0)
    };
    let snr_lin = 10.0_f64.powf(snr_in_bw_db / 10.0).max(1e-6);
    let bits_per_sym = (1.0 + snr_lin).log2().clamp(1.0, 7.0);
    let n_sym = (OHF_LDPC_N_BITS as f64) / bits_per_sym;

    if h_power_bins.is_empty() {
        return ppv_finite_block_bps(bw_hz, snr_in_bw_db, n_sym, DEFAULT_TARGET_BLER, uw_eff);
    }
    let mean_p = h_power_bins.iter().copied().sum::<f64>() / (h_power_bins.len() as f64);
    if mean_p <= 1e-18 {
        return ppv_finite_block_bps(bw_hz, snr_in_bw_db, n_sym, DEFAULT_TARGET_BLER, uw_eff);
    }
    let inv_k = 1.0 / (h_power_bins.len() as f64);
    let mut sum_bps = 0.0f64;
    for &p in h_power_bins {
        let local_db = snr_in_bw_db + 10.0 * (p.max(1e-9) / mean_p).log10();
        sum_bps += ppv_finite_block_bps(bw_hz, local_db, n_sym, DEFAULT_TARGET_BLER, uw_eff) * inv_k;
    }
    sum_bps
}

/// Convenience helper computing the PPV finite-blocklength ceiling directly from a logged
/// `h_profile_db` (`[f32; 16]`) and reference-BW SNR (`2500 Hz` wide or `400 Hz` narrow).
pub fn ohf_ppv_from_h_profile_db(
    narrow_mode: bool,
    snr_ref_db: f64,
    snr_ref_bw_hz: f64,
    h_profile_db: &[f32],
) -> f64 {
    let occ_bw_hz = if narrow_mode { 400.0 } else { 2400.0 };
    let bw_shift_db = 10.0 * (snr_ref_bw_hz / occ_bw_hz).log10();
    let snr_occ_db = snr_ref_db + bw_shift_db;
    let lin: Vec<f64> = h_profile_db
        .iter()
        .map(|&d| 10.0_f64.powf((d as f64) / 10.0))
        .collect();
    ohf_ppv_ceiling_bps(narrow_mode, snr_occ_db, &lin)
}
