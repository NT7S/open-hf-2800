//! Blind UW LMMSE CIR estimation, adaptive TV-MMSE / FFT Turbo-FDE equalizer & channel metrics.
//!
//! Direct port of `BenchModem._estimate_uw_cirs`, `_build_tv_mmse_blocks`, `equalize_blocks_to_llrs`,
//! `_equalize_and_decode_blocks`, and `measure_uw_channel_metrics` in `bench/open_hf_bench/modem.py`.

use std::f64::consts::PI;

use num_complex::Complex64;

/// Number of quantized in-band frequency bins exported in `HarqRxResult::ch_h_profile_db`.
pub const H_PROFILE_BINS: usize = 16;

/// Summarize `n_blocks x n_block` FFT channel responses `H(f)` into `bins` fftshifted in-band
/// power bins in dB normalized so the median bin is `0.0 dB`.
pub fn summarize_h_profile_db(
    h_blocks: &[Complex64],
    n_blocks: usize,
    n_block: usize,
    bins: usize,
) -> Vec<f32> {
    if n_blocks == 0 || n_block == 0 || bins == 0 || h_blocks.len() < n_blocks * n_block {
        return Vec::new();
    }
    let mut pwr = vec![0.0f64; n_block];
    let inv_k = 1.0 / (n_blocks as f64);
    for k in 0..n_blocks {
        let row = &h_blocks[k * n_block..(k + 1) * n_block];
        for f in 0..n_block {
            pwr[f] += row[f].norm_sqr() * inv_k;
        }
    }
    // fftshift so bins run monotonically from -baud/2 to +baud/2
    let half = n_block / 2;
    let mut shifted = Vec::with_capacity(n_block);
    shifted.extend_from_slice(&pwr[half..n_block]);
    shifted.extend_from_slice(&pwr[0..half]);

    let out_bins = bins.min(n_block);
    let mut db_vals = Vec::with_capacity(out_bins);
    for b in 0..out_bins {
        let lo = (b * n_block) / out_bins;
        let hi = (((b + 1) * n_block) / out_bins).max(lo + 1).min(n_block);
        let mean_p = shifted[lo..hi].iter().sum::<f64>() / ((hi - lo) as f64);
        db_vals.push(10.0 * mean_p.max(1e-12).log10());
    }
    let med = median_f64(&db_vals);
    db_vals
        .into_iter()
        .map(|v| (((v - med) * 10.0).round() / 10.0) as f32)
        .collect()
}

/// Estimate ITU-R F.1487 Gaussian Doppler spread `f_d = 2 * sigma_f` (Hz) from adjacent-UW
/// temporal coherence `coh` measured across `block_dur_sec` seconds.
pub fn doppler_hz_from_coherence(coh: f64, block_dur_sec: f64) -> f64 {
    if !coh.is_finite() || !block_dur_sec.is_finite() || block_dur_sec <= 0.0 || coh >= 0.9999 {
        return 0.0;
    }
    let c = coh.clamp(1e-4, 0.9999);
    ((-2.0 * c.ln()).max(0.0).sqrt()) / (PI * block_dur_sec)
}

use crate::constellations::{demap_hard, demap_llr_max_log, get_constellation, map_bits, soft_symbols_from_llrs};
use crate::filters::{fft_c64, ifft_c64};
use crate::ldpc::get_ldpc_code;
use crate::linalg::{
    invert_hpd, mat_conj_t, matmul, matvec, median_f64, solve_hpd_multi, uw_toeplitz_matrix,
};
use crate::tables::{closed_form_interleaver, zadoff_chu_sequence, CodeRate, ConstellationId, ZC_ROOT};

pub struct UwCirEstimate {
    /// Flat `(n_blocks + 1) x n_taps` CIR tap estimates at each UW.
    pub h_uws: Vec<Complex64>,
    pub n_taps: usize,
    /// Flat `n_blocks x n_block` frequency-domain channel estimates `H(f)`.
    pub h_blocks: Vec<Complex64>,
    /// Un-shrunk 16-bin passband amplitude response `|H(f)|` in dB (computed from time-averaged
    /// LS CIR so Empirical-Bayes tap shrinkage never hides SSB IF-filter roll-off from coaching).
    pub ch_h_profile_db: Vec<f32>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub coh: f64,
    pub n_start: usize,
    pub n_obs: usize,
}

/// Compute `(rms_delay_spread_ms, doppler_coherence)` from UW CIR taps.
#[allow(clippy::too_many_arguments)]
pub fn measure_uw_channel_metrics(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    baud: f64,
) -> (f64, f64) {
    let n_block = n_data + n_uw;
    if n_blocks < 1 || rx_syms.len() < n_uw + n_blocks * n_block {
        return (0.0, 0.0);
    }
    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, ZC_ROOT);
    let uh = mat_conj_t(&u, n_obs, n_taps);
    let mut gram = matmul(&uh, &u, n_taps, n_obs, n_taps);
    for i in 0..n_taps {
        gram[i * n_taps + i].re += 1e-4;
    }
    let pinv_ls = solve_hpd_multi(&gram, n_taps, &uh, n_obs);

    let mut h_arr = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
    let mut resid_pwrs = Vec::with_capacity(n_blocks + 1);
    let dof = n_obs.saturating_sub(n_taps).max(1) as f64;
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_ls, y_obs, n_taps, n_obs);
        let pred = matvec(&u, &hk, n_obs, n_taps);
        let mut res2 = 0.0f64;
        for i in 0..n_obs {
            res2 += (y_obs[i] - pred[i]).norm_sqr();
        }
        resid_pwrs.push(res2 / dof);
        h_arr[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
    }

    let est_noise_var = median_f64(&resid_pwrs).max(1e-8);

    let mut pdp = vec![0.0f64; n_taps];
    for k in 0..=n_blocks {
        for t in 0..n_taps {
            pdp[t] += h_arr[k * n_taps + t].norm_sqr();
        }
    }
    let inv_k = 1.0 / ((n_blocks + 1) as f64);
    let mut p_max = 0.0f64;
    let mut argmax_t = 0usize;
    for (t, v) in pdp.iter_mut().enumerate() {
        *v *= inv_k;
        if *v > p_max {
            p_max = *v;
            argmax_t = t;
        }
    }
    let thresh = (0.05 * p_max).max(3.0 * est_noise_var / (n_obs.max(1) as f64));
    let mut active = vec![false; n_taps];
    let mut any_active = false;
    for t in 0..n_taps {
        if pdp[t] >= thresh {
            active[t] = true;
            any_active = true;
        }
    }
    if !any_active && n_taps > 0 {
        active[argmax_t] = true;
    }

    // Active-tap LS-noise-debiased adjacent-UW temporal coherence:
    //   E[h_k^H h_{k+1}] is unbiased by independent UW thermal noise, whereas
    //   E[||h_k||^2] = P_sig + sigma_w^2 * sum_{t in active} ||pinv_ls[t, :]||^2.
    // Runs post-CFO-removal, so use Re(sum).max(0) rather than |sum|: a residual constant
    // per-block phase rotation (mid-burst CFO step or TCXO drift) drops coherence proportionally
    // to cos(dphi) so ACM and telemetry see the rotation instead of reading ~1.0.
    let coh = if n_blocks >= 2 {
        let mut num_c = Complex64::new(0.0, 0.0);
        let mut p_tot_sum = 0.0f64;
        for k in 0..n_blocks {
            for t in 0..n_taps {
                if !active[t] {
                    continue;
                }
                let a = h_arr[k * n_taps + t];
                let b = h_arr[(k + 1) * n_taps + t];
                num_c += a.conj() * b;
                p_tot_sum += 0.5 * (a.norm_sqr() + b.norm_sqr());
            }
        }
        let inv_nb = 1.0 / (n_blocks as f64);
        let num_mean = num_c.re.max(0.0) * inv_nb;
        let p_tot = p_tot_sum * inv_nb;
        let mut tr_active = 0.0f64;
        for (t, &is_act) in active.iter().enumerate() {
            if !is_act {
                continue;
            }
            for j in 0..n_obs {
                tr_active += pinv_ls[t * n_obs + j].norm_sqr();
            }
        }
        let den_deb = (p_tot - est_noise_var * tr_active)
            .max(0.15 * p_tot)
            .max(1e-12);
        (num_mean / den_deb).clamp(0.0, 1.0)
    } else {
        1.0
    };

    let mut p_sum = 0.0f64;
    let mut tau_mean_num = 0.0f64;
    for (t, &p_val) in pdp.iter().enumerate().take(n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (l_pre as isize)) as f64 / baud) * 1000.0;
            p_sum += p_val;
            tau_mean_num += p_val * lag_ms;
        }
    }
    if p_sum <= 1e-12 {
        return (0.0, coh);
    }
    let tau_mean = tau_mean_num / p_sum;
    let mut tau_var_num = 0.0f64;
    for (t, &p_val) in pdp.iter().enumerate().take(n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (l_pre as isize)) as f64 / baud) * 1000.0;
            let d = lag_ms - tau_mean;
            tau_var_num += p_val * d * d;
        }
    }
    ((tau_var_num / p_sum).max(0.0).sqrt(), coh)
}

