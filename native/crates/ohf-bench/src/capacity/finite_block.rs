//! Rung 2A: Polyanskiy-Poor-Verdu (2010) finite-blocklength normal approximation for
//! `open-hf-2800`'s `N = 576`-bit QC-LDPC codewords and UW pilot overhead.

use std::f64::consts::E;

use crate::channel::watterson::normal_inv_cdf;

/// `open-hf-2800` frozen QC-LDPC codeword length (bits).
pub const OHF_LDPC_N_BITS: usize = 576;

/// Target codeword error rate for finite-blocklength rate evaluation (`1e-2`).
pub const DEFAULT_TARGET_BLER: f64 = 1e-2;

/// Compute the Polyanskiy-Poor-Verdu (PPV) finite-blocklength achievable rate (bps) for a
/// complex channel with occupied symbol bandwidth `bw_hz`, SNR `snr_in_bw_db` (inside `bw_hz`),
/// codeword blocklength `n_channel_uses` complex symbols, target BLER `epsilon`, and pilot
/// symbol efficiency `uw_eff` (`96/128 = 0.75` wide, `24/40 = 0.60` narrow).
///
/// For complex AWGN:
///   `C(gamma) = log2(1 + gamma)` [bits / complex symbol]
///   `V(gamma) = (gamma * (gamma + 2) / (gamma + 1)^2) * (log2(e))^2` [bits^2 / complex symbol]
///   `R*(n, eps) = C(gamma) - sqrt(V(gamma) / n) * Q^-1(eps) + log2(n) / (2n)`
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
pub fn ohf_ppv_ceiling_bps(
    narrow_mode: bool,
    snr_in_bw_db: f64,
    h_power_bins: &[f64],
) -> f64 {
    let (bw_hz, uw_eff) = if narrow_mode {
        (400.0, 24.0 / 40.0)
    } else {
        (2400.0, 96.0 / 128.0)
    };
    // Approximate complex symbols per 576-bit LDPC codeword from modulation order implied by SNR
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
    // Jensen-consistent per-bin PPV average across frequency-selective fading notches
    let inv_k = 1.0 / (h_power_bins.len() as f64);
    let mut sum_bps = 0.0f64;
    for &p in h_power_bins {
        let local_db = snr_in_bw_db + 10.0 * ((p.max(1e-9)) / mean_p).log10();
        sum_bps += ppv_finite_block_bps(bw_hz, local_db, n_sym, DEFAULT_TARGET_BLER, uw_eff) * inv_k;
    }
    sum_bps
}
