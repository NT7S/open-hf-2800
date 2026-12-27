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

use crate::constellations::{
    demap_hard, demap_llr_max_log, demap_llr_max_log_apriori, get_constellation, map_bits,
    soft_symbols_from_llrs,
};
use crate::filters::{fft_c64, ifft_c64};
use crate::ldpc::get_ldpc_code;
use crate::linalg::{
    invert_hpd, mat_conj_t, matmul, matvec, median_f64, solve_hpd_multi, uw_toeplitz_matrix,
};
use crate::tables::{
    closed_form_interleaver, lfsr_filler_bits, zadoff_chu_sequence, CodeRate, ConstellationId,
    ZC_ROOT,
};

/// Real symmetric positive-definite Cholesky solve for small (`<= 6x6`) Wiener temporal filters.
/// Returns `(weights, norm_pred_err_var)` for interpolating the CIR at block-time `t_query`
/// from UW pilots at integer block times `u_indices` under ITU-R F.1487 Gaussian Doppler
/// `R(dt) = coh^(dt^2)` and normalized per-UW CIR noise variance `noise_ratio`.
fn wiener_temporal_weights(
    u_indices: &[usize],
    t_query: f64,
    coh: f64,
    noise_ratio: f64,
) -> (Vec<f64>, f64) {
    let m = u_indices.len();
    if m == 0 {
        return (Vec::new(), 1.0);
    }
    if m == 1 {
        return (vec![1.0], 1.0);
    }
    let rho = coh.clamp(0.05, 0.9999);
    let nr = noise_ratio.clamp(1e-5, 2.0);

    let mut a = [[0.0f64; 6]; 6];
    let mut r = [0.0f64; 6];
    debug_assert!(m <= 6);
    for i in 0..m {
        let dt_q = t_query - (u_indices[i] as f64);
        r[i] = rho.powf(dt_q * dt_q);
        for j in 0..m {
            let dt = (u_indices[i] as f64) - (u_indices[j] as f64);
            let mut val = rho.powf(dt * dt);
            if i == j {
                val += nr;
            }
            a[i][j] = val;
        }
    }

    // Cholesky factorization A = L L^T with positive-definite fallback
    let mut l = [[0.0f64; 6]; 6];
    let mut pd_ok = true;
    for i in 0..m {
        for j in 0..=i {
            let mut s = a[i][j];
            for (k, l_ik) in l[i].iter().enumerate().take(j) {
                s -= l_ik * l[j][k];
            }
            if i == j {
                if !s.is_finite() || s <= 1e-12 {
                    pd_ok = false;
                    break;
                }
                l[i][j] = s.sqrt();
            } else {
                l[i][j] = s / l[j][j];
            }
        }
        if !pd_ok {
            break;
        }
    }
    if !pd_ok {
        return (vec![1.0 / (m as f64); m], 1.0);
    }
    // Forward solve L z = r
    let mut z = [0.0f64; 6];
    for i in 0..m {
        let mut s = r[i];
        for k in 0..i {
            s -= l[i][k] * z[k];
        }
        z[i] = s / l[i][i];
    }
    // Back solve L^T w = z
    let mut w = vec![0.0f64; m];
    for i in (0..m).rev() {
        let mut s = z[i];
        for k in (i + 1)..m {
            s -= l[k][i] * w[k];
        }
        w[i] = s / l[i][i];
    }

    let mut r_dot_w = 0.0f64;
    let mut w_sum = 0.0f64;
    for i in 0..m {
        r_dot_w += r[i] * w[i];
        w_sum += w[i];
    }
    let pred_var = (1.0 - r_dot_w).clamp(1e-6, 1.0);

    // On quasi-static/slow channels (`coh >= 0.985`), enforce exact unity DC gain (`sum w == 1`)
    // so APSK constellation ring radii suffer zero amplitude shrinkage bias at low/moderate SNR.
    if coh >= 0.985 && w_sum.abs() > 0.25 {
        let inv = 1.0 / w_sum;
        for wi in &mut w {
            *wi *= inv;
        }
    }
    (w, pred_var)
}

/// Select `m` unique contiguous UW indices in `0..=n_blocks` centered on block `k` (`k..k+1`).
fn wiener_uw_window(k: usize, n_blocks: usize, max_taps: usize) -> Vec<usize> {
    let n_uws = n_blocks + 1;
    let m = max_taps.clamp(1, 6).min(n_uws);
    let half = m / 2;
    let lo = if k + 1 < half {
        0
    } else if k + 1 - half + m > n_uws {
        n_uws - m
    } else {
        k + 1 - half
    };
    (lo..lo + m).collect()
}

/// Build a sparse UW Toeplitz matrix for a selected subset of integer symbol lags `lags`
/// over the strictly ISI-free rows `[l_post .. n_uw - l_pre)`.
fn sparse_uw_toeplitz(
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    lags: &[isize],
    zc_root: usize,
) -> (Vec<Complex64>, usize, usize) {
    let uw = zadoff_chu_sequence(n_uw, zc_root);
    let n_start = l_post;
    let n_obs = n_uw.saturating_sub(l_pre + l_post);
    let n_cols = lags.len();
    let mut u = vec![Complex64::new(0.0, 0.0); n_obs * n_cols];
    for r in 0..n_obs {
        let row_sym = (n_start + r) as isize;
        for (c, &lag) in lags.iter().enumerate() {
            let src = row_sym - lag;
            if src >= 0 && (src as usize) < uw.len() {
                u[r * n_cols + c] = uw[src as usize];
            }
        }
    }
    (u, n_obs, n_start)
}