/// Blind 2-pass LMMSE CIR estimation at each UW + coherence and noise-variance measurement.
pub fn estimate_uw_cirs(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
) -> UwCirEstimate {
    let n_block = n_data + n_uw;
    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, ZC_ROOT);
    let uh = mat_conj_t(&u, n_obs, n_taps);
    let gram0 = matmul(&uh, &u, n_taps, n_obs, n_taps);

    let mut gram_ls = gram0.clone();
    for i in 0..n_taps {
        gram_ls[i * n_taps + i].re += 1e-4;
    }
    let pinv_ls = solve_hpd_multi(&gram_ls, n_taps, &uh, n_obs);

    let mut h_ls_all = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
    let mut h_ls_mean = vec![Complex64::new(0.0, 0.0); n_taps];
    let mut resid_pwrs = Vec::with_capacity(n_blocks + 1);
    let mut sig_pwrs = Vec::with_capacity(n_blocks + 1);
    let mut pdp = vec![0.0f64; n_taps];
    let dof_usize = n_obs.saturating_sub(n_taps).max(1);
    let dof = dof_usize as f64;
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_ls, y_obs, n_taps, n_obs);
        let pred = matvec(&u, &hk, n_obs, n_taps);
        let mut res2 = 0.0f64;
        for i in 0..n_obs {
            res2 += (y_obs[i] - pred[i]).norm_sqr();
        }
        let mut sp = 0.0f64;
        for t in 0..n_taps {
            let p = hk[t].norm_sqr();
            sp += p;
            pdp[t] += p;
            h_ls_mean[t] += hk[t];
        }
        h_ls_all[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
        resid_pwrs.push(res2 / dof);
        sig_pwrs.push(sp);
    }
    let inv_k = 1.0 / ((n_blocks + 1) as f64);
    for v in &mut pdp {
        *v *= inv_k;
    }
    for v in &mut h_ls_mean {
        *v *= inv_k;
    }

    let est_sig_raw = median_f64(&sig_pwrs).max(1e-18);
    let est_noise_var = median_f64(&resid_pwrs)
        .max(est_sig_raw * 1e-6)
        .max(1e-18);

    // Compute per-tap LS noise projection gain for both Narrow and Wide so we can:
    //  1. apply an Empirical-Bayes sparse per-tap PDP prior (eliminating empty-tap CIR noise),
    //  2. compute active-tap LS-noise-debiased temporal coherence `coh` (eliminating false
    //     TV-MMSE triggers on non-fading AWGN bursts at 6-12 dB).
    let mut tap_noise_gain = vec![0.0f64; n_taps];
    let mut total_noise_gain = 0.0f64;
    for t in 0..n_taps {
        let g: f64 = pinv_ls[t * n_obs..(t + 1) * n_obs]
            .iter()
            .map(|v| v.norm_sqr())
            .sum();
        tap_noise_gain[t] = g;
        total_noise_gain += g;
    }
    let est_sig_pwr = (est_sig_raw - est_noise_var * total_noise_gain)
        .max(0.05 * est_sig_raw)
        .max(1e-18);
    // Narrow mode subtracts LS noise projection from est_snr_db (calibrated to NARROW_GEAR_LADDER);
    // Wide mode preserves the calibrated `est_sig_raw / est_noise_var` SNR scale so sub-0 dB G1/G0
    // fallback and fading hysteresis floors stay anchored to GEAR_LADDER.
    let est_snr_db = if n_data <= 48 {
        10.0 * (est_sig_pwr / est_noise_var).log10()
    } else {
        10.0 * (est_sig_raw / est_noise_var).log10()
    };

    let mut gram_lmmse = gram0;
    let (tap_floor_scale, reg_max) = if n_data <= 48 {
        (1e-3, 1e3)
    } else {
        // Wide mode (15 taps, 18 obs): a 1e-5 floor with reg up to 1e4 shrinks empty noise taps
        // by ~27 dB at high SNR while leaving real multipath/IF-filter taps > -30 dB untouched.
        (1e-5, 1e4)
    };
    let tap_floor = (est_sig_pwr * tap_floor_scale).max(1e-18);
    let main_floor = (est_sig_pwr / (n_taps as f64)).max(1e-18);
    for t in 0..n_taps {
        let mut prior = (pdp[t] - est_noise_var * tap_noise_gain[t]).max(tap_floor);
        if t == l_pre {
            prior = prior.max(main_floor);
        }
        let reg = (est_noise_var / prior).clamp(1e-6, reg_max);
        gram_lmmse[t * n_taps + t].re += reg;
    }
    let pinv_lmmse = solve_hpd_multi(&gram_lmmse, n_taps, &uh, n_obs);

    let mut h_uws = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_lmmse, y_obs, n_taps, n_obs);
        h_uws[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
    }

    // Active-tap LS-noise-debiased adjacent-UW coherence (matches `measure_uw_channel_metrics`).
    let mut p_max = 0.0f64;
    let mut argmax_t = 0usize;
    for (t, &v) in pdp.iter().enumerate() {
        if v > p_max {
            p_max = v;
            argmax_t = t;
        }
    }
    let act_thresh = (0.05 * p_max).max(3.0 * est_noise_var / (n_obs.max(1) as f64));
    let mut active = vec![false; n_taps];
    let mut any_active = false;
    for t in 0..n_taps {
        if pdp[t] >= act_thresh {
            active[t] = true;
            any_active = true;
        }
    }
    if !any_active && n_taps > 0 {
        active[argmax_t] = true;
    }
    let coh = if n_blocks >= 2 {
        let mut num_c = Complex64::new(0.0, 0.0);
        let mut p_tot_sum = 0.0f64;
        for k in 0..n_blocks {
            for t in 0..n_taps {
                if !active[t] {
                    continue;
                }
                let a = h_ls_all[k * n_taps + t];
                let b = h_ls_all[(k + 1) * n_taps + t];
                num_c += a.conj() * b;
                p_tot_sum += 0.5 * (a.norm_sqr() + b.norm_sqr());
            }
        }
        let inv_nb = 1.0 / (n_blocks as f64);
        let num_mean = num_c.re.max(0.0) * inv_nb;
        let p_tot = p_tot_sum * inv_nb;
        let tr_active: f64 = active
            .iter()
            .enumerate()
            .filter(|(_, &is_act)| is_act)
            .map(|(t, _)| tap_noise_gain[t])
            .sum();
        let den_deb = (p_tot - est_noise_var * tr_active)
            .max(0.15 * p_tot)
            .max(1e-12);
        (num_mean / den_deb).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // Un-shrunk passband profile from LS CIR so narrow-IF coaching and Shannon diagnostics see
    // true filter edges. Use coherent complex average only on stationary channels (coh > 0.96);
    // on fading/Doppler channels average |H_k(f)|^2 non-coherently across UWs so phase rotation
    // never cancels the signal or injects bogus notches.
    let ch_h_profile_db = if coh > 0.96 {
        let mut h_circ_ls = vec![Complex64::new(0.0, 0.0); n_block];
        for (t, &hm) in h_ls_mean.iter().enumerate().take(n_taps) {
            let lag = (t as isize) - (l_pre as isize);
            let idx = lag.rem_euclid(n_block as isize) as usize;
            h_circ_ls[idx] = hm;
        }
        let hf_ls = fft_c64(&h_circ_ls, n_block);
        summarize_h_profile_db(&hf_ls, 1, n_block, H_PROFILE_BINS)
    } else {
        let n_uw_cnt = n_blocks + 1;
        let mut hf_all = vec![Complex64::new(0.0, 0.0); n_uw_cnt * n_block];
        let mut h_circ_ls = vec![Complex64::new(0.0, 0.0); n_block];
        for k in 0..n_uw_cnt {
            h_circ_ls.fill(Complex64::new(0.0, 0.0));
            for t in 0..n_taps {
                let lag = (t as isize) - (l_pre as isize);
                let idx = lag.rem_euclid(n_block as isize) as usize;
                h_circ_ls[idx] = h_ls_all[k * n_taps + t];
            }
            let hf_k = fft_c64(&h_circ_ls, n_block);
            hf_all[k * n_block..(k + 1) * n_block].copy_from_slice(&hf_k);
        }
        summarize_h_profile_db(&hf_all, n_uw_cnt, n_block, H_PROFILE_BINS)
    };

    let mut h_blocks = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
    let wide_6uw_thresh = if n_data <= 48 { 0.96 } else { 0.990 };
    for k in 0..n_blocks {
        let mut h_mid = vec![Complex64::new(0.0, 0.0); n_taps];
        if coh > wide_6uw_thresh {
            let lo = k.saturating_sub(2);
            let hi = (k + 4).min(n_blocks + 1);
            let inv_cnt = 1.0 / ((hi - lo) as f64);
            for j in lo..hi {
                for t in 0..n_taps {
                    h_mid[t] += h_uws[j * n_taps + t] * inv_cnt;
                }
            }
        } else {
            for t in 0..n_taps {
                h_mid[t] = (h_uws[k * n_taps + t] + h_uws[(k + 1) * n_taps + t]) * 0.5;
            }
        }
        let mut h_circ = vec![Complex64::new(0.0, 0.0); n_block];
        for (t, &hm) in h_mid.iter().enumerate().take(n_taps) {
            let lag = (t as isize) - (l_pre as isize);
            let idx = lag.rem_euclid(n_block as isize) as usize;
            h_circ[idx] = hm;
        }
        let hf = fft_c64(&h_circ, n_block);
        h_blocks[k * n_block..(k + 1) * n_block].copy_from_slice(&hf);
    }

    UwCirEstimate {
        h_uws,
        n_taps,
        h_blocks,
        ch_h_profile_db,
        est_noise_var,
        est_snr_db,
        coh,
        n_start,
        n_obs,
    }
}

