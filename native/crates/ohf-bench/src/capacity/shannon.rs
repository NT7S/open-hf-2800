//! Rung 1: Exact AWGN and frequency-selective fading Shannon capacity calculators + `Eb/N0`.

/// Standard HF SNR reference bandwidth (2500 Hz, matching `sim/open_hf_sim/config.py`).
pub const REF_NOISE_BW_HZ: f64 = 2500.0;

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
    let mean_p = h_power_bins.iter().copied().filter(|v| v.is_finite() && *v > 0.0).sum::<f64>()
        / (h_power_bins.len() as f64);
    if mean_p <= 1e-18 {
        return shannon_awgn_bps(bw_hz, snr_in_bw_db);
    }
    let snr_lin = 10.0_f64.powf(snr_in_bw_db / 10.0).max(0.0);
    let df = bw_hz / (h_power_bins.len() as f64);
    let mut cap = 0.0f64;
    for &p in h_power_bins {
        let p_norm = (p.max(0.0)) / mean_p;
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