/// Detect unmodeled wide-mode causal long-path echoes (`+12..+16` symbols = `5.0..6.67 ms`)
/// from the 15-tap UW LS residual. Returns `Some((l_pre_ext, l_post_ext, sparse_lags))` only
/// when a strong late echo is present AND the sparse extended model reduces UW residual power
/// by at least 35% on the strictly ISI-free interior rows.
#[allow(clippy::too_many_arguments)]
fn detect_wide_extended_echo(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    h_ls_all: &[Complex64],
    pdp: &[f64],
) -> Option<(usize, usize, Vec<isize>)> {
    if n_data <= 48 || n_uw != 32 || l_post != 11 || n_blocks == 0 {
        return None;
    }
    let n_block = n_data + n_uw;
    let n_taps = l_pre + l_post + 1;
    let p_main = pdp.iter().copied().fold(0.0f64, f64::max);
    if p_main <= 1e-12 {
        return None;
    }
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let n_uws = n_blocks + 1;

    // Scan causal lags 12..=16 against the 15-tap UW residual on ISI-free rows `[lag..30)`.
    let mut best_lag = 0usize;
    let mut best_pwr = 0.0f64;
    for lag in 12usize..=16 {
        let row_hi = n_uw - 2; // l_pre_ext = 2
        if row_hi <= lag + 4 {
            continue;
        }
        let len = (row_hi - lag) as f64;
        let mut pwr_acc = 0.0f64;
        for k in 0..n_uws {
            let base = k * n_block;
            let hk = &h_ls_all[k * n_taps..(k + 1) * n_taps];
            let mut dot = Complex64::new(0.0, 0.0);
            for row in lag..row_hi {
                let mut pred = Complex64::new(0.0, 0.0);
                for (t, &ht) in hk.iter().enumerate() {
                    let t_lag = (t as isize) - (l_pre as isize);
                    let src = (row as isize) - t_lag;
                    if src >= 0 && (src as usize) < n_uw {
                        pred += ht * uw[src as usize];
                    }
                }
                let res = rx_syms[base + row] - pred;
                dot += uw[row - lag].conj() * res;
            }
            pwr_acc += (dot / len).norm_sqr();
        }
        let mean_p = pwr_acc / (n_uws as f64);
        if mean_p > best_pwr {
            best_pwr = mean_p;
            best_lag = lag;
        }
    }

    if best_lag == 0 || best_pwr < 0.08 * p_main {
        return None;
    }

    let l_pre_ext = 2usize;
    let l_post_ext = (best_lag + 1).min(16);
    let mut lags: Vec<isize> = (-2isize..=3).collect();
    let late_lo = (best_lag as isize - 2).max(4);
    let late_hi = (best_lag as isize + 1).min(l_post_ext as isize);
    for l in late_lo..=late_hi {
        lags.push(l);
    }

    let (u_sp, n_obs_ext, n_start_ext) =
        sparse_uw_toeplitz(n_uw, l_pre_ext, l_post_ext, &lags, ZC_ROOT);
    let n_cols = lags.len();
    if n_obs_ext <= n_cols + 1 {
        return None;
    }
    let uh_sp = mat_conj_t(&u_sp, n_obs_ext, n_cols);
    let mut g_sp = matmul(&uh_sp, &u_sp, n_cols, n_obs_ext, n_cols);
    for i in 0..n_cols {
        g_sp[i * n_cols + i].re += 1e-4;
    }
    let pinv_sp = solve_hpd_multi(&g_sp, n_cols, &uh_sp, n_obs_ext);

    // Compare total UW residual energy on the exact same rows `[n_start_ext..n_start_ext+n_obs_ext)`.
    let mut res_old = 0.0f64;
    let mut res_new = 0.0f64;
    for k in 0..n_uws {
        let base = k * n_block;
        let y_obs = &rx_syms[base + n_start_ext..base + n_start_ext + n_obs_ext];
        let hk_old = &h_ls_all[k * n_taps..(k + 1) * n_taps];
        for (r, &y_r) in y_obs.iter().enumerate().take(n_obs_ext) {
            let row = n_start_ext + r;
            let mut pred_old = Complex64::new(0.0, 0.0);
            for (t, &ht) in hk_old.iter().enumerate() {
                let t_lag = (t as isize) - (l_pre as isize);
                let src = (row as isize) - t_lag;
                if src >= 0 && (src as usize) < n_uw {
                    pred_old += ht * uw[src as usize];
                }
            }
            res_old += (y_r - pred_old).norm_sqr();
        }
        let hk_sp = matvec(&pinv_sp, y_obs, n_cols, n_obs_ext);
        let pred_sp = matvec(&u_sp, &hk_sp, n_obs_ext, n_cols);
        for r in 0..n_obs_ext {
            res_new += (y_obs[r] - pred_sp[r]).norm_sqr();
        }
    }

    if res_new < 0.65 * res_old {
        Some((l_pre_ext, l_post_ext, lags))
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct UwCirEstimate {
    /// Flat `(n_blocks + 1) x n_taps` CIR tap estimates at each UW.
    pub h_uws: Vec<Complex64>,
    pub n_taps: usize,
    pub l_pre: usize,
    pub l_post: usize,
    /// Per-tap debiased PDP (`len = n_taps`) for MAP DD-CIR prior variance.
    pub tap_pdp: Vec<f64>,
    /// Normalized per-UW CIR estimation noise variance (`noise_var * total_noise_gain / sig_pwr`).
    pub uw_noise_ratio: f64,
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
    let mut y_scratch = vec![Complex64::new(0.0, 0.0); n_obs];
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs: &[Complex64] = if off + n_obs <= rx_syms.len() {
            &rx_syms[off..off + n_obs]
        } else {
            y_scratch.fill(Complex64::new(0.0, 0.0));
            if off < rx_syms.len() {
                let avail = (rx_syms.len() - off).min(n_obs);
                y_scratch[..avail].copy_from_slice(&rx_syms[off..off + avail]);
            }
            &y_scratch
        };
        let hk = matvec(&pinv_ls, y_obs, n_taps, n_obs);
        let pred = matvec(&u, &hk, n_obs, n_taps);
        let mut res2 = 0.0f64;
        for i in 0..n_obs {
            res2 += (y_obs[i] - pred[i]).norm_sqr();
        }
        resid_pwrs.push(res2 / dof);
        h_arr[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
    }

    let mut est_noise_var = median_f64(&resid_pwrs).max(1e-8);

    let mut pdp = vec![0.0f64; n_taps];
    for k in 0..=n_blocks {
        for t in 0..n_taps {
            pdp[t] += h_arr[k * n_taps + t].norm_sqr();
        }
    }
    let inv_k = 1.0 / ((n_blocks + 1) as f64);
    for v in &mut pdp {
        *v *= inv_k;
    }

    // If a wide-mode long-path echo (`+12..+16` sym = `5.0..6.67 ms`) is present beyond `l_post=11`,
    // measure RMS delay spread and Doppler coherence on the sparse extended CIR so telemetry and
    // ACM see the true echo delay instead of clipping at 4.58 ms.
    let (eff_l_pre, eff_n_taps, eff_n_obs, eff_h_arr, eff_pdp, eff_tr_gains) =
        if let Some((lp_e, lpo_e, sp_lags)) =
            detect_wide_extended_echo(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, &h_arr, &pdp)
        {
            let (u_sp, n_obs_e, n_start_e) =
                sparse_uw_toeplitz(n_uw, lp_e, lpo_e, &sp_lags, ZC_ROOT);
            let n_cols = sp_lags.len();
            let uh_sp = mat_conj_t(&u_sp, n_obs_e, n_cols);
            let mut g_sp = matmul(&uh_sp, &u_sp, n_cols, n_obs_e, n_cols);
            for i in 0..n_cols {
                g_sp[i * n_cols + i].re += 1e-4;
            }
            let pinv_sp = solve_hpd_multi(&g_sp, n_cols, &uh_sp, n_obs_e);
            let nt_e = lp_e + lpo_e + 1;
            let mut h_e = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * nt_e];
            let mut res_e = Vec::with_capacity(n_blocks + 1);
            let dof_e = n_obs_e.saturating_sub(n_cols).max(1) as f64;
            let mut pdp_e = vec![0.0f64; nt_e];
            for k in 0..=n_blocks {
                let off = k * n_block + n_start_e;
                let y_obs = &rx_syms[off..off + n_obs_e];
                let hk = matvec(&pinv_sp, y_obs, n_cols, n_obs_e);
                let pred = matvec(&u_sp, &hk, n_obs_e, n_cols);
                let mut r2 = 0.0f64;
                for i in 0..n_obs_e {
                    r2 += (y_obs[i] - pred[i]).norm_sqr();
                }
                res_e.push(r2 / dof_e);
                for (c, &lag) in sp_lags.iter().enumerate() {
                    let t = (lag + (lp_e as isize)) as usize;
                    h_e[k * nt_e + t] = hk[c];
                    pdp_e[t] += hk[c].norm_sqr() * inv_k;
                }
            }
            est_noise_var = median_f64(&res_e).max(1e-8);
            let mut tg_e = vec![0.0f64; nt_e];
            for (c, &lag) in sp_lags.iter().enumerate() {
                let t = (lag + (lp_e as isize)) as usize;
                tg_e[t] = pinv_sp[c * n_obs_e..(c + 1) * n_obs_e]
                    .iter()
                    .map(|v| v.norm_sqr())
                    .sum();
            }
            (lp_e, nt_e, n_obs_e, h_e, pdp_e, tg_e)
        } else {
            let mut tg = vec![0.0f64; n_taps];
            for t in 0..n_taps {
                tg[t] = pinv_ls[t * n_obs..(t + 1) * n_obs]
                    .iter()
                    .map(|v| v.norm_sqr())
                    .sum();
            }
            (l_pre, n_taps, n_obs, h_arr, pdp, tg)
        };

    let mut p_max = 0.0f64;
    let mut argmax_t = 0usize;
    for (t, &v) in eff_pdp.iter().enumerate() {
        if v > p_max {
            p_max = v;
            argmax_t = t;
        }
    }
    let thresh = (0.05 * p_max).max(3.0 * est_noise_var / (eff_n_obs.max(1) as f64));
    let mut active = vec![false; eff_n_taps];
    let mut any_active = false;
    for t in 0..eff_n_taps {
        if eff_pdp[t] >= thresh {
            active[t] = true;
            any_active = true;
        }
    }
    if !any_active && eff_n_taps > 0 {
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
            for t in 0..eff_n_taps {
                if !active[t] {
                    continue;
                }
                let a = eff_h_arr[k * eff_n_taps + t];
                let b = eff_h_arr[(k + 1) * eff_n_taps + t];
                num_c += a.conj() * b;
                p_tot_sum += 0.5 * (a.norm_sqr() + b.norm_sqr());
            }
        }
        let inv_nb = 1.0 / (n_blocks as f64);
        let num_mean = num_c.re.max(0.0) * inv_nb;
        let p_tot = p_tot_sum * inv_nb;
        let mut tr_active = 0.0f64;
        for (t, &is_act) in active.iter().enumerate() {
            if is_act {
                tr_active += eff_tr_gains[t];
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
    for (t, &p_val) in eff_pdp.iter().enumerate().take(eff_n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (eff_l_pre as isize)) as f64 / baud) * 1000.0;
            p_sum += p_val;
            tau_mean_num += p_val * lag_ms;
        }
    }
    if p_sum <= 1e-12 {
        return (0.0, coh);
    }
    let tau_mean = tau_mean_num / p_sum;
    let mut tau_var_num = 0.0f64;
    for (t, &p_val) in eff_pdp.iter().enumerate().take(eff_n_taps) {
        if p_val >= thresh {
            let lag_ms = (((t as isize) - (eff_l_pre as isize)) as f64 / baud) * 1000.0;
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
    let mut y_scratch = vec![Complex64::new(0.0, 0.0); n_obs];
    for k in 0..=n_blocks {
        let off = k * n_block + n_start;
        let y_obs: &[Complex64] = if off + n_obs <= rx_syms.len() {
            &rx_syms[off..off + n_obs]
        } else {
            y_scratch.fill(Complex64::new(0.0, 0.0));
            if off < rx_syms.len() {
                let avail = (rx_syms.len() - off).min(n_obs);
                y_scratch[..avail].copy_from_slice(&rx_syms[off..off + avail]);
            }
            &y_scratch
        };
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

    // Residual-detected sparse extended-lag CIR for wide-mode long-path echoes (`+12..+16` sym =
    // `5.0..6.67 ms`): solves the sparse active cluster `{-2..3} U {L_pk-2..L_pk+1}` per UW so
    // independently fading long-path echoes are tracked and equalized with full TV-MMSE.
    let (
        eff_l_pre,
        eff_l_post,
        eff_n_taps,
        eff_n_start,
        eff_n_obs,
        h_ls_all,
        h_ls_mean,
        pdp,
        h_uws,
        tap_noise_gain,
        total_noise_gain,
        est_sig_raw,
        est_noise_var,
        est_sig_pwr,
        est_snr_db,
        tap_pdp,
    ) = if let Some((lp_e, lpo_e, sp_lags)) =
        detect_wide_extended_echo(rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, &h_ls_all, &pdp)
    {
        let (u_sp, n_obs_e, n_start_e) =
            sparse_uw_toeplitz(n_uw, lp_e, lpo_e, &sp_lags, ZC_ROOT);
        let n_cols = sp_lags.len();
        let uh_sp = mat_conj_t(&u_sp, n_obs_e, n_cols);
        let gram0_sp = matmul(&uh_sp, &u_sp, n_cols, n_obs_e, n_cols);
        let mut gram_ls_sp = gram0_sp.clone();
        for i in 0..n_cols {
            gram_ls_sp[i * n_cols + i].re += 1e-4;
        }
        let pinv_ls_sp = solve_hpd_multi(&gram_ls_sp, n_cols, &uh_sp, n_obs_e);

        let nt_e = lp_e + lpo_e + 1;
        let mut h_ls_e = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * nt_e];
        let mut h_ls_mean_e = vec![Complex64::new(0.0, 0.0); nt_e];
        let mut pdp_sp = vec![0.0f64; n_cols];
        let mut pdp_e = vec![0.0f64; nt_e];
        let mut res_e = Vec::with_capacity(n_blocks + 1);
        let mut sig_e = Vec::with_capacity(n_blocks + 1);
        let dof_e = n_obs_e.saturating_sub(n_cols).max(1) as f64;

        for k in 0..=n_blocks {
            let off = k * n_block + n_start_e;
            let y_obs = &rx_syms[off..off + n_obs_e];
            let hk = matvec(&pinv_ls_sp, y_obs, n_cols, n_obs_e);
            let pred = matvec(&u_sp, &hk, n_obs_e, n_cols);
            let mut r2 = 0.0f64;
            for i in 0..n_obs_e {
                r2 += (y_obs[i] - pred[i]).norm_sqr();
            }
            let mut sp_p = 0.0f64;
            for (c, &lag) in sp_lags.iter().enumerate() {
                let p = hk[c].norm_sqr();
                sp_p += p;
                pdp_sp[c] += p * inv_k;
                let t = (lag + (lp_e as isize)) as usize;
                h_ls_e[k * nt_e + t] = hk[c];
                h_ls_mean_e[t] += hk[c] * inv_k;
                pdp_e[t] += p * inv_k;
            }
            res_e.push(r2 / dof_e);
            sig_e.push(sp_p);
        }
        let sig_raw_e = median_f64(&sig_e).max(1e-18);
        let nv_e = median_f64(&res_e).max(sig_raw_e * 1e-6).max(1e-18);

        let mut tg_sp = vec![0.0f64; n_cols];
        let mut tg_e = vec![0.0f64; nt_e];
        let mut tot_ng_e = 0.0f64;
        for (c, &lag) in sp_lags.iter().enumerate() {
            let g: f64 = pinv_ls_sp[c * n_obs_e..(c + 1) * n_obs_e]
                .iter()
                .map(|v| v.norm_sqr())
                .sum();
            tg_sp[c] = g;
            tot_ng_e += g;
            let t = (lag + (lp_e as isize)) as usize;
            tg_e[t] = g;
        }
        let sig_pwr_e = (sig_raw_e - nv_e * tot_ng_e)
            .max(0.05 * sig_raw_e)
            .max(1e-18);
        let snr_db_e = 10.0 * (sig_raw_e / nv_e).log10();

        let mut gram_eb_sp = gram0_sp;
        let tap_fl_e = (sig_pwr_e * 1e-4).max(1e-18);
        let main_fl_e = (sig_pwr_e / (n_cols as f64)).max(1e-18);
        let mut tap_pdp_e = vec![0.0f64; nt_e];
        for (c, &lag) in sp_lags.iter().enumerate() {
            let mut prior = (pdp_sp[c] - nv_e * tg_sp[c]).max(tap_fl_e);
            if lag == 0 {
                prior = prior.max(main_fl_e);
            }
            let reg = (nv_e / prior).clamp(1e-6, 1e4);
            gram_eb_sp[c * n_cols + c].re += reg;
            let t = (lag + (lp_e as isize)) as usize;
            tap_pdp_e[t] = prior;
        }
        let pinv_eb_sp = solve_hpd_multi(&gram_eb_sp, n_cols, &uh_sp, n_obs_e);
        let mut h_uws_e = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * nt_e];
        for k in 0..=n_blocks {
            let off = k * n_block + n_start_e;
            let y_obs = &rx_syms[off..off + n_obs_e];
            let hk = matvec(&pinv_eb_sp, y_obs, n_cols, n_obs_e);
            for (c, &lag) in sp_lags.iter().enumerate() {
                let t = (lag + (lp_e as isize)) as usize;
                h_uws_e[k * nt_e + t] = hk[c];
            }
        }
        (
            lp_e,
            lpo_e,
            nt_e,
            n_start_e,
            n_obs_e,
            h_ls_e,
            h_ls_mean_e,
            pdp_e,
            h_uws_e,
            tg_e,
            tot_ng_e,
            sig_raw_e,
            nv_e,
            sig_pwr_e,
            snr_db_e,
            tap_pdp_e,
        )
    } else {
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
        let mut tap_pdp = vec![0.0f64; n_taps];
        for t in 0..n_taps {
            let mut prior = (pdp[t] - est_noise_var * tap_noise_gain[t]).max(tap_floor);
            if t == l_pre {
                prior = prior.max(main_floor);
            }
            let reg = (est_noise_var / prior).clamp(1e-6, reg_max);
            gram_lmmse[t * n_taps + t].re += reg;
            tap_pdp[t] = prior;
        }
        let pinv_lmmse = solve_hpd_multi(&gram_lmmse, n_taps, &uh, n_obs);

        let mut h_uws = vec![Complex64::new(0.0, 0.0); (n_blocks + 1) * n_taps];
        for k in 0..=n_blocks {
            let off = k * n_block + n_start;
            let y_obs = &rx_syms[off..off + n_obs];
            let hk = matvec(&pinv_lmmse, y_obs, n_taps, n_obs);
            h_uws[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
        }
        (
            l_pre,
            l_post,
            n_taps,
            n_start,
            n_obs,
            h_ls_all,
            h_ls_mean,
            pdp,
            h_uws,
            tap_noise_gain,
            total_noise_gain,
            est_sig_raw,
            est_noise_var,
            est_sig_pwr,
            est_snr_db,
            tap_pdp,
        )
    };
    let _ = est_sig_raw;

    // Active-tap LS-noise-debiased adjacent-UW coherence (matches `measure_uw_channel_metrics`).
    let mut p_max = 0.0f64;
    let mut argmax_t = 0usize;
    for (t, &v) in pdp.iter().enumerate() {
        if v > p_max {
            p_max = v;
            argmax_t = t;
        }
    }
    let act_thresh = (0.05 * p_max).max(3.0 * est_noise_var / (eff_n_obs.max(1) as f64));
    let mut active = vec![false; eff_n_taps];
    let mut any_active = false;
    for t in 0..eff_n_taps {
        if pdp[t] >= act_thresh {
            active[t] = true;
            any_active = true;
        }
    }
    if !any_active && eff_n_taps > 0 {
        active[argmax_t] = true;
    }
    let coh = if n_blocks >= 2 {
        let mut num_c = Complex64::new(0.0, 0.0);
        let mut p_tot_sum = 0.0f64;
        for k in 0..n_blocks {
            for t in 0..eff_n_taps {
                if !active[t] {
                    continue;
                }
                let a = h_ls_all[k * eff_n_taps + t];
                let b = h_ls_all[(k + 1) * eff_n_taps + t];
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
        for (t, &hm) in h_ls_mean.iter().enumerate().take(eff_n_taps) {
            let lag = (t as isize) - (eff_l_pre as isize);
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
            for t in 0..eff_n_taps {
                let lag = (t as isize) - (eff_l_pre as isize);
                let idx = lag.rem_euclid(n_block as isize) as usize;
                h_circ_ls[idx] = h_ls_all[k * eff_n_taps + t];
            }
            let hf_k = fft_c64(&h_circ_ls, n_block);
            hf_all[k * n_block..(k + 1) * n_block].copy_from_slice(&hf_k);
        }
        summarize_h_profile_db(&hf_all, n_uw_cnt, n_block, H_PROFILE_BINS)
    };

    // Normalized per-UW CIR noise variance (using active-tap noise gain so sparse EB shrinkage
    // matches the true residual CIR variance on both AWGN and fading bursts).
    let active_ng: f64 = active
        .iter()
        .enumerate()
        .filter(|(_, &is_act)| is_act)
        .map(|(t, _)| tap_noise_gain[t])
        .sum::<f64>()
        .max(total_noise_gain / (eff_n_taps.max(1) as f64));
    let uw_noise_ratio = (est_noise_var * active_ng / est_sig_pwr.max(1e-18)).clamp(1e-5, 2.0);

    // ITU-R F.1487 Gaussian-Doppler Wiener temporal FIR smoother for per-block FFT-FDE `h_blocks`:
    // seamlessly spans 6-UW averaging on static AWGN (`coh >= 0.998`) to sharp 4-tap Doppler
    // interpolation on fading channels with zero binary boxcar lag cliff.
    let mut h_blocks = vec![Complex64::new(0.0, 0.0); n_blocks * n_block];
    let wiener_taps = if coh >= 0.998 { 6usize } else { 4usize };
    for k in 0..n_blocks {
        let u_win = wiener_uw_window(k, n_blocks, wiener_taps);
        let (w_mid, _) = wiener_temporal_weights(&u_win, (k as f64) + 0.5, coh, uw_noise_ratio);
        let mut h_mid = vec![Complex64::new(0.0, 0.0); eff_n_taps];
        for (idx_u, &u_k) in u_win.iter().enumerate() {
            let wk = w_mid[idx_u];
            for t in 0..eff_n_taps {
                h_mid[t] += h_uws[u_k * eff_n_taps + t] * wk;
            }
        }
        let mut h_circ = vec![Complex64::new(0.0, 0.0); n_block];
        for (t, &hm) in h_mid.iter().enumerate().take(eff_n_taps) {
            let lag = (t as isize) - (eff_l_pre as isize);
            let idx = lag.rem_euclid(n_block as isize) as usize;
            h_circ[idx] = hm;
        }
        let hf = fft_c64(&h_circ, n_block);
        h_blocks[k * n_block..(k + 1) * n_block].copy_from_slice(&hf);
    }

    UwCirEstimate {
        h_uws,
        n_taps: eff_n_taps,
        l_pre: eff_l_pre,
        l_post: eff_l_post,
        tap_pdp,
        uw_noise_ratio,
        h_blocks,
        ch_h_profile_db,
        est_noise_var,
        est_snr_db,
        coh,
        n_start: eff_n_start,
        n_obs: eff_n_obs,
    }
}

/// Assemble banded `H_tv` (`n_y x n_data`) and UW-subtracted `y_clean` for a single block `k`
/// from a per-row CIR table `h_row` (`n_y x n_taps`).
#[allow(clippy::too_many_arguments)]
fn assemble_tv_block_from_h_row(
    rx_syms: &[Complex64],
    uw: &[Complex64],
    h_row: &[Complex64],
    k: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    n_taps: usize,
    y_rel_lo: usize,
    n_y: usize,
) -> (Vec<Complex64>, Vec<Complex64>) {
    let n_block = n_data + n_uw;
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
    (h_mat, y_clean)
}

/// Build per-block time-varying banded channel matrices `H_tv` (`n_y x n_data`) and UW-subtracted
/// `y_clean` using exact ITU-R F.1487 Gaussian-Doppler Wiener CIR interpolation across UW pilots.
#[allow(clippy::too_many_arguments)]
fn build_tv_mmse_blocks(
    rx_syms: &[Complex64],
    cir: &UwCirEstimate,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    _l_pre: usize,
    _l_post: usize,
) -> (Vec<Vec<Complex64>>, Vec<Vec<Complex64>>, usize) {
    let n_block = n_data + n_uw;
    let l_pre = cir.l_pre;
    let l_post = cir.l_post;
    let n_taps = cir.n_taps;
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let uw_center = (cir.n_start as f64) + 0.5 * ((cir.n_obs - 1) as f64);
    let y_rel_lo = n_uw - l_pre;
    let y_rel_hi = n_uw + n_data + l_post;
    let n_y = y_rel_hi - y_rel_lo;

    let t_pos: Vec<f64> = (0..n_y)
        .map(|row_i| (((y_rel_lo + row_i) as f64) - uw_center) / (n_block as f64))
        .collect();

    let wiener_taps = if cir.coh >= 0.9985 { 6usize } else { 4usize };
    let mut h_list = Vec::with_capacity(n_blocks);
    let mut y_clean_list = Vec::with_capacity(n_blocks);

    for k in 0..n_blocks {
        let u_win = wiener_uw_window(k, n_blocks, wiener_taps);
        let mut h_row = vec![Complex64::new(0.0, 0.0); n_y * n_taps];
        for row_i in 0..n_y {
            let t_q = (k as f64) + t_pos[row_i];
            let (w, _) = wiener_temporal_weights(&u_win, t_q, cir.coh, cir.uw_noise_ratio);
            for (idx_u, &u_k) in u_win.iter().enumerate() {
                let wk = w[idx_u];
                for tap in 0..n_taps {
                    h_row[row_i * n_taps + tap] += cir.h_uws[u_k * n_taps + tap] * wk;
                }
            }
        }
        let (h_mat, y_clean) = assemble_tv_block_from_h_row(
            rx_syms, &uw, &h_row, k, n_data, n_uw, l_pre, n_taps, y_rel_lo, n_y,
        );
        h_list.push(h_mat);
        y_clean_list.push(y_clean);
    }

    (h_list, y_clean_list, n_y)
}

/// MAP-anchored mid-block Decision-Directed CIR refinement for fast-Doppler turbo passes
/// (`coh < 0.93`, e.g. 3-6 Hz NVIS/Auroral): estimates the CIR at the center of block `k` from
/// soft LDPC symbols `sbar` (weighted by `1 / (noise + |h|^2 * v)`), anchored to the Wiener prior
/// with its exact MMSE interpolation variance, then re-interpolates `H_tv[k]` quadratically
/// through `{UW[k], MID_DD[k], UW[k+1]}` (halving pilot spacing `53.3 ms -> 26.7 ms`).
#[allow(clippy::too_many_arguments)]
fn refine_tv_block_dd_cir(
    rx_syms: &[Complex64],
    uw: &[Complex64],
    cir: &UwCirEstimate,
    k: usize,
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    sbar: &[Complex64],
    v_slice: &[f64],
    snr_lin: f64,
    excess_isr: Option<&[f64]>,
) -> Option<(Vec<Complex64>, Vec<Complex64>)> {
    let v_mean = v_slice.iter().sum::<f64>() / (n_data.max(1) as f64);
    if v_mean > 0.65 || cir.tap_pdp.len() != cir.n_taps {
        return None;
    }
    let n_taps = cir.n_taps;
    let l_pre = cir.l_pre;
    let l_post = cir.l_post;
    let n_block = n_data + n_uw;

    let max_p = cir.tap_pdp.iter().copied().fold(0.0f64, f64::max);
    if max_p <= 1e-12 {
        return None;
    }
    let active_taps: Vec<usize> = (0..n_taps)
        .filter(|&t| cir.tap_pdp[t] >= 0.03 * max_p)
        .collect();
    let n_act = active_taps.len();
    if n_act == 0 || n_act > 12 {
        return None;
    }

    let u_win = wiener_uw_window(k, n_blocks, 4);
    let (w_mid, pred_var_norm) =
        wiener_temporal_weights(&u_win, (k as f64) + 0.5, cir.coh, cir.uw_noise_ratio);
    let mut h_prior = vec![Complex64::new(0.0, 0.0); n_taps];
    for (idx_u, &u_k) in u_win.iter().enumerate() {
        let wk = w_mid[idx_u];
        for (t, slot) in h_prior.iter_mut().enumerate().take(n_taps) {
            *slot += cir.h_uws[u_k * n_taps + t] * wk;
        }
    }

    // Mid-block data window (`n_data/4 .. 3*n_data/4`, e.g. 48 symbols centered on block k).
    let d_lo = n_data / 4;
    let d_hi = (3 * n_data) / 4;
    if d_hi <= d_lo + n_act + 2 {
        return None;
    }

    let base_off = k * n_block;
    if let Some(isr_buf) = excess_isr {
        let bad_mid = (d_lo..d_hi)
            .filter(|&d| {
                excess_isr_to_obs_weight(
                    isr_buf.get(base_off + n_uw + d).copied().unwrap_or(0.0),
                    snr_lin,
                ) < 0.5
            })
            .count();
        if bad_mid * 6 > (d_hi - d_lo) {
            return None;
        }
    }
    let mut g_mat = vec![Complex64::new(0.0, 0.0); n_act * n_act];
    let mut rhs = vec![Complex64::new(0.0, 0.0); n_act];
    let mut a_row = vec![Complex64::new(0.0, 0.0); n_act];

    for d in d_lo..d_hi {
        let r_sym = (n_uw + d) as isize;
        let obs_idx = base_off + n_uw + d;
        let y_obs = rx_syms[obs_idx];
        let w_d = excess_isr
            .and_then(|b| b.get(obs_idx).copied())
            .map(|isr| excess_isr_to_obs_weight(isr, snr_lin))
            .unwrap_or(1.0);
        let mut pred_all = Complex64::new(0.0, 0.0);
        let mut var_sym_noise = cir.est_noise_var / w_d;
        for (t, &hp_t) in h_prior.iter().enumerate().take(n_taps) {
            let lag = (t as isize) - (l_pre as isize);
            let src = r_sym - lag;
            let (xs, xv) = if src >= 0 && (src as usize) < n_uw {
                (uw[src as usize], 0.0)
            } else if src >= (n_uw as isize) && (src as usize) < n_uw + n_data {
                let di = (src as usize) - n_uw;
                (sbar[di], v_slice[di])
            } else if src >= ((n_uw + n_data) as isize) && (src as usize) < n_uw + n_data + n_uw {
                (uw[(src as usize) - (n_uw + n_data)], 0.0)
            } else {
                (Complex64::new(0.0, 0.0), 1.0)
            };
            pred_all += hp_t * xs;
            var_sym_noise += cir.tap_pdp[t] * xv;
        }
        for (a_i, &t) in active_taps.iter().enumerate() {
            let lag = (t as isize) - (l_pre as isize);
            let src = r_sym - lag;
            a_row[a_i] = if src >= 0 && (src as usize) < n_uw {
                uw[src as usize]
            } else if src >= (n_uw as isize) && (src as usize) < n_uw + n_data {
                sbar[(src as usize) - n_uw]
            } else if src >= ((n_uw + n_data) as isize) && (src as usize) < n_uw + n_data + n_uw {
                uw[(src as usize) - (n_uw + n_data)]
            } else {
                Complex64::new(0.0, 0.0)
            };
        }
        let resid = y_obs - pred_all;
        let inv_v = 1.0 / var_sym_noise.max(1e-9);
        for i in 0..n_act {
            let ai_c = a_row[i].conj() * inv_v;
            rhs[i] += ai_c * resid;
            for j in 0..n_act {
                g_mat[i * n_act + j] += ai_c * a_row[j];
            }
        }
    }

    // Anchor to Wiener midpoint prior with its exact MMSE interpolation variance
    for (i, &t) in active_taps.iter().enumerate() {
        let p_var = (pred_var_norm * cir.tap_pdp[t]).max(1e-9);
        g_mat[i * n_act + i].re += 1.0 / p_var;
    }
    let delta_h = solve_hpd_multi(&g_mat, n_act, &rhs, 1);
    let mut h_mid_dd = h_prior;
    for (i, &t) in active_taps.iter().enumerate() {
        if delta_h[i].re.is_finite() && delta_h[i].im.is_finite() {
            h_mid_dd[t] += delta_h[i];
        }
    }

    // Re-interpolate across block `k` via 3-point Lagrange quadratic through (0, h_uw[k]),
    // (0.5, h_mid_dd), (1.0, h_uw[k+1]).
    let uw_center = (cir.n_start as f64) + 0.5 * ((cir.n_obs - 1) as f64);
    let y_rel_lo = n_uw - l_pre;
    let y_rel_hi = n_uw + n_data + l_post;
    let n_y = y_rel_hi - y_rel_lo;
    let h0 = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
    let h1 = &cir.h_uws[(k + 1) * n_taps..(k + 2) * n_taps];
    let mut h_row = vec![Complex64::new(0.0, 0.0); n_y * n_taps];
    for row_i in 0..n_y {
        let t = ((((y_rel_lo + row_i) as f64) - uw_center) / (n_block as f64)).clamp(0.0, 1.0);
        let l0 = (1.0 - t) * (1.0 - 2.0 * t);
        let lm = 4.0 * t * (1.0 - t);
        let l1 = t * (2.0 * t - 1.0);
        for tap in 0..n_taps {
            h_row[row_i * n_taps + tap] = h0[tap] * l0 + h_mid_dd[tap] * lm + h1[tap] * l1;
        }
    }
    Some(assemble_tv_block_from_h_row(
        rx_syms, uw, &h_row, k, n_data, n_uw, l_pre, n_taps, y_rel_lo, n_y,
    ))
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

/// Convert a per-symbol normalized excess interference-to-signal ratio (`excess_isr >= 0.0`)
/// into the exact Bayes/MMSE heteroscedastic observation weight
/// `w = sigma_n^2 / (sigma_n^2 + excess_isr * P_sig) = 1 / (1 + excess_isr * snr_lin)`.
#[inline]
pub(crate) fn excess_isr_to_obs_weight(isr: f64, snr_lin: f64) -> f64 {
    if !isr.is_finite() || isr <= 1e-6 || !snr_lin.is_finite() || snr_lin <= 0.0 {
        1.0
    } else {
        (1.0 / (1.0 + isr * snr_lin)).clamp(1e-4, 1.0)
    }
}

#[inline]
fn cir_snr_lin(cir: &UwCirEstimate) -> f64 {
    if cir.est_snr_db.is_finite() {
        10.0_f64.powf(cir.est_snr_db.clamp(-10.0, 30.0) / 10.0)
    } else {
        1.0
    }
}

/// Decide whether to run exact heteroscedastic TV-MMSE instead of block FFT-FDE.
///
/// Switches to TV-MMSE on narrow/fading channels as before, and also whenever a UW-CIR burst
/// (`!cir.tap_pdp.is_empty()`) has any significantly erased observation (data or UW, `w < 0.85`)
/// so blanked/CW-corrupted samples are down-weighted directly in `(H, y_c)` without circular FFT
/// leakage into adjacent data symbols. Clean bursts (`excess_isr == None`) stay on fast FFT-FDE.
fn should_use_tv_mmse(
    n_data: usize,
    cir: &UwCirEstimate,
    snr_lin: f64,
    excess_isr: Option<&[f64]>,
) -> bool {
    if (n_data <= 48) || (cir.coh <= 0.992 && cir.est_snr_db >= 4.0) {
        return true;
    }
    if !cir.tap_pdp.is_empty() {
        if let Some(isr_buf) = excess_isr {
            return isr_buf
                .iter()
                .any(|&isr| excess_isr_to_obs_weight(isr, snr_lin) < 0.85);
        }
    }
    false
}

/// Effective per-data-symbol observation weight for the static `PRE25` FFT-FDE fallback
/// (`cir.tap_pdp.is_empty()`), combining data symbol `i`'s own `excess_isr` with any erased
/// adjacent UW symbols within the channel's pre/post-cursor span (`l_pre`/`l_post`).
#[allow(clippy::too_many_arguments)]
fn fft_data_sym_obs_weight(
    excess_isr: Option<&[f64]>,
    k: usize,
    n_block: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    i: usize,
    snr_lin: f64,
) -> f64 {
    let Some(isr_buf) = excess_isr else {
        return 1.0;
    };
    let mut eff_isr = isr_buf.get(n_uw + k * n_block + i).copied().unwrap_or(0.0);
    if !eff_isr.is_finite() || eff_isr < 0.0 {
        eff_isr = 0.0;
    }
    // Propagate erased leading-UW symbols into the first `l_post` data symbols (causal ISI)
    if i < l_post {
        let uw_base = k * n_block;
        let max_lag = l_post - i;
        for lag in 1..=max_lag {
            if let Some(u_idx) = n_uw.checked_sub(lag) {
                let u_isr = isr_buf.get(uw_base + u_idx).copied().unwrap_or(0.0);
                if u_isr.is_finite() && u_isr > 0.0 {
                    eff_isr = eff_isr.max(u_isr);
                }
            }
        }
    }
    // Propagate erased trailing-UW symbols into the last `l_post` / `l_pre` boundary data symbols
    let dist_end = n_data.saturating_sub(i);
    let end_span = l_post.max(l_pre);
    if dist_end <= end_span {
        let trail_base = n_uw + k * n_block + n_data;
        let look = (end_span + 1).saturating_sub(dist_end).min(n_uw);
        for off in 0..look {
            let u_isr = isr_buf.get(trail_base + off).copied().unwrap_or(0.0);
            if u_isr.is_finite() && u_isr > 0.0 {
                eff_isr = eff_isr.max(u_isr);
            }
        }
    }
    excess_isr_to_obs_weight(eff_isr, snr_lin)
}

/// Apply optional per-observation heteroscedastic scaling (`sqrt(w_r)`) to a TV-MMSE block
/// `(H, y_c)` from normalized excess interference-to-signal ratio `excess_isr`, giving erased QRN
/// or keyed-CW observations `1 / w_r` higher effective noise variance in both linear MMSE and
/// Turbo Soft-IC (exact heteroscedastic MMSE without touching clean rows).
fn apply_tv_obs_weights(
    h: &mut [Complex64],
    yc: &mut [Complex64],
    n_y: usize,
    n_data: usize,
    obs_start: usize,
    snr_lin: f64,
    excess_isr: Option<&[f64]>,
) {
    let Some(isr_buf) = excess_isr else {
        return;
    };
    for r in 0..n_y {
        let idx = obs_start + r;
        let isr = isr_buf.get(idx).copied().unwrap_or(0.0);
        let w = excess_isr_to_obs_weight(isr, snr_lin);
        if w < 0.9999 {
            let sw = w.sqrt();
            yc[r] *= sw;
            let row = &mut h[r * n_data..(r + 1) * n_data];
            for v in row {
                *v *= sw;
            }
        }
    }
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
    equalize_blocks_to_llrs_with_cir_and_rel(
        rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, const_id, llr_clip, &cir, None,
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
    equalize_blocks_to_llrs_with_cir_and_rel(
        rx_syms, n_blocks, n_data, n_uw, l_pre, l_post, const_id, llr_clip, cir, None,
    )
}

/// Same as [`equalize_blocks_to_llrs_with_cir`], with optional per-symbol normalized excess
/// interference-to-signal ratio `excess_isr` (`>= 0.0`) aligned to `rx_syms`.
#[allow(clippy::too_many_arguments)]
pub fn equalize_blocks_to_llrs_with_cir_and_rel(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    llr_clip: f64,
    cir: &UwCirEstimate,
    excess_isr: Option<&[f64]>,
) -> EqualizeLlrsResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let snr_lin = cir_snr_lin(cir);
    let use_tv = should_use_tv_mmse(n_data, cir, snr_lin, excess_isr);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];

    if use_tv {
        let (mut h_list, mut y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, cir, n_blocks, n_data, n_uw, l_pre, l_post);
        let y_rel_lo = n_uw.saturating_sub(cir.l_pre);
        for k in 0..n_blocks {
            apply_tv_obs_weights(
                &mut h_list[k],
                &mut y_clean_list[k],
                n_y,
                n_data,
                k * n_block + y_rel_lo,
                snr_lin,
                excess_isr,
            );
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
                let w_i = fft_data_sym_obs_weight(
                    excess_isr, k, n_block, n_data, n_uw, l_pre, l_post, i, snr_lin,
                );
                eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                eq_var[k * n_data + i] = (post_var / w_i).max(1e-6);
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

/// Single Turbo Soft-IC + BICM-ID equalization pass given extrinsic soft bit LLRs (`ext_ic_full`)
/// and optional BICM-ID a-priori LLRs (`apriori_full`) in interleaved slot order.
///
/// Used by multi-RV IR-HARQ Turbo Soft-IC + BICM-ID so RV0 + RV1/RV2/RV3 observations all receive
/// joint Soft-IC ISI cancellation, DD-CIR refinement (on fast fading), erasure-aware observation
/// weighting, and 8-PSK/16-APSK/32-APSK BICM-ID demapping using the stronger extended LDPC code.
#[allow(clippy::too_many_arguments)]
pub fn equalize_blocks_soft_ic_llrs(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    const_id: ConstellationId,
    llr_clip: f64,
    cir: &UwCirEstimate,
    excess_isr: Option<&[f64]>,
    ext_ic_full: &[f64],
    apriori_full: &[f64],
) -> Vec<f64> {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
    let snr_lin = cir_snr_lin(cir);
    let use_tv = should_use_tv_mmse(n_data, cir, snr_lin, excess_isr);
    let slot_bits = n_blocks * n_data * c.bits_per_symbol;
    let (sm, sv) = soft_symbols_from_llrs(ext_ic_full, c, 0);

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];

    if use_tv {
        let (mut h_list, mut y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, cir, n_blocks, n_data, n_uw, l_pre, l_post);
        let allow_dd_cir = cir.coh < 0.93 && n_data >= 48 && cir.est_snr_db >= 8.0;
        let y_rel_lo = n_uw.saturating_sub(cir.l_pre);
        for k in 0..n_blocks {
            let sbar = &sm[k * n_data..(k + 1) * n_data];
            let v_slice = &sv[k * n_data..(k + 1) * n_data];
            if allow_dd_cir {
                if let Some((h_new, y_new)) = refine_tv_block_dd_cir(
                    rx_syms, &uw, cir, k, n_blocks, n_data, n_uw, sbar, v_slice, snr_lin,
                    excess_isr,
                ) {
                    h_list[k] = h_new;
                    y_clean_list[k] = y_new;
                }
            }
            apply_tv_obs_weights(
                &mut h_list[k],
                &mut y_clean_list[k],
                n_y,
                n_data,
                k * n_block + y_rel_lo,
                snr_lin,
                excess_isr,
            );
            let h = &h_list[k];
            let hh = mat_conj_t(h, n_y, n_data);
            let yc = &y_clean_list[k];
            let hs = matvec(h, sbar, n_y, n_data);
            let resid: Vec<Complex64> = yc.iter().zip(hs.iter()).map(|(&a, &b)| a - b).collect();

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
    } else {
        let mut soft_mean_blk = vec![Complex64::new(0.0, 0.0); n_block];
        let mut soft_var_blk = vec![0.0f64; n_block];
        soft_mean_blk[n_data..n_block].copy_from_slice(&uw);
        for k in 0..n_blocks {
            let blk = &rx_syms[n_uw + k * n_block..n_uw + (k + 1) * n_block];
            let yb = fft_c64(blk, n_block);
            let hb = &cir.h_blocks[k * n_block..(k + 1) * n_block];
            soft_mean_blk[..n_data].copy_from_slice(&sm[k * n_data..(k + 1) * n_data]);
            soft_var_blk[..n_data].copy_from_slice(&sv[k * n_data..(k + 1) * n_data]);
            let v_bar = (soft_var_blk.iter().sum::<f64>() / (n_block as f64)).max(1e-4);
            let s_bar_f = fft_c64(&soft_mean_blk, n_block);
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
                let w_i = fft_data_sym_obs_weight(
                    excess_isr, k, n_block, n_data, n_uw, l_pre, l_post, i, snr_lin,
                );
                eq_data[k * n_data + i] = ic_t[i] / beta + soft_mean_blk[i];
                eq_var[k * n_data + i] = (post_var / w_i).max(1e-5);
            }
        }
    }

    if c.bits_per_symbol >= 3 && apriori_full.len() == slot_bits {
        demap_llr_max_log_apriori(&eq_data, &eq_var, apriori_full, c, 0, llr_clip)
    } else {
        demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip)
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
    equalize_and_decode_blocks_with_cir_and_rel(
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
        cir,
        None,
    )
}

/// Same as [`equalize_and_decode_blocks_with_cir`], with optional per-symbol normalized excess
/// interference-to-signal ratio `excess_isr` (`>= 0.0`) aligned to `rx_syms`.
#[allow(clippy::too_many_arguments)]
pub fn equalize_and_decode_blocks_with_cir_and_rel(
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
    excess_isr: Option<&[f64]>,
) -> EqualizeDecodeResult {
    let n_block = n_data + n_uw;
    let c = get_constellation(const_id);
    let ldpc = get_ldpc_code(code_rate);
    let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);

    let total_coded_bits = n_cw * ldpc.n_bits;
    let (perm, inv_perm) = closed_form_interleaver(total_coded_bits, interleaver_tag);
    let slot_bits = n_blocks * n_data * c.bits_per_symbol;
    let snr_lin = cir_snr_lin(cir);
    let use_tv = should_use_tv_mmse(n_data, cir, snr_lin, excess_isr);
    let passes = turbo_passes.max(1);
    let ldpc_iters = ldpc_max_iter.max(40);

    // Known deterministic LFSR padding filler bits in the trailing unused slot positions.
    let filler_bits = if slot_bits > total_coded_bits && (1..=4).contains(&interleaver_tag) {
        lfsr_filler_bits(slot_bits - total_coded_bits, (interleaver_tag - 1) as u8)
    } else {
        Vec::new()
    };

    let build_feedback = |dec: &crate::ldpc::LdpcDecodeResult| -> (Vec<f64>, Vec<f64>) {
        let mut ext_ic = vec![0.0f64; slot_bits];
        let mut apriori = vec![0.0f64; slot_bits];
        for i in 0..total_coded_bits {
            let bit_idx = perm[i];
            let cw_idx = bit_idx / ldpc.n_bits;
            if dec.converged[cw_idx] {
                let hard_llr = if dec.coded_hat[bit_idx] == 0 {
                    20.0
                } else {
                    -20.0
                };
                ext_ic[i] = hard_llr;
                apriori[i] = hard_llr.clamp(-12.0, 12.0);
            } else {
                let e = dec.ext_llrs[bit_idx];
                ext_ic[i] = 0.85 * e;
                apriori[i] = (0.75 * e).clamp(-12.0, 12.0);
            }
        }
        for (j, &fb) in filler_bits.iter().enumerate() {
            let hard_llr = if fb == 0 { 20.0 } else { -20.0 };
            ext_ic[total_coded_bits + j] = hard_llr;
            apriori[total_coded_bits + j] = hard_llr.clamp(-12.0, 12.0);
        }
        (ext_ic, apriori)
    };

    let mut eq_data = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
    let mut eq_var = vec![1.0f64; n_blocks * n_data];
    let mut info_hat = vec![0u8; n_cw * ldpc.k_bits];
    let mut converged = vec![false; n_cw];
    let mut apriori_llrs: Vec<f64> = Vec::new();

    if use_tv {
        let (mut h_list, mut y_clean_list, n_y) =
            build_tv_mmse_blocks(rx_syms, cir, n_blocks, n_data, n_uw, l_pre, l_post);
        let y_rel_lo = n_uw.saturating_sub(cir.l_pre);
        for k in 0..n_blocks {
            apply_tv_obs_weights(
                &mut h_list[k],
                &mut y_clean_list[k],
                n_y,
                n_data,
                k * n_block + y_rel_lo,
                snr_lin,
                excess_isr,
            );
        }
        let mut soft_mean_tv = vec![Complex64::new(0.0, 0.0); n_blocks * n_data];
        let mut soft_var_tv = vec![1.0f64; n_blocks * n_data];
        let allow_dd_cir = cir.coh < 0.93 && n_data >= 48 && cir.est_snr_db >= 8.0;

        for p_idx in 0..passes {
            if p_idx >= 1 && allow_dd_cir {
                for k in 0..n_blocks {
                    let sbar = &soft_mean_tv[k * n_data..(k + 1) * n_data];
                    let v_slice = &soft_var_tv[k * n_data..(k + 1) * n_data];
                    if let Some((mut h_new, mut y_new)) = refine_tv_block_dd_cir(
                        rx_syms, &uw, cir, k, n_blocks, n_data, n_uw, sbar, v_slice, snr_lin,
                        excess_isr,
                    ) {
                        apply_tv_obs_weights(
                            &mut h_new,
                            &mut y_new,
                            n_y,
                            n_data,
                            k * n_block + y_rel_lo,
                            snr_lin,
                            excess_isr,
                        );
                        h_list[k] = h_new;
                        y_clean_list[k] = y_new;
                    }
                }
            }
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

            let llrs_all = if p_idx >= 1 && c.bits_per_symbol >= 3 && apriori_llrs.len() == slot_bits
            {
                demap_llr_max_log_apriori(&eq_data, &eq_var, &apriori_llrs, c, 0, llr_clip)
            } else {
                demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip)
            };
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat.clone();
            converged = dec.converged.clone();
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let (ext_full, ap_full) = build_feedback(&dec);
            apriori_llrs = ap_full;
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
                        let w_i = fft_data_sym_obs_weight(
                            excess_isr, k, n_block, n_data, n_uw, l_pre, l_post, i, snr_lin,
                        );
                        eq_data[k * n_data + i] = x_hat[i] / alpha_eq;
                        eq_var[k * n_data + i] = (post_var / w_i).max(1e-6);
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
                        let w_i = fft_data_sym_obs_weight(
                            excess_isr, k, n_block, n_data, n_uw, l_pre, l_post, i, snr_lin,
                        );
                        eq_data[k * n_data + i] = ic_t[i] / beta + sm_blk[i];
                        eq_var[k * n_data + i] = (post_var / w_i).max(1e-5);
                    }
                }
            }

            let llrs_all = if p_idx >= 1 && c.bits_per_symbol >= 3 && apriori_llrs.len() == slot_bits
            {
                demap_llr_max_log_apriori(&eq_data, &eq_var, &apriori_llrs, c, 0, llr_clip)
            } else {
                demap_llr_max_log(&eq_data, &eq_var, c, 0, llr_clip)
            };
            let mut llrs_cw = vec![0.0f64; total_coded_bits];
            for i in 0..total_coded_bits {
                llrs_cw[i] = llrs_all[inv_perm[i]];
            }
            let dec = ldpc.decode_batch(&llrs_cw, ldpc_iters, 0.75, llr_clip);
            info_hat = dec.info_hat.clone();
            converged = dec.converged.clone();
            if converged.iter().all(|&b| b) || p_idx + 1 == passes {
                break;
            }
            let (ext_full, ap_full) = build_feedback(&dec);
            apriori_llrs = ap_full;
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
        l_pre: l_pre_uw,
        l_post: l_post_uw,
        tap_pdp: Vec::new(),
        uw_noise_ratio: 1e-4,
        h_blocks,
        ch_h_profile_db,
        est_noise_var: nv_uw,
        est_snr_db,
        coh: 0.999,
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

    #[test]
    fn sparse_extended_echo_and_wiener_weights_recover_5ms_longpath_burst() {
        // 1. Wiener weights enforce unity DC gain on static channels and symmetry at block midpoint.
        let u_win = wiener_uw_window(4, 10, 6);
        let (w_stat, _) = wiener_temporal_weights(&u_win, 4.5, 0.999, 1e-3);
        let sum_w: f64 = w_stat.iter().sum();
        assert!((sum_w - 1.0).abs() < 1e-9, "static Wiener weights must sum to 1, got {sum_w}");

        // 2. Encode a G3 burst and apply an equal-power 5.0 ms (+12 sym) long-path echo (beyond l_post=11).
        let (n_data, n_uw, l_pre, l_post, baud) = (96usize, 32usize, 3usize, 11usize, 2400.0f64);
        let n_block = n_data + n_uw;
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let ldpc = get_ldpc_code(CodeRate::R3_4);
        let c = get_constellation(ConstellationId::Psk8);
        let n_cw = 3usize;
        let info_bits: Vec<u8> = (0..n_cw * ldpc.k_bits).map(|i| ((i * 7 + 3) & 1) as u8).collect();
        let mut coded = Vec::with_capacity(n_cw * ldpc.n_bits);
        for cw in 0..n_cw {
            coded.extend_from_slice(&ldpc.encode_one(&info_bits[cw * ldpc.k_bits..(cw + 1) * ldpc.k_bits]));
        }
        let (perm, _) = closed_form_interleaver(coded.len(), 1);
        let mut tx_bits = vec![0u8; 6 * n_data * c.bits_per_symbol];
        for i in 0..coded.len() {
            tx_bits[i] = coded[perm[i]];
        }
        let pay_syms = map_bits(&tx_bits, c, 0);
        let n_blocks = 6usize;
        let mut tx = Vec::with_capacity(n_uw + n_blocks * n_block);
        tx.extend_from_slice(&uw);
        for k in 0..n_blocks {
            tx.extend_from_slice(&pay_syms[k * n_data..(k + 1) * n_data]);
            tx.extend_from_slice(&uw);
        }

        // Apply 2-path channel: tap 0 = 1/sqrt(2), tap +12 (5.0 ms) = j/sqrt(2)
        let g_path = std::f64::consts::FRAC_1_SQRT_2;
        let mut rx = vec![Complex64::new(0.0, 0.0); tx.len()];
        for i in 0..tx.len() {
            rx[i] = tx[i] * g_path;
            if i >= 12 {
                rx[i] += tx[i - 12] * Complex64::new(0.0, g_path);
            }
        }
        let (tau_ms, _) = measure_uw_channel_metrics(&rx, n_blocks, n_data, n_uw, l_pre, l_post, baud);
        assert!(
            tau_ms >= 2.0,
            "sparse extended echo must measure ~2.5 ms RMS delay spread for 5 ms echo, got {tau_ms:.2} ms"
        );
        let cir = estimate_uw_cirs(&rx, n_blocks, n_data, n_uw, l_pre, l_post);
        assert!(cir.l_post >= 12, "expected extended l_post >= 12, got {}", cir.l_post);
        let dec = equalize_and_decode_blocks_with_cir(
            &rx, n_blocks, n_data, n_uw, l_pre, l_post, ConstellationId::Psk8, CodeRate::R3_4, n_cw, 1, 3, 40, 20.0, &cir,
        );
        assert!(dec.converged.iter().all(|&ok| ok), "all G3 codewords must decode cleanly on 5 ms echo");
        assert_eq!(dec.info_bits, info_bits);
    }

    #[test]
    fn zero_blanked_uw_symbol_does_not_leave_boundary_data_llrs_overconfident() {
        // Static wide 2-path channel (coh > 0.995 -> clean burst uses FFT-FDE).
        // Zero-blanking trailing UW symbol `n_uw + n_data + 2` (which carries the lag +2 echo of
        // boundary data symbol `n_data - 1` / `n_data - 2`) leaves FFT-FDE boundary data LLRs
        // corrupted & over-confident if the UW erasure is ignored.
        let (n_data, n_uw, l_pre, l_post) = (96usize, 32usize, 3usize, 11usize);
        let n_block = n_data + n_uw;
        let n_blocks = 4usize;
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let c = get_constellation(ConstellationId::Qpsk);
        let mut rng = Lcg(0x2026_0701_0001_BEEF);
        let mut tx_data = Vec::with_capacity(n_blocks * n_data);
        let mut tx = Vec::with_capacity(n_uw + n_blocks * n_block);
        tx.extend_from_slice(&uw);
        for _ in 0..n_blocks {
            let mut bits = Vec::with_capacity(n_data * 2);
            for _ in 0..(n_data * 2) {
                bits.push((rng.next_u64() & 1) as u8);
            }
            let syms = map_bits(&bits, c, 0);
            tx_data.extend_from_slice(&syms);
            tx.extend_from_slice(&syms);
            tx.extend_from_slice(&uw);
        }
        // Static 2-tap dispersive channel: main tap at 0, strong causal echo at +2 symbols
        let amp = std::f64::consts::FRAC_1_SQRT_2;
        let mut rx_clean = vec![Complex64::new(0.0, 0.0); tx.len()];
        for i in 0..tx.len() {
            rx_clean[i] = tx[i] * amp;
            if i >= 2 {
                rx_clean[i] += tx[i - 2] * Complex64::new(0.0, amp);
            }
            // Add tiny +26 dB AWGN so SNR is high and FFT-FDE is chosen on clean bursts
            rx_clean[i] += Complex64::new(rng.gauss() * 0.035, rng.gauss() * 0.035);
        }
        let cir = estimate_uw_cirs(&rx_clean, n_blocks, n_data, n_uw, l_pre, l_post);
        assert!(cir.coh > 0.992, "expected static coh > 0.992, got {:.4}", cir.coh);

        // Zero-blank trailing UW symbols [n_uw + n_data .. n_uw + n_data + 3] in block 0
        let mut rx_blanked = rx_clean;
        let mut isr = vec![0.0f64; rx_blanked.len()];
        for off in 0..3 {
            let idx = n_uw + n_data + off;
            rx_blanked[idx] = Complex64::new(0.0, 0.0);
            isr[idx] = 1.0;
        }

        // Without UW erasure weighting (FFT-FDE ignores blanked UW): boundary data symbol `n_data - 1`
        // suffers severe circular-convolution distortion with full LLR confidence.
        let without = equalize_blocks_to_llrs_with_cir_and_rel(
            &rx_blanked, n_blocks, n_data, n_uw, l_pre, l_post, ConstellationId::Qpsk, 20.0, &cir, None,
        );
        let with = equalize_blocks_to_llrs_with_cir_and_rel(
            &rx_blanked, n_blocks, n_data, n_uw, l_pre, l_post, ConstellationId::Qpsk, 20.0, &cir, Some(&isr),
        );
        let err_without = (without.eq_data[n_data - 1] - tx_data[n_data - 1]).norm();
        let err_with = (with.eq_data[n_data - 1] - tx_data[n_data - 1]).norm();
        assert!(
            err_without > 0.35 && err_with < 0.20,
            "switching erased wide block to heteroscedastic TV-MMSE must eliminate blanked-UW pull on boundary data (err_with={err_with:.3}, err_without={err_without:.3})"
        );

        // Also check PRE25 FFT-FDE fallback (`tap_pdp.is_empty()`): boundary data LLRs must be
        // strongly down-weighted instead of staying at full confidence when trailing UW is blanked.
        let mut cir_pre = cir;
        cir_pre.tap_pdp.clear();
        let pre_without = equalize_blocks_to_llrs_with_cir_and_rel(
            &rx_blanked, n_blocks, n_data, n_uw, l_pre, l_post, ConstellationId::Qpsk, 20.0, &cir_pre, None,
        );
        let pre_with = equalize_blocks_to_llrs_with_cir_and_rel(
            &rx_blanked, n_blocks, n_data, n_uw, l_pre, l_post, ConstellationId::Qpsk, 20.0, &cir_pre, Some(&isr),
        );
        let b_idx = (n_data - 1) * 2;
        let llr_mag_without = pre_without.llrs[b_idx].abs() + pre_without.llrs[b_idx + 1].abs();
        let llr_mag_with = pre_with.llrs[b_idx].abs() + pre_with.llrs[b_idx + 1].abs();
        assert!(
            llr_mag_with < llr_mag_without * 0.15,
            "PRE25 FFT-FDE fallback must down-weight boundary data LLRs next to blanked UW (with={llr_mag_with:.2}, without={llr_mag_without:.2})"
        );
    }
}