/// Build per-block time-varying banded channel matrices `H_tv` (`n_y x n_data`) and UW-subtracted `y_clean`.
#[allow(clippy::too_many_arguments)]
fn build_tv_mmse_blocks(
    rx_syms: &[Complex64],
    cir: &UwCirEstimate,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
) -> (Vec<Vec<Complex64>>, Vec<Vec<Complex64>>, usize) {
    let n_block = n_data + n_uw;
    let n_taps = cir.n_taps;
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let uw_center = (cir.n_start as f64) + 0.5 * ((cir.n_obs - 1) as f64);
    let y_rel_lo = n_uw - l_pre;
    let y_rel_hi = n_uw + n_data + l_post;
    let n_y = y_rel_hi - y_rel_lo;

    let t_pos: Vec<f64> = (0..n_y)
        .map(|row_i| (((y_rel_lo + row_i) as f64) - uw_center) / (n_block as f64))
        .collect();

    let mut h_list = Vec::with_capacity(n_blocks);
    let mut y_clean_list = Vec::with_capacity(n_blocks);

    for k in 0..n_blocks {
        let mut h_row = vec![Complex64::new(0.0, 0.0); n_y * n_taps];
        if cir.coh > 0.996 && n_blocks >= 4 {
            let lo = k.saturating_sub(2);
            let hi = (k + 4).min(n_blocks + 1);
            let inv_cnt = 1.0 / ((hi - lo) as f64);
            let mut mean_h = vec![Complex64::new(0.0, 0.0); n_taps];
            for j in lo..hi {
                for (t, slot) in mean_h.iter_mut().enumerate().take(n_taps) {
                    *slot += cir.h_uws[j * n_taps + t] * inv_cnt;
                }
            }
            for row_i in 0..n_y {
                h_row[row_i * n_taps..(row_i + 1) * n_taps].copy_from_slice(&mean_h);
            }
        } else if n_blocks >= 3 && cir.est_snr_db >= 14.0 {
            let km1 = k.saturating_sub(1);
            let kp2 = (k + 2).min(n_blocks);
            let p0 = &cir.h_uws[km1 * n_taps..(km1 + 1) * n_taps];
            let p1 = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
            let p2 = &cir.h_uws[(k + 1) * n_taps..(k + 2) * n_taps];
            let p3 = &cir.h_uws[kp2 * n_taps..(kp2 + 1) * n_taps];
            for row_i in 0..n_y {
                let t = t_pos[row_i];
                let t2 = t * t;
                let t3 = t2 * t;
                for tap in 0..n_taps {
                    h_row[row_i * n_taps + tap] = ((p1[tap] * 2.0)
                        + (-p0[tap] + p2[tap]) * t
                        + (p0[tap] * 2.0 - p1[tap] * 5.0 + p2[tap] * 4.0 - p3[tap]) * t2
                        + (-p0[tap] + p1[tap] * 3.0 - p2[tap] * 3.0 + p3[tap]) * t3)
                        * 0.5;
                }
            }
        } else {
            let h0 = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
            let h1 = &cir.h_uws[(k + 1) * n_taps..(k + 2) * n_taps];
            for row_i in 0..n_y {
                let t = t_pos[row_i];
                let omt = 1.0 - t;
                for tap in 0..n_taps {
                    h_row[row_i * n_taps + tap] = h0[tap] * omt + h1[tap] * t;
                }
            }
        }

        let mut h_mat = vec![Complex64::new(0.0, 0.0); n_y * n_data];
        let mut uw_contrib = vec![Complex64::new(0.0, 0.0); n_y];
        for row_i in 0..n_y {
            let r = (y_rel_lo + row_i) as isize;
            for tap in 0..n_taps {
                let lag = (tap as isize) - (l_pre as isize);
                let src = r - lag;
                let hv = h_row[row_i * n_taps + tap];
                if src >= 0 && (src as usize) < n_uw {
                    uw_contrib[row_i] += hv * uw[src as usize];
                } else if src >= (n_uw as isize) && (src as usize) < n_uw + n_data {
                    h_mat[row_i * n_data + ((src as usize) - n_uw)] += hv;
                } else if src >= ((n_uw + n_data) as isize) && (src as usize) < n_uw + n_data + n_uw {
                    uw_contrib[row_i] += hv * uw[(src as usize) - (n_uw + n_data)];
                }
            }
        }

        let base_off = k * n_block;
        let mut y_clean = Vec::with_capacity(n_y);
        for row_i in 0..n_y {
            y_clean.push(rx_syms[base_off + y_rel_lo + row_i] - uw_contrib[row_i]);
        }
        h_list.push(h_mat);
        y_clean_list.push(y_clean);
    }

    (h_list, y_clean_list, n_y)
}

fn compute_evm_db(eq_data: &[Complex64], const_id: ConstellationId) -> f64 {
    let c = get_constellation(const_id);
    let hard = demap_hard(eq_data, c, 0);
    let ideal = map_bits(&hard, c, 0);
    let err_pwr = eq_data
        .iter()
        .zip(ideal.iter())
        .map(|(&a, &b)| (a - b).norm_sqr())
        .sum::<f64>()
        / (eq_data.len().max(1) as f64);
    10.0 * err_pwr.max(1e-12).log10()
}

pub struct EqualizeLlrsResult {
    pub llrs: Vec<f64>,
    pub eq_data: Vec<Complex64>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub ch_h_profile_db: Vec<f32>,
}

/// 1-pass adaptive equalizer (TV-MMSE on narrow/fading channels, FFT-FDE on static wide) -> bit LLRs.
#[allow(clippy::too_many_arguments)]
pub fn equalize_blocks_to_llrs(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    llr_clip: f64,
) -> EqualizeLlrsResult {
    let cir = estimate_uw_cirs(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post);
    equalize_blocks_to_llrs_with_cir(
        rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, const_id, llr_clip, &cir,
    )
}

/// Same as [`equalize_blocks_to_llrs`], using a precomputed [`UwCirEstimate`].
#[allow(clippy::too_many_arguments)]
pub fn equalize_blocks_to_llrs_with_cir(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    llr_clip: f64,
    cir: &UwCirEstimate,
) -> EqualizeLlrsResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let use_tv = (n_data <= 48) || (cir.coh <= 0.975 && cir.est_snr_db >= 6.0);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];

    if use_tv {
        let (h_list, y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, cir, n_blocks, n_data, n_uw, l_pre, l_post);
        for k in 0..n_blocks {
            let h = &h_list[k];
            let hh = mat_conj_t(h, n_y, n_data);
            let mut a = matmul(&hh, h, n_data, n_y, n_data);
            for i in 0..n_data {
                a[i * n_data + i].re += cir.est_noise_var;
            }
            let a_inv = invert_hpd(&a, n_data);
            let hhy = matvec(&hh, &y_clean_list[k], n_data, n_y);
            let x_mmse = matvec(&a_inv, &hhy, n_data, n_data);
            for i in 0..n_data {
                let diag_inv = a_inv[i * n_data + i].re.max(1e-12);
                let bias = (1.0 - cir.est_noise_var * diag_inv).clamp(1e-6, 1.0 - 1e-9);
                eq_data[k * n_data + i] = x_mmse[i] / bias;
                eq_var[k * n_data + i] = ((1.0 - bias) / bias).max(1e-6);
            }
        }
    } else {
        for k in 0..n_blocks {
            let blk = &rx_syms[n_uw + k * n_block..n_uw + (k + 1) * n_block];
            let yb = fft_c64(blk, n_block);
            let hb = &cir.h_blocks[k * n_block..(k + 1) * n_block];
            let mut wy = Vec::with_capacity(n_block);
            let mut alpha_sum = 0.0f64;
            for f in 0..n_block {
                let h = hb[f];
                let w = h.conj() / (h.norm_sqr() + cir.est_noise_var);
                alpha_sum += (w * h).re;
                wy.push(w * yb[f]);
            }
            let alpha_eq = (alpha_sum / (n_block as f64)).max(1e-6);
            let x_hat = ifft_c64(&wy, n_block);
            let post_var = ((1.0 - alpha_eq) / alpha_eq).max(1e-6);
            for i in 0..n_data {
                eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                eq_var[k * n_data + i] = post_var;
            }
        }
    }

    let llrs = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
    let evm_db = compute_evm_db(&eq_data, const_id);
    let ch_h_profile_db = if cir.ch_h_profile_db.is_empty() {
        summarize_h_profile_db(&cir.h_blocks, n_blocks, n_block, H_PROFILE_BINS)
    } else {
        cir.ch_h_profile_db.clone()
    };
    EqualizeLlrsResult {
        llrs,
        eq_data,
        est_noise_var: cir.est_noise_var,
        est_snr_db: cir.est_snr_db,
        evm_db,
        ch_h_profile_db,
    }
}

pub struct EqualizeDecodeResult {
    pub info_bits: Vec<u8>,
    pub eq_data: Vec<Complex64>,
    pub converged: Vec<bool>,
    pub est_noise_var: f64,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub ch_h_profile_db: Vec<f32>,
}

/// Blind UW LMMSE CIR + Iterative Turbo TV-MMSE / FFT-FDE + QC-LDPC decode.
#[allow(clippy::too_many_arguments)]
pub fn equalize_and_decode_blocks(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    code_rate: CodeRate,
    n_cw: usize,
    interleaver_tag: usize,
    turbo_passes: usize,
    ldpc_max_iter: usize,
    llr_clip: f64,
) -> EqualizeDecodeResult {
    let cir = estimate_uw_cirs(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post);
    equalize_and_decode_blocks_with_cir(
        rx_syms,
        n_blocks,
        n_data,
        n_uw,
        l_pre,
        l_post,
        const_id,
        code_rate,
        n_cw,
        interleaver_tag,
        turbo_passes,
        ldpc_max_iter,
        llr_clip,
        &cir,
    )
}

/// Same as [`equalize_and_decode_blocks`], using a precomputed [`UwCirEstimate`].
#[allow(clippy::too_many_arguments)]
pub fn equalize_and_decode_blocks_with_cir(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    code_rate: CodeRate,
    n_cw: usize,
    interleaver_tag: usize,
    turbo_passes: usize,
    ldpc_max_iter: usize,
    llr_clip: f64,
    cir: &UwCirEstimate,
) -> EqualizeDecodeResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let ldpc = get_ldpc_code(code_rate);
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);

    let total_coded_bits = n_cw * ldpc.n_bits;
    let (perm, inv_perm) = closed_form_interleaver(total_coded_bits, interleaver_tag);
    let slot_bits = n_blocks * n_data * c.bits_per_symbol;
    let use_tv = (n_data <= 48) || (cir.coh <= 0.975 && cir.est_snr_db >= 6.0);
    let passes = turbo_passes.max(1);
    let ldpc_iters = ldpc_max_iter.max(25);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];
    let mut info_hat = vec![0u8; n_cw * ldpc.k_bits];
    let mut converged = vec![false; n_cw];

    if use_tv {
        let (h_list, y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, cir, n_blocks, n_data, n_uw, l_pre, l_post);
        let mut soft_mean_tv = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
        let mut soft_var_tv = vec![1.0f64; n_blocks * n_data];

        for p_idx in 0..passes {
            for k in 0..n_blocks {
                let h = &h_list[k];
                let hh = mat_conj_t(h, n_y, n_data);
                let yc = &y_clean_list[k];
                if p_idx == 0 {
                    let mut a = matmul(&hh, h, n_data, n_y, n_data);
                    for i in 0..n_data {
                        a[i * n_data + i].re += cir.est_noise_var;
                    }
                    let a_inv = invert_hpd(&a, n_data);
                    let hhy = matvec(&hh, yc, n_data, n_y);
                    let x_mmse = matvec(&a_inv, &hhy, n_data, n_data);
                    for i in 0..n_data {
                        let diag_inv = a_inv[i * n_data + i].re.max(1e-12);
                        let bias = (1.0 - cir.est_noise_var * diag_inv).clamp(1e-6, 1.0 - 1e-9);
                        eq_data[k * n_data + i] = x_mmse[i] / bias;
                        eq_var[k * n_data + i] = ((1.0 - bias) / bias).max(1e-6);
                    }
                } else {
                    let sbar = &soft_mean_tv[k * n_data..(k + 1) * n_data];
                    let v_slice = &soft_var_tv[k * n_data..(k + 1) * n_data];
                    let hs = matvec(h, sbar, n_y, n_data);
                    let resid: Vec<Complex64> = yc.iter().zip(hs.iter()).map(|(&a, &b)| a - b).collect();

                    // C_y = (H * diag(v)) @ H^H + noise_var * I_y
                    let mut hv = vec![Complex64::new(0.0, 0.0); n_y * n_data];
                    for r in 0..n_y {
                        for col in 0..n_data {
                            hv[r * n_data + col] = h[r * n_data + col] * v_slice[col].max(1e-5);
                        }
                    }
                    let mut c_y = matmul(&hv, &hh, n_y, n_data, n_y);
                    for i in 0..n_y {
                        c_y[i * n_y + i].re += cir.est_noise_var;
                    }
                    let c_inv_h = solve_hpd_multi(&c_y, n_y, h, n_data);
                    let c_inv_r = solve_hpd_multi(&c_y, n_y, &resid, 1);

                    for col in 0..n_data {
                        let mut beta = 0.0f64;
                        let mut num = Complex64::new(0.0, 0.0);
                        for r in 0..n_y {
                            let h_conj = h[r * n_data + col].conj();
                            beta += (h_conj * c_inv_h[r * n_data + col]).re;
                            num += h_conj * c_inv_r[r];
                        }
                        let beta = beta.max(1e-6);
                        let v_c = v_slice[col].max(1e-5);
                        eq_data[k * n_data + col] = sbar[col] + num / beta;
                        eq_var[k * n_data + col] = ((1.0 / beta) - v_c).max(1e-5);
                    }
                }
            }

            let llrs_all = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat;
            converged = dec.converged;
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let mut ext_full = vec![0.0f64; slot_bits];
            for i in 0..total_coded_bits {
                ext_full[i] = 0.85 * dec.ext_llrs[perm[i]];
            }
            let (sm, sv) = soft_symbols_from_llrs(&ext_full, c, 0);
            soft_mean_tv = sm;
            soft_var_tv = sv;
        }
    } else {
        let mut y_blocks = Vec::with_capacity(n_blocks);
        for k in 0..n_blocks {
            let blk = &rx_syms[n_uw + k * n_block..n_uw + (k + 1) * n_block];
            y_blocks.push(fft_c64(blk, n_block));
        }
        let mut soft_mean = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
        let mut soft_var = vec![1.0f64; n_blocks * n_block];
        for k in 0..n_blocks {
            soft_mean[k * n_block + n_data..(k + 1) * n_block].copy_from_slice(&uw);
            for i in n_data..n_block {
                soft_var[k * n_block + i] = 0.0;
            }
        }

        for p_idx in 0..passes {
            for k in 0..n_blocks {
                let hb = &cir.h_blocks[k * n_block..(k + 1) * n_block];
                let yb = &y_blocks[k];
                if p_idx == 0 {
                    let mut wy = Vec::with_capacity(n_block);
                    let mut alpha_sum = 0.0f64;
                    for f in 0..n_block {
                        let h = hb[f];
                        let w = h.conj() / (h.norm_sqr() + cir.est_noise_var);
                        alpha_sum += (w * h).re;
                        wy.push(w * yb[f]);
                    }
                    let alpha_eq = (alpha_sum / (n_block as f64)).max(1e-6);
                    let x_hat = ifft_c64(&wy, n_block);
                    let post_var = ((1.0 - alpha_eq) / alpha_eq).max(1e-6);
                    for i in 0..n_data {
                        eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                        eq_var[k * n_data + i] = post_var;
                    }
                } else {
                    let sm_blk = &soft_mean[k * n_block..(k + 1) * n_block];
                    let sv_blk = &soft_var[k * n_block..(k + 1) * n_block];
                    let v_bar = (sv_blk.iter().sum::<f64>() / (n_block as f64)).max(1e-4);
                    let s_bar_f = fft_c64(sm_blk, n_block);
                    let mut w_resid = Vec::with_capacity(n_block);
                    let mut beta_sum = 0.0f64;
                    for f in 0..n_block {
                        let h = hb[f];
                        let w_ic = h.conj() / (v_bar * h.norm_sqr() + cir.est_noise_var);
                        beta_sum += (w_ic * h).re;
                        w_resid.push(w_ic * (yb[f] - h * s_bar_f[f]));
                    }
                    let beta = (beta_sum / (n_block as f64)).max(1e-6);
                    let ic_t = ifft_c64(&w_resid, n_block);
                    let post_var = ((1.0 / beta) - v_bar).max(1e-5);
                    for i in 0..n_data {
                        eq_data[k * n_data + i] = ic_t[i] / beta + sm_blk[i];
                        eq_var[k * n_data + i] = post_var;
                    }
                }
            }

            let llrs_all = demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip);
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat;
            converged = dec.converged;
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let mut ext_full = vec![0.0f64; slot_bits];
            for i in 0..total_coded_bits {
                ext_full[i] = 0.85 * dec.ext_llrs[perm[i]];
            }
            let (sm, sv) = soft_symbols_from_llrs(&ext_full, c, 0);
            for k in 0..n_blocks {
                soft_mean[k * n_block..k * n_block + n_data]
                    .copy_from_slice(&sm[k * n_data..(k + 1) * n_data]);
                soft_var[k * n_block..k * n_block + n_data]
                    .copy_from_slice(&sv[k * n_data..(k + 1) * n_data]);
            }
        }
    }

    let evm_db = compute_evm_db(&eq_data, const_id);
    let ch_h_profile_db = if cir.ch_h_profile_db.is_empty() {
        summarize_h_profile_db(&cir.h_blocks, n_blocks, n_block, H_PROFILE_BINS)
    } else {
        cir.ch_h_profile_db.clone()
    };
    EqualizeDecodeResult {
        info_bits: info_hat,
        eq_data,
        converged,
        est_noise_var: cir.est_noise_var,
        est_snr_db: cir.est_snr_db,
        evm_db,
        ch_h_profile_db,
    }
}

/// Estimate a 25-tap (`-8..+16` symbols, `-3.33..+6.67 ms`) wide-mode CIR from the 256-symbol
/// known preamble combined with smoothed per-UW complex scalar gain/phase tracking (`g_k`).
///
/// Rescues sharp ~2.4 kHz SSB transceiver filters and long echoes whose impulse response rings
/// past the 15-tap UW window (`l_post = 11`, `+4.58 ms`), while tracking preamble-to-payload AGC
/// settle and slow phase wander on quasi-static channels. Returns `None` if the preamble/UW
/// energy is degenerate or scalar UW coherence drops below `0.95` (time-varying fading channels
/// stay on the per-UW equalizer).
///
/// Note: the returned `UwCirEstimate` is intended for static frequency-domain equalization in
/// `equalize_*_with_cir`: `h_blocks` holds the full 25-tap per-block FFT response, `coh` is set
/// to `0.99` so `use_tv = false`, and `h_uws` is zero-filled (unused when `use_tv = false`).
pub fn estimate_preamble_wide_cir(
    pre_rx_syms: &[Complex64],
    pay_rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre_uw: usize,
    l_post_uw: usize,
) -> Option<UwCirEstimate> {
    let pre = crate::tables::lfsr_preamble_symbols(false);
    if pre_rx_syms.len() < pre.len() || n_data <= 48 || n_blocks == 0 {
        return None;
    }
    let n_block = n_data + n_uw;
    if pay_rx_syms.len() < n_uw + n_blocks * n_block {
        return None;
    }
    let l_pre: isize = 8;
    let l_post: isize = 16;
    let n_taps = (l_pre + l_post + 1) as usize; // 25
    let row_lo = l_post as usize;
    let row_hi = pre.len().saturating_sub(l_pre as usize);
    if row_hi <= row_lo + n_taps {
        return None;
    }
    let n_obs = row_hi - row_lo;
    let mut a = vec![Complex64::new(0.0, 0.0); n_obs * n_taps];
    let mut y_pre = vec![Complex64::new(0.0, 0.0); n_obs];
    for r in 0..n_obs {
        let idx = row_lo + r;
        y_pre[r] = pre_rx_syms[idx];
        for t in 0..n_taps {
            let lag = (t as isize) - l_pre;
            let src = ((idx as isize) - lag) as usize;
            a[r * n_taps + t] = pre[src];
        }
    }
    let ah = mat_conj_t(&a, n_obs, n_taps);
    let gram0 = matmul(&ah, &a, n_taps, n_obs, n_taps);
    let ahy = matvec(&ah, &y_pre, n_taps, n_obs);
    let mut gram_ls = gram0.clone();
    for i in 0..n_taps {
        gram_ls[i * n_taps + i].re += 1e-4;
    }
    let hp_ls = solve_hpd_multi(&gram_ls, n_taps, &ahy, 1);
    let pred_pre = matvec(&a, &hp_ls, n_obs, n_taps);
    let dof = (n_obs - n_taps).max(1) as f64;
    let mut res2 = 0.0f64;
    for i in 0..n_obs {
        res2 += (y_pre[i] - pred_pre[i]).norm_sqr();
    }
    let sig_p: f64 = hp_ls.iter().map(|v| v.norm_sqr()).sum();
    if !sig_p.is_finite() || sig_p <= 1e-18 {
        return None;
    }
    let nv_pre = (res2 / dof).max(sig_p * 1e-6).max(1e-18);

    // Empirical-Bayes per-tap prior on the 207-dof preamble LS estimate
    let gram_inv = invert_hpd(&gram_ls, n_taps);
    let mut gram_eb = gram0.clone();
    let tap_floor = (sig_p * 1e-5).max(1e-18);
    for t in 0..n_taps {
        let ng = gram_inv[t * n_taps + t].re.max(0.0);
        let prior = (hp_ls[t].norm_sqr() - nv_pre * ng).max(tap_floor);
        let reg = (nv_pre / prior).clamp(1e-4, 1e4);
        gram_eb[t * n_taps + t].re += reg;
    }
    let mut hp = solve_hpd_multi(&gram_eb, n_taps, &ahy, 1);

    // Predicted UW response for scalar complex gain/phase tracking `g_k` and residual noise.
    // Use [14..29] (15 symbols) for low-variance `g_k` estimation on noisy bursts, and the
    // strictly ISI-free interior [l_post .. n_uw - l_pre] = [16..24] for `uw_res2` so `nv_uw`
    // and `est_snr_db` have zero data-ISI bias even with strong echoes at lags +15..+16 or -8..-4.
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let i0 = 14usize.min(n_uw);
    let i1 = 29usize.min(n_uw);
    let r0 = (l_post as usize).min(n_uw);
    let r1 = n_uw.saturating_sub(l_pre as usize);
    if i1 <= i0 + 4 || r1 <= r0 + 4 {
        return None;
    }
    let compute_uw_fit = |h_vec: &[Complex64]| -> Option<(Vec<Complex64>, Vec<f64>, f64)> {
        let mut uw_hat = vec![Complex64::new(0.0, 0.0); n_uw];
        for (idx_u, slot) in uw_hat.iter_mut().enumerate() {
            let mut s = Complex64::new(0.0, 0.0);
            for (t, &hv) in h_vec.iter().enumerate() {
                let lag = (t as isize) - l_pre;
                let j = (idx_u as isize) - lag;
                if j >= 0 && (j as usize) < n_uw {
                    s += hv * uw[j as usize];
                }
            }
            *slot = s;
        }
        let u_ref = &uw_hat[i0..i1];
        let u_res = &uw_hat[r0..r1];
        let denom: f64 = u_ref.iter().map(|v| v.norm_sqr()).sum();
        if !denom.is_finite() || denom <= 1e-18 {
            return None;
        }
        let mut gk_vec = Vec::with_capacity(n_blocks + 1);
        let mut res_vec = Vec::with_capacity(n_blocks + 1);
        for k in 0..=n_blocks {
            let off = k * n_block;
            let y_u = &pay_rx_syms[off + i0..off + i1];
            let mut num = Complex64::new(0.0, 0.0);
            for (ur, yu) in u_ref.iter().zip(y_u.iter()) {
                num += ur.conj() * (*yu);
            }
            let gk = num / denom;
            let y_r = &pay_rx_syms[off + r0..off + r1];
            let mut r2 = 0.0f64;
            for (ur, yr) in u_res.iter().zip(y_r.iter()) {
                r2 += (*yr - gk * (*ur)).norm_sqr();
            }
            gk_vec.push(gk);
            res_vec.push(r2 / ((r1 - r0) as f64));
        }
        let g_coh = if n_blocks >= 1 {
            let mut num_c = Complex64::new(0.0, 0.0);
            let mut den_c = 0.0f64;
            for k in 0..n_blocks {
                num_c += gk_vec[k].conj() * gk_vec[k + 1];
                den_c += gk_vec[k].norm() * gk_vec[k + 1].norm();
            }
            (num_c.re / den_c.max(1e-12)).max(0.0)
        } else {
            1.0
        };
        Some((gk_vec, res_vec, g_coh))
    };

    let (mut g_k, mut uw_res2, mut g_coh) = compute_uw_fit(&hp)?;
    if g_coh < 0.95 {
        return None;
    }

    // Burst-wide shape stationarity check (`coh_long`): compare g_k-normalized UW interior
    // vectors across the first, middle, and final thirds of the burst. On ITU-R Moderate (0.5 Hz)
    // `g_coh` between adjacent blocks can be ~0.996 even while the multipath shape rotates across
    // a 5 s burst; checking long-lag consistency prevents stale static 25-tap CIRs on fading paths
    // while safely allowing AGC gain steps (removed by `g_k` normalization).
    let n_r = r1 - r0;
    let mut coh_long = 1.0f64;
    if n_blocks >= 6 {
        let mut thirds = vec![vec![Complex64::new(0.0, 0.0); n_r]; 3];
        let mut counts = [0usize; 3];
        for (k, &gk) in g_k.iter().enumerate() {
            let g2 = gk.norm_sqr();
            if g2 <= 1e-12 {
                continue;
            }
            let bucket = ((k * 3) / (n_blocks + 1)).min(2);
            let off = k * n_block;
            let inv_g = gk.conj() / g2;
            for r in 0..n_r {
                thirds[bucket][r] += pay_rx_syms[off + r0 + r] * inv_g;
            }
            counts[bucket] += 1;
        }
        if counts[0] > 0 && counts[1] > 0 && counts[2] > 0 {
            for b in 0..3 {
                let inv_c = 1.0 / (counts[b] as f64);
                for v in &mut thirds[b] {
                    *v *= inv_c;
                }
            }
            let pair_coh = |x: &[Complex64], y: &[Complex64]| -> f64 {
                let mut num = Complex64::new(0.0, 0.0);
                let mut dx = 0.0f64;
                let mut dy = 0.0f64;
                for (&a, &b) in x.iter().zip(y.iter()) {
                    num += a.conj() * b;
                    dx += a.norm_sqr();
                    dy += b.norm_sqr();
                }
                (num.re / (dx * dy).sqrt().max(1e-12)).clamp(0.0, 1.0)
            };
            coh_long = pair_coh(&thirds[0], &thirds[2])
                .min(pair_coh(&thirds[0], &thirds[1]))
                .min(pair_coh(&thirds[1], &thirds[2]));
            if coh_long < 0.85 {
                return None;
            }
        }
    }

    let mean_g2_init = g_k.iter().map(|v| v.norm_sqr()).sum::<f64>() / (g_k.len() as f64);
    if !mean_g2_init.is_finite() || mean_g2_init <= 1e-18 {
        return None;
    }

    // Joint Preamble + All-UW interior [r0..r1] 25-tap Empirical-Bayes CIR refinement on proven
    // burst-stationary channels: fuses 232 preamble observations with `8 * (n_blocks + 1)` strictly
    // ISI-free payload UW observations (~1,000 total obs on a 95-block burst), pushing post-EQ EVM
    // within ~0.05-0.10 dB of an oracle CIR on AWGN and SSB-filtered groundwave links.
    let nv_uw_init = median_f64(&uw_res2).max(1e-18);
    let res_consistent = nv_uw_init <= (nv_pre * mean_g2_init).max(1e-18) * 3.5;
    if n_blocks >= 4 && g_coh >= 0.985 && coh_long >= 0.96 && res_consistent {
        let mut ur_mat = vec![Complex64::new(0.0, 0.0); n_r * n_taps];
        for r in 0..n_r {
            let idx_u = r0 + r;
            for t in 0..n_taps {
                let lag = (t as isize) - l_pre;
                let src = (idx_u as isize) - lag;
                if src >= 0 && (src as usize) < n_uw {
                    ur_mat[r * n_taps + t] = uw[src as usize];
                }
            }
        }
        let ur_h = mat_conj_t(&ur_mat, n_r, n_taps);
        let ur_gram = matmul(&ur_h, &ur_mat, n_taps, n_r, n_taps);
        // Weight UW normal equations by noise-variance ratio `nv_pre / nv_uw_init` (capped so
        // an AGC drop cannot over-weight noisy UWs over the preamble).
        let w_uw = (nv_pre / nv_uw_init).clamp(0.1, 4.0);
        let mut sum_g2 = 0.0f64;
        let mut sum_y = vec![Complex64::new(0.0, 0.0); n_r];
        for (k, &gk) in g_k.iter().enumerate() {
            sum_g2 += gk.norm_sqr();
            let off = k * n_block;
            let gc = gk.conj();
            for r in 0..n_r {
                sum_y[r] += pay_rx_syms[off + r0 + r] * gc;
            }
        }
        let ur_hy = matvec(&ur_h, &sum_y, n_taps, n_r);
        let scale_g = w_uw * sum_g2;
        let mut gram_j = gram0.clone();
        let mut ahy_j = ahy;
        for i in 0..(n_taps * n_taps) {
            gram_j[i] += ur_gram[i] * scale_g;
        }
        for i in 0..n_taps {
            ahy_j[i] += ur_hy[i] * w_uw;
        }
        let mut gram_j_ls = gram_j.clone();
        for i in 0..n_taps {
            gram_j_ls[i * n_taps + i].re += 1e-4;
        }
        let hp_j_ls = solve_hpd_multi(&gram_j_ls, n_taps, &ahy_j, 1);
        let gram_j_inv = invert_hpd(&gram_j_ls, n_taps);
        let sig_j: f64 = hp_j_ls.iter().map(|v| v.norm_sqr()).sum();
        if sig_j.is_finite() && sig_j > 1e-18 {
            // Exact weighted-LS sandwich covariance:
            //   Cov(hp_j_ls) = G_j^{-1} (nv_pre * G_pre + w_uw^2 * nv_uw_init * sum_g2 * G_uw) G_j^{-1}
            // Reduces to nv_pre * G_j^{-1} when w_uw is unclamped and stays exact on clamp edges.
            let cov_uw_scale = w_uw * w_uw * nv_uw_init * sum_g2;
            let mut noise_mid = vec![Complex64::new(0.0, 0.0); n_taps * n_taps];
            for i in 0..(n_taps * n_taps) {
                noise_mid[i] = gram0[i] * nv_pre + ur_gram[i] * cov_uw_scale;
            }
            let tmp_cov = matmul(&gram_j_inv, &noise_mid, n_taps, n_taps, n_taps);
            let mut gram_j_eb = gram_j;
            let tf_j = (sig_j * 1e-5).max(1e-18);
            for t in 0..n_taps {
                let mut tap_nv = 0.0f64;
                for j in 0..n_taps {
                    tap_nv += (tmp_cov[t * n_taps + j] * gram_j_inv[j * n_taps + t]).re;
                }
                let prior = (hp_j_ls[t].norm_sqr() - tap_nv.max(0.0)).max(tf_j);
                let reg = (nv_pre / prior).clamp(1e-4, 1e4);
                gram_j_eb[t * n_taps + t].re += reg;
            }
            let hp_j = solve_hpd_multi(&gram_j_eb, n_taps, &ahy_j, 1);
            if let Some((gk_j, res_j, gcoh_j)) = compute_uw_fit(&hp_j) {
                if gcoh_j >= 0.95 {
                    hp = hp_j;
                    g_k = gk_j;
                    uw_res2 = res_j;
                    g_coh = gcoh_j;
                }
            }
        }
    }

    let mean_g2 = g_k.iter().map(|v| v.norm_sqr()).sum::<f64>() / (g_k.len() as f64);
    if !mean_g2.is_finite() || mean_g2 <= 1e-18 {
        return None;
    }
    let nv_uw = median_f64(&uw_res2)
        .max(nv_pre * mean_g2 * 0.25)
        .max(1e-18);
    let mut h_circ = vec![Complex64::new(0.0, 0.0); n_block];
    for (t, &hv) in hp.iter().enumerate() {
        let lag = (t as isize) - l_pre;
        let idx = lag.rem_euclid(n_block as isize) as usize;
        h_circ[idx] = hv;
    }
    let h_one = fft_c64(&h_circ, n_block);
    let ch_h_profile_db = summarize_h_profile_db(&h_one, 1, n_block, H_PROFILE_BINS);
    let mut h_blocks = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
    for k in 0..n_blocks {
        let g_avg = if g_coh >= 0.995 {
            let lo = k.saturating_sub(4);
            let hi = (k + 6).min(n_blocks + 1);
            let mut sum = Complex64::new(0.0, 0.0);
            for &gv in &g_k[lo..hi] {
                sum += gv;
            }
            sum / ((hi - lo) as f64)
        } else {
            (g_k[k] + g_k[k + 1]) * 0.5
        };
        for f in 0..n_block {
            h_blocks[k * n_block + f] = h_one[f] * g_avg;
        }
    }

    let est_sig = (hp.iter().map(|v| v.norm_sqr()).sum::<f64>() * mean_g2).max(1e-18);
    let est_snr_db = 10.0 * (est_sig / nv_uw).log10();

    let n_uw_taps = l_pre_uw + l_post_uw + 1;
    Some(UwCirEstimate {
        h_uws: vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_uw_taps],
        h_blocks,
        ch_h_profile_db,
        est_noise_var: nv_uw,
        est_snr_db,
        coh: 0.995,
        n_start: l_post_uw,
        n_obs: n_uw.saturating_sub(l_pre_uw + l_post_uw),
        n_taps: n_uw_taps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    struct Lcg(u64);
    impl Lcg {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0
        }
        fn uniform(&mut self) -> f64 {
            ((self.next_u64() >> 11) as f64 + 0.5) / ((1u64 << 53) as f64)
        }
        fn gauss(&mut self) -> f64 {
            let (u1, u2) = (self.uniform(), self.uniform());
            (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
        }
    }

    /// Build a narrow-mode UW+data symbol stream passed through a fixed multi-tap CIR + AWGN.
    fn synth_narrow_stream(
        n_blocks: usize,
        taps: &[(isize, Complex64)],
        snr_db: f64,
        seed: u64,
    ) -> Vec<Complex64> {
        let n_data = 24usize;
        let n_uw = 16usize;
        let n_block = n_data + n_uw;
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let mut rng = Lcg(seed);
        let total = n_uw + n_blocks * n_block;
        let mut tx = Vec::with_capacity(total);
        tx.extend_from_slice(&uw);
        for _ in 0..n_blocks {
            for _ in 0..n_data {
                let b = if (rng.next_u64() & 1) == 0 { 1.0 } else { -1.0 };
                tx.push(Complex64::new(b, 0.0));
            }
            tx.extend_from_slice(&uw);
        }
        let tap_pwr: f64 = taps.iter().map(|(_, h)| h.norm_sqr()).sum();
        let nvar = tap_pwr / 10f64.powf(snr_db / 10.0);
        let sd = (nvar / 2.0).sqrt();
        let mut rx = vec![Complex64::new(0.0, 0.0); total];
        for (i, rx_slot) in rx.iter_mut().enumerate().take(total) {
            let mut acc = Complex64::new(0.0, 0.0);
            for &(lag, h) in taps {
                let src = (i as isize) - lag;
                if src >= 0 && (src as usize) < total {
                    acc += h * tx[src as usize];
                }
            }
            *rx_slot = acc + Complex64::new(rng.gauss() * sd, rng.gauss() * sd);
        }
        rx
    }

    #[test]
    fn narrow_eb_lmmse_shrinks_empty_taps_and_preserves_multipath_taps() {
        let n_blocks = 24usize;
        let (n_data, n_uw, l_pre, l_post) = (24, 16, 2, 3);
        let n_taps = l_pre + l_post + 1;

        // 1. Flat 1-tap AWGN at +2.0 dB: SNR estimate is unbiased and inactive taps are shrunk.
        let mut snrs = Vec::new();
        let mut main_p = 0.0f64;
        let mut side_p = 0.0f64;
        for seed in 1..=16u64 {
            let rx = synth_narrow_stream(n_blocks, &[(0, Complex64::new(1.0, 0.0))], 2.0, seed);
            let cir = estimate_uw_cirs(&rx, n_blocks, n_data, n_uw, l_pre, l_post);
            snrs.push(cir.est_snr_db);
            for k in 0..=n_blocks {
                for t in 0..n_taps {
                    let p = cir.h_uws[k * n_taps + t].norm_sqr();
                    if t == l_pre {
                        main_p += p;
                    } else {
                        side_p += p;
                    }
                }
            }
        }
        let mean_snr = snrs.iter().sum::<f64>() / (snrs.len() as f64);
        assert!(
            (mean_snr - 2.0).abs() < 1.0,
            "narrow AWGN +2 dB SNR should be unbiased (within 1 dB), got {mean_snr:.2} dB"
        );
        let mean_side_rel = (side_p / ((n_taps - 1) as f64)) / main_p.max(1e-12);
        assert!(
            mean_side_rel < 0.03,
            "empty narrow taps should be strongly shrunk (< -15 dB rel main), got {:.4}",
            mean_side_rel
        );

        // 2. 2-tap multipath (lag 0 and lag +2 = 5.0 ms, equal power) at +10 dB: both active taps kept.
        let inv_s2 = std::f64::consts::FRAC_1_SQRT_2;
        let rx_mp = synth_narrow_stream(
            n_blocks,
            &[
                (0, Complex64::new(inv_s2, 0.0)),
                (2, Complex64::new(0.0, inv_s2)),
            ],
            10.0,
            42,
        );
        let cir_mp = estimate_uw_cirs(&rx_mp, n_blocks, n_data, n_uw, l_pre, l_post);
        let mut avg_tap_p = vec![0.0f64; n_taps];
        for k in 0..=n_blocks {
            for (t, slot) in avg_tap_p.iter_mut().enumerate().take(n_taps) {
                *slot += cir_mp.h_uws[k * n_taps + t].norm_sqr() / ((n_blocks + 1) as f64);
            }
        }
        // lag 0 -> index 2 (l_pre), lag +2 -> index 4 (l_pre + 2)
        assert!(avg_tap_p[2] > 0.35, "lag-0 tap must be preserved: {:?}", avg_tap_p);
        assert!(avg_tap_p[4] > 0.35, "lag-+2 multipath tap must be preserved: {:?}", avg_tap_p);
        for &inactive in &[0usize, 1, 3, 5] {
            assert!(
                avg_tap_p[inactive] < 0.02,
                "inactive tap {inactive} should stay shrunk: {:?}",
                avg_tap_p
            );
        }
    }

    #[test]
    fn preamble_wide_cir_guards_degenerate_single_block_and_lag16_isi() {
        let (n_data, n_uw, l_pre, l_post) = (96usize, 32usize, 3usize, 11usize);
        let n_block = n_data + n_uw;
        let pre = crate::tables::lfsr_preamble_symbols(false);
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);

        // 1. All-zero preamble/payload must return None even for n_blocks == 1.
        let z_pre = vec![Complex64::new(0.0, 0.0); pre.len()];
        let z_pay = vec![Complex64::new(0.0, 0.0); n_uw + n_block];
        assert!(estimate_preamble_wide_cir(&z_pre, &z_pay, 1, n_data, n_uw, l_pre, l_post).is_none());

        // 2. n_blocks == 1 with 180-degree phase flip between UW0 and UW1 must fail g_coh < 0.95.
        let mut pay_flip = vec![Complex64::new(0.0, 0.0); n_uw + n_block];
        pay_flip[..n_uw].copy_from_slice(&uw);
        for i in 0..n_uw {
            pay_flip[n_block + i] = -uw[i];
        }
        assert!(
            estimate_preamble_wide_cir(&pre, &pay_flip, 1, n_data, n_uw, l_pre, l_post).is_none(),
            "n_blocks == 1 with opposing UW phases must be rejected by g_coh < 0.95"
        );

        // 3. Noiseless strong echo at lag +16 (amp 0.52) with random QPSK data must keep
        // strictly ISI-free uw_res2 -> est_snr_db > 30 dB (previously capped at 13.7 dB).
        let n_blocks = 8usize;
        let mut rng = Lcg(0x1140_5EED_0016);
        let mut tx_all = pre.clone();
        for _ in 0..n_blocks {
            tx_all.extend_from_slice(&uw);
            for _ in 0..n_data {
                let re = if (rng.next_u64() & 1) == 0 { 1.0 } else { -1.0 };
                let im = if (rng.next_u64() & 1) == 0 { 1.0 } else { -1.0 };
                tx_all.push(Complex64::new(re, im) * std::f64::consts::FRAC_1_SQRT_2);
            }
        }
        tx_all.extend_from_slice(&uw);

        let mut rx_all = vec![Complex64::new(0.0, 0.0); tx_all.len()];
        for n in 0..tx_all.len() {
            let mut v = tx_all[n];
            if n >= 16 {
                v += tx_all[n - 16] * Complex64::new(0.0, 0.52);
            }
            rx_all[n] = v;
        }
        let cir = estimate_preamble_wide_cir(
            &rx_all[..pre.len()],
            &rx_all[pre.len()..],
            n_blocks,
            n_data,
            n_uw,
            l_pre,
            l_post,
        )
        .expect("lag-+16 echo CIR should estimate cleanly");
        assert!(
            cir.est_snr_db > 25.0,
            "strictly ISI-free [16..24] residual slice must keep noiseless lag-+16 est_snr_db > 25 dB, got {:.2} dB",
            cir.est_snr_db
        );

        // 4. Post-preamble AGC drop (|g_k| = 0.15) at +16 dB SNR must preserve true SNR (~16 dB)
        // instead of flooring with unscaled nv_pre * 0.25.
        let mut rng2 = Lcg(0x1140_5EED_0A6C);
        let mut pre_noisy = pre.clone();
        let sd_pre = (10.0f64.powf(-16.0 / 10.0) / 2.0).sqrt();
        for s in &mut pre_noisy {
            *s += Complex64::new(rng2.gauss() * sd_pre, rng2.gauss() * sd_pre);
        }
        let agc = 0.15f64;
        let sd_pay = agc * sd_pre;
        let mut pay_agc = tx_all[pre.len()..].to_vec();
        for s in &mut pay_agc {
            *s = *s * agc + Complex64::new(rng2.gauss() * sd_pay, rng2.gauss() * sd_pay);
        }
        let cir_agc = estimate_preamble_wide_cir(
            &pre_noisy,
            &pay_agc,
            n_blocks,
            n_data,
            n_uw,
            l_pre,
            l_post,
        )
        .expect("AGC-drop CIR should estimate cleanly");
        assert!(
            cir_agc.est_snr_db > 12.5 && cir_agc.est_snr_db < 20.5,
            "AGC-drop est_snr_db at +16 dB must stay near +16 dB, got {:.2} dB",
            cir_agc.est_snr_db
        );
    }

    #[test]
    fn measure_uw_channel_metrics_drops_coherence_on_residual_phase_rotation() {
        let n_blocks = 12usize;
        let (n_data, n_uw, l_pre, l_post, baud) = (96usize, 32usize, 3usize, 11usize, 2400.0f64);
        let n_block = n_data + n_uw;
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let mut static_rx = vec![Complex64::new(0.0, 0.0); n_uw + n_blocks * n_block];
        for k in 0..=n_blocks {
            let off = k * n_block;
            static_rx[off..off + n_uw].copy_from_slice(&uw);
        }
        // Apply a constant +3.0 Hz residual phase rotation (~57.6 deg/block at 2400 Bd, 128 sym/blk).
        // Complex magnitude |sum| is blind (~1.0); Re(sum).max(0) drops to cos(57.6 deg) ~= 0.536,
        // well below ACM's 0.85 / 0.935 coherence ceilings.
        let mut rot_rx = static_rx.clone();
        for (i, s) in rot_rx.iter_mut().enumerate() {
            let ph = TAU * 3.0 * (i as f64) / baud;
            *s *= Complex64::new(ph.cos(), ph.sin());
        }
        let (_, coh_static) =
            measure_uw_channel_metrics(&static_rx, n_blocks, n_data, n_uw, l_pre, l_post, baud);
        let (_, coh_rot) =
            measure_uw_channel_metrics(&rot_rx, n_blocks, n_data, n_uw, l_pre, l_post, baud);
        assert!(
            coh_static > 0.99,
            "static channel coherence should stay > 0.99, got {coh_static:.4}"
        );
        assert!(
            coh_rot < 0.65,
            "residual +3 Hz rotation must drop reported ACM coherence well below 0.85, got {coh_rot:.4}"
        );
    }
}
