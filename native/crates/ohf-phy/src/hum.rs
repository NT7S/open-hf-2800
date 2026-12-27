//! F-test-gated blind UW-only mains PSU hum (50/60 Hz AM+PM harmonic) canceller.
//!
//! Direct port of `BenchModem._cancel_uw_mains_hum` in `bench/open_hf_bench/modem.py`.

use std::f64::consts::{PI, TAU};

use num_complex::Complex64;

use crate::filters::fft_c64;
use crate::linalg::{
    mat_conj_t, matmul, matvec, median_f64, solve_hpd_multi, solve_ls_complex, uw_toeplitz_matrix,
};
use crate::tables::ZC_ROOT;

/// Blindly detect and cancel multiplicative 50/60 Hz mains PSU hum using ONLY ISI-free UW samples.
/// Returns `(corrected_syms, hum_freq_hz, hum_gain_db)`.
#[allow(clippy::too_many_arguments)]
pub fn cancel_uw_mains_hum(
    rx_syms: &[Complex64],
    n_blocks: usize,
    n_data: usize,
    n_uw: usize,
    l_pre: usize,
    l_post: usize,
    baud: f64,
) -> (Vec<Complex64>, f64, f64) {
    let n_block = n_data + n_uw;
    if n_blocks < 4 || rx_syms.len() < n_uw + n_blocks * n_block {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    let (u, n_obs, n_taps, n_start) = uw_toeplitz_matrix(n_uw, l_pre, l_post, ZC_ROOT);
    let uh = mat_conj_t(&u, n_obs, n_taps);
    let mut gram = matmul(&uh, &u, n_taps, n_obs, n_taps);
    for i in 0..n_taps {
        gram[i * n_taps + i].re += 1e-4;
    }
    let pinv_ls = solve_hpd_multi(&gram, n_taps, &uh, n_obs);

    let n_uws = n_blocks + 1;
    let total_obs = n_uws * n_obs;
    let mut y_all = Vec::with_capacity(total_obs);
    let mut t_all = Vec::with_capacity(total_obs);
    let mut h_arr = vec![Complex64::new(0.0, 0.0); n_uws * n_taps];

    for k in 0..n_uws {
        let off = k * n_block + n_start;
        let y_k = &rx_syms[off..off + n_obs];
        let hk = matvec(&pinv_ls, y_k, n_taps, n_obs);
        h_arr[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
        y_all.extend_from_slice(y_k);
        for i in 0..n_obs {
            t_all.push(((off + i) as f64) / baud);
        }
    }

    let mut num_c = Complex64::new(0.0, 0.0);
    let mut den_c = 0.0f64;
    for k in 0..n_blocks {
        for t in 0..n_taps {
            let a = h_arr[k * n_taps + t];
            let b = h_arr[(k + 1) * n_taps + t];
            num_c += a.conj() * b;
            den_c += a.norm() * b.norm();
        }
    }
    let coh = (num_c.re / den_c.max(1e-12)).max(0.0);
    if coh < 0.94 {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    // On stationary channels (`coh >= 0.998`) use the burst-global mean CIR; on slowly fading
    // skywave channels (`0.94 <= coh < 0.998`, e.g. 0.5 Hz Moderate + 60 Hz hum) use a 5-UW
    // moving-average CIR, which tracks 0.5 Hz fading cleanly while placing an exact null on
    // 60/120/180/240 Hz harmonics (53.33 ms * 60 Hz = 16/5 cycles -> 5th roots of unity sum to 0).
    let use_local_cir = coh < 0.998 && n_uws >= 6;
    let build_yhat_from_h = |h_per_uw: &[Complex64]| -> Vec<Complex64> {
        let mut out = Vec::with_capacity(total_obs);
        if use_local_cir {
            let mut h_loc = vec![Complex64::new(0.0, 0.0); n_taps];
            for k in 0..n_uws {
                let lo = k.saturating_sub(2);
                let hi = (k + 3).min(n_uws);
                let inv_c = 1.0 / ((hi - lo) as f64);
                h_loc.fill(Complex64::new(0.0, 0.0));
                for j in lo..hi {
                    for t in 0..n_taps {
                        h_loc[t] += h_per_uw[j * n_taps + t] * inv_c;
                    }
                }
                let yh = matvec(&u, &h_loc, n_obs, n_taps);
                out.extend_from_slice(&yh);
            }
        } else {
            let mut h_mean = vec![Complex64::new(0.0, 0.0); n_taps];
            let inv_uws = 1.0 / (n_uws as f64);
            for k in 0..n_uws {
                for t in 0..n_taps {
                    h_mean[t] += h_per_uw[k * n_taps + t] * inv_uws;
                }
            }
            let yh1 = matvec(&u, &h_mean, n_obs, n_taps);
            for _ in 0..n_uws {
                out.extend_from_slice(&yh1);
            }
        }
        out
    };
    let mut yhat_all = build_yhat_from_h(&h_arr);
    let resid0: Vec<Complex64> = y_all
        .iter()
        .zip(yhat_all.iter())
        .map(|(&y, &yh)| y - yh)
        .collect();
    let y_norm: f64 = yhat_all.iter().map(|v| v.norm_sqr()).sum::<f64>().max(1e-12);

    let mut best_f0 = 60.0f64;
    let mut best_score = -1.0f64;
    for &f_nom in &[60.0f64, 50.0f64] {
        if 2.0 * (f_nom + 0.4) >= 0.45 * baud {
            continue;
        }
        for step in 0..33 {
            let f0 = (f_nom - 0.4) + (step as f64) * (0.8 / 32.0);
            let w = 2.0 * PI * 2.0 * f0;
            let mut dot_p = Complex64::new(0.0, 0.0);
            let mut dot_m = Complex64::new(0.0, 0.0);
            for i in 0..total_obs {
                let ang = w * t_all[i];
                let e_pos = Complex64::new(ang.cos(), ang.sin());
                let ep = yhat_all[i] * e_pos;
                let em = yhat_all[i] * e_pos.conj();
                dot_p += ep.conj() * resid0[i];
                dot_m += em.conj() * resid0[i];
            }
            let score = (dot_p.norm_sqr() + dot_m.norm_sqr()) / y_norm;
            if score > best_score {
                best_score = score;
                best_f0 = f0;
            }
        }
    }

    if best_score < 0.0 {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    let harm_freqs: Vec<f64> = [-4i32, -3, -2, -1, 1, 2, 3, 4]
        .iter()
        .map(|&m| (m as f64) * best_f0)
        .filter(|&fh| fh.abs() < 0.45 * baud)
        .collect();
    let n_h = harm_freqs.len();
    if n_h == 0 || total_obs < 4 * (n_taps + n_h) {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    let mut g_uw = vec![Complex64::new(1.0, 0.0); total_obs];
    let mut c_hum = vec![Complex64::new(0.0, 0.0); n_h];
    let inv_uws = 1.0 / (n_uws as f64);

    for _ in 0..3 {
        if use_local_cir {
            let mut h_corr = vec![Complex64::new(0.0, 0.0); n_uws * n_taps];
            let mut y_corr_k = vec![Complex64::new(0.0, 0.0); n_obs];
            for k in 0..n_uws {
                for i in 0..n_obs {
                    y_corr_k[i] = y_all[k * n_obs + i] / g_uw[k * n_obs + i];
                }
                let hk = matvec(&pinv_ls, &y_corr_k, n_taps, n_obs);
                h_corr[k * n_taps..(k + 1) * n_taps].copy_from_slice(&hk);
            }
            yhat_all = build_yhat_from_h(&h_corr);
        } else {
            let mut y_mean_obs = vec![Complex64::new(0.0, 0.0); n_obs];
            for k in 0..n_uws {
                for i in 0..n_obs {
                    y_mean_obs[i] += (y_all[k * n_obs + i] / g_uw[k * n_obs + i]) * inv_uws;
                }
            }
            let h_mean = matvec(&pinv_ls, &y_mean_obs, n_taps, n_obs);
            let yh1 = matvec(&u, &h_mean, n_obs, n_taps);
            yhat_all.clear();
            for _ in 0..n_uws {
                yhat_all.extend_from_slice(&yh1);
            }
        }
        let r_now: Vec<Complex64> = y_all
            .iter()
            .zip(yhat_all.iter())
            .map(|(&y, &yh)| y - yh)
            .collect();

        let mut b_mat = vec![Complex64::new(0.0, 0.0); total_obs * n_h];
        for i in 0..total_obs {
            let yh = yhat_all[i];
            let ti = t_all[i];
            for (h_idx, &fh) in harm_freqs.iter().enumerate() {
                let ang = 2.0 * PI * fh * ti;
                b_mat[i * n_h + h_idx] = yh * Complex64::new(ang.cos(), ang.sin());
            }
        }
        c_hum = solve_ls_complex(&b_mat, total_obs, n_h, &r_now);

        for i in 0..total_obs {
            let ti = t_all[i];
            let mut g = Complex64::new(1.0, 0.0);
            for (h_idx, &fh) in harm_freqs.iter().enumerate() {
                let ang = 2.0 * PI * fh * ti;
                g += c_hum[h_idx] * Complex64::new(ang.cos(), ang.sin());
            }
            g_uw[i] = g;
        }
    }

    let p_before: f64 = resid0.iter().map(|v| v.norm_sqr()).sum();
    let p_after: f64 = (0..total_obs)
        .map(|i| (y_all[i] - g_uw[i] * yhat_all[i]).norm_sqr())
        .sum();
    let eff_cir_params = if use_local_cir {
        (n_taps * n_uws.div_ceil(5)).min(total_obs / 2)
    } else {
        n_taps
    };
    let dof_den = total_obs.saturating_sub(eff_cir_params + n_h).max(1) as f64;
    let f_stat = ((p_before - p_after) / (n_h as f64)) / (p_after / dof_den).max(1e-12);
    let gain_db = 10.0 * (p_before.max(1e-12) / p_after.max(1e-12)).log10();

    let mut max_mod = 0.0f64;
    let mut g_all_finite = true;
    for &g in &g_uw {
        let d = (g - Complex64::new(1.0, 0.0)).norm();
        if !d.is_finite() || !g.re.is_finite() || !g.im.is_finite() || g.norm() < 0.25 {
            g_all_finite = false;
            break;
        }
        if d > max_mod {
            max_mod = d;
        }
    }
    if !(g_all_finite && f_stat >= 8.0 && gain_db >= 0.8 && max_mod <= 0.35) {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    let mut out = Vec::with_capacity(rx_syms.len());
    for (i, &sym) in rx_syms.iter().enumerate() {
        let ti = (i as f64) / baud;
        let mut g = Complex64::new(1.0, 0.0);
        for (h_idx, &fh) in harm_freqs.iter().enumerate() {
            let ang = 2.0 * PI * fh * ti;
            g += c_hum[h_idx] * Complex64::new(ang.cos(), ang.sin());
        }
        out.push(sym / g);
    }
    (out, best_f0, gain_db)
}

/// Spectral-outlier-gated narrowband CW / carrier QRM canceller for wide 2400-baud symbol streams.
///
/// Computes a 50%-overlapped 128-point Hann Welch PSD (18.75 Hz bins). A bin is a candidate when
/// it exceeds `5×` the global median PSD; the strongest candidate is excised only if it also
/// exceeds `4×` (`+6 dB`) the median of its `±2..±3`-bin (`±37..±56 Hz`) collar. Up to 2 tones
/// are removed via frequency-refined coherent additive subtraction:
///   - Continuous unkeyed carriers are subtracted directly (`1/N` residual distortion, zero ISI).
///   - Keyed OOK or fading CW tones are estimated with a zero-phase 65-symbol Hann lowpass
///     envelope and soft Wiener gate (0 subtraction during key-up, zero causal ISI tail).
///
/// No-op on AWGN, Watterson multipath, QRN and narrow IF roll-off. It **can** falsely fire on
/// low-entropy payloads (long runs of identical bytes; there is no TX scrambler), so
/// `HarqPhyModem::decode_harq_baseband` retries un-notched whenever a notched decode fails.
///
/// Retained constant for API compatibility (legacy causal IIR pole radius).
pub const QRM_NOTCH_POLE_R: f64 = 0.86;

/// Subtract one coherent CW/carrier tone at normalized angular frequency `omega_init` (rad/sym),
/// returning `(cleaned_syms, refined_omega, keyed_cw_excess_isr)`.
fn subtract_single_cw_tone(
    rx_syms: &[Complex64],
    omega_init: f64,
) -> (Vec<Complex64>, f64, Option<Vec<f64>>) {
    let n = rx_syms.len();
    if n < 32 {
        return (rx_syms.to_vec(), omega_init, None);
    }

    // Fine-refine frequency around `omega_init` in two zoom passes using non-coherent 64-symbol
    // block correlations (works identically for continuous, OOK-keyed, and fading CW tones,
    // refining residual error to < 0.15 Hz at 2400 baud so continuous carriers stay coherent).
    let span = TAU / 128.0;
    let seg_len = 64usize.min(n);
    let n_segs = (n / seg_len).max(1);
    let score_omega = |cand: f64| -> f64 {
        let rot = Complex64::new((-cand).cos(), (-cand).sin());
        let mut score = 0.0f64;
        for s in 0..n_segs {
            let base = s * seg_len;
            let mut ph = Complex64::new(1.0, 0.0);
            let mut acc = Complex64::new(0.0, 0.0);
            for i in 0..seg_len {
                acc += rx_syms[base + i] * ph;
                ph *= rot;
            }
            score += acc.norm_sqr();
        }
        score
    };
    let mut best_omega = omega_init;
    let mut best_score = -1.0f64;
    let coarse_step = span / 8.0;
    for step in 0..17 {
        let cand = omega_init + ((step as f64) - 8.0) * coarse_step;
        let score = score_omega(cand);
        if score > best_score {
            best_score = score;
            best_omega = cand;
        }
    }
    let center1 = best_omega;
    let fine_step = coarse_step / 4.0;
    for step in -4i32..=4 {
        let cand = center1 + (step as f64) * fine_step;
        let score = score_omega(cand);
        if score > best_score {
            best_score = score;
            best_omega = cand;
        }
    }
    // Burst-length-adaptive full-burst coherent zoom so continuous unkeyed carriers stay coherent
    // (`sinc^2 > 0.99`) across arbitrarily long bursts (up to 255 blocks / ~14 s) instead of
    // phase-wrapping and being misclassified as keyed CW.
    let center2 = best_omega;
    let half_search = 1.5 * fine_step;
    let coh_step = (0.35 * TAU / (n as f64)).min(fine_step / 3.0).max(1e-7);
    let n_half = ((half_search / coh_step).ceil() as i32).clamp(4, 64);
    let coh_pwr = |cand: f64| -> f64 {
        let rot = Complex64::new((-cand).cos(), (-cand).sin());
        let mut ph = Complex64::new(1.0, 0.0);
        let mut acc = Complex64::new(0.0, 0.0);
        for &s in rx_syms {
            acc += s * ph;
            ph *= rot;
        }
        acc.norm_sqr()
    };
    let mut best_coh = -1.0f64;
    let mut best_k = 0i32;
    let mut coh_grid = Vec::with_capacity((2 * n_half + 1) as usize);
    for k in -n_half..=n_half {
        let cand = center2 + (k as f64) * coh_step;
        let p = coh_pwr(cand);
        coh_grid.push(p);
        if p > best_coh {
            best_coh = p;
            best_k = k;
        }
    }
    let mut best_coh_omega = center2 + (best_k as f64) * coh_step;
    let peak_idx = (best_k + n_half) as usize;
    if peak_idx > 0 && peak_idx + 1 < coh_grid.len() {
        let ym = coh_grid[peak_idx - 1].max(1e-30).ln();
        let y0 = coh_grid[peak_idx].max(1e-30).ln();
        let yp = coh_grid[peak_idx + 1].max(1e-30).ln();
        let denom = ym - 2.0 * y0 + yp;
        if denom < -1e-12 {
            let delta = (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5);
            let cand_parab = best_coh_omega + delta * coh_step;
            let p_parab = coh_pwr(cand_parab);
            if p_parab > best_coh {
                best_coh = p_parab;
                best_coh_omega = cand_parab;
            }
        }
    }
    let n_f = n as f64;
    let seg_scale = (n_f * n_f) / ((n_segs as f64) * (seg_len as f64) * (seg_len as f64)).max(1.0);
    if best_coh > 0.70 * seg_scale * best_score {
        best_omega = best_coh_omega;
    }

    // Mix down to DC at `best_omega`: z[i] = rx[i] * exp(-j * best_omega * i)
    let mut z = Vec::with_capacity(n);
    let mut mean_z = Complex64::new(0.0, 0.0);
    let mut tot_pwr = 0.0f64;
    for (i, &s) in rx_syms.iter().enumerate() {
        let ang = -best_omega * (i as f64);
        let zi = s * Complex64::new(ang.cos(), ang.sin());
        mean_z += zi;
        tot_pwr += zi.norm_sqr();
        z.push(zi);
    }
    mean_z /= n as f64;
    tot_pwr /= n as f64;

    // Classify continuous stationary carrier vs OOK-keyed / fading CW
    let mut blk_pwr = 0.0f64;
    for s in 0..n_segs {
        let base = s * seg_len;
        let mut bmean = Complex64::new(0.0, 0.0);
        for i in 0..seg_len {
            bmean += z[base + i];
        }
        bmean /= seg_len as f64;
        blk_pwr += bmean.norm_sqr();
    }
    blk_pwr /= n_segs as f64;

    let mut out = rx_syms.to_vec();
    if mean_z.norm_sqr() >= 0.75 * blk_pwr.max(1e-18) {
        // Continuous unkeyed carrier: subtract exact coherent constant phasor (zero ISI!)
        for (i, slot) in out.iter_mut().enumerate() {
            let ang = best_omega * (i as f64);
            *slot -= mean_z * Complex64::new(ang.cos(), ang.sin());
        }
        return (out, best_omega, None);
    }

    // Keyed OOK / fading CW: zero-phase Hann lowpass envelope (`L = 65` sym = 27 ms at 2400 Bd)
    // followed by a smooth Wiener envelope gate so key-up intervals suffer 0.0 dB distortion.
    let half_w = 32usize.min((n - 1) / 2);
    let win_len = 2 * half_w + 1;
    let mut win = Vec::with_capacity(win_len);
    let mut win_sum = 0.0f64;
    let mut win_sq_sum = 0.0f64;
    for m in 0..win_len {
        let w = 0.5 * (1.0 - (TAU * ((m + 1) as f64) / ((win_len + 1) as f64)).cos());
        win.push(w);
        win_sum += w;
        win_sq_sum += w * w;
    }
    let inv_w = 1.0 / win_sum.max(1e-12);
    for w in &mut win {
        *w *= inv_w;
    }
    let enbw_ratio = win_sq_sum / (win_sum * win_sum).max(1e-18);

    let mut env = vec![Complex64::new(0.0, 0.0); n];
    let mut env_pwr = 0.0f64;
    for i in 0..n {
        let mut acc = Complex64::new(0.0, 0.0);
        let mut w_acc = 0.0f64;
        let lo = i.saturating_sub(half_w);
        let hi = (i + half_w + 1).min(n);
        for j in lo..hi {
            let w = win[j + half_w - i];
            acc += z[j] * w;
            w_acc += w;
        }
        let e = acc / w_acc.max(1e-12);
        env[i] = e;
        env_pwr += e.norm_sqr();
    }
    env_pwr /= n as f64;

    // Background wideband leakage power inside the smoothed envelope
    let p_sig = (tot_pwr - env_pwr).max(0.05 * tot_pwr).max(1e-18);
    let p_bg = p_sig * enbw_ratio;
    let mut cw_isr = vec![0.0f64; n];
    let mut any_excess = false;
    for i in 0..n {
        let p_i = env[i].norm_sqr();
        let gain = if p_i > 1e-18 {
            ((p_i - 2.0 * p_bg) / p_i).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if gain > 0.0 {
            let ang = best_omega * (i as f64);
            out[i] -= (env[i] * gain) * Complex64::new(ang.cos(), ang.sin());
        }
        // Estimate normalized post-subtraction CW residual interference-to-signal ratio:
        // highest across both sides of sharp OOK keying edges (where the 27 ms Hann window
        // lags a ~5 ms key-down/key-up step) and during strong key-down intervals. Steady
        // key-up intervals remain untouched at exact 0.0.
        let lo_i = i.saturating_sub(14);
        let hi_i = (i + 14).min(n - 1);
        let p_near = env[lo_i].norm_sqr().max(env[hi_i].norm_sqr()).max(p_i);
        // Gate above the 4.5*p_bg Rayleigh-squared noise floor (~1.1% tail) so deep key-up
        // interiors stay at exact 0.0 while true CW keying edges (>> 10*p_bg) are preserved.
        if p_near > 4.5 * p_bg {
            let edge_pwr = (env[hi_i] - env[lo_i]).norm_sqr();
            let edge_excess = (edge_pwr - 4.5 * p_bg).max(0.0);
            let resid_pwr = 0.02 * p_i * gain * gain + 0.30 * edge_excess;
            let isr = (resid_pwr / p_sig).min(4.0);
            if isr > 1e-3 {
                cw_isr[i] = isr;
                any_excess = true;
            }
        }
    }
    (out, best_omega, any_excess.then_some(cw_isr))
}

/// Remove one or more detected narrowband CW/carrier tones at normalized angular frequencies
/// `omegas` (radians/symbol) via coherent additive subtraction (matching `suppress_narrowband_qrm`).
pub fn apply_narrowband_notches(rx_syms: &[Complex64], omegas: &[f64]) -> Vec<Complex64> {
    let mut cur = rx_syms.to_vec();
    for &omega0 in omegas {
        let (next, _, _) = subtract_single_cw_tone(&cur, omega0);
        cur = next;
    }
    cur
}

/// Detect and notch up to 2 narrowband CW/carrier QRM tones in a wide 2400-baud symbol stream,
/// returning `(filtered_syms, notch_omegas, keyed_cw_excess_isr)` where `keyed_cw_excess_isr`
/// gives per-symbol normalized residual interference-to-signal ratio (`>= 0.0`) when keyed/fading
/// CW required envelope subtraction.
pub fn suppress_narrowband_qrm_with_details(
    rx_syms: &[Complex64],
    narrow_mode: bool,
) -> (Vec<Complex64>, Vec<f64>, Option<Vec<f64>>) {
    // N_FFT = 128 matches the wide block period (n_data=96 + n_uw=32), avoiding periodic UW
    // even/odd comb lines while keeping 18.75 Hz bin resolution at 2400 baud.
    const N_FFT: usize = 128;
    const HOP: usize = 64;
    const GLOBAL_RATIO_THRESH: f64 = 5.0;
    const LOCAL_RATIO_THRESH: f64 = 4.0;
    const MAX_NOTCHES: usize = 2;

    if narrow_mode || rx_syms.len() < N_FFT * 4 {
        return (rx_syms.to_vec(), Vec::new(), None);
    }

    let hann: Vec<f64> = (0..N_FFT)
        .map(|i| 0.5 * (1.0 - (TAU * (i as f64) / (N_FFT as f64)).cos()))
        .collect();

    let mut cur = rx_syms.to_vec();
    let mut omegas = Vec::with_capacity(MAX_NOTCHES);
    let mut isr_acc: Option<Vec<f64>> = None;

    for _ in 0..MAX_NOTCHES {
        let mut psd = vec![0.0f64; N_FFT];
        let mut n_seg = 0usize;
        let mut off = 0usize;
        let mut seg = vec![Complex64::new(0.0, 0.0); N_FFT];
        while off + N_FFT <= cur.len() {
            for i in 0..N_FFT {
                seg[i] = cur[off + i] * hann[i];
            }
            let spec = fft_c64(&seg, N_FFT);
            for b in 0..N_FFT {
                psd[b] += spec[b].norm_sqr();
            }
            n_seg += 1;
            off += HOP;
        }
        if n_seg == 0 {
            break;
        }

        let global_med = median_f64(&psd).max(1e-18);
        let mut best_bin = 0usize;
        let mut best_local = 0.0f64;
        for b in 0..N_FFT {
            let g_ratio = psd[b] / global_med;
            if g_ratio < GLOBAL_RATIO_THRESH {
                continue;
            }
            let collar = [
                psd[(b + N_FFT - 3) % N_FFT],
                psd[(b + N_FFT - 2) % N_FFT],
                psd[(b + 2) % N_FFT],
                psd[(b + 3) % N_FFT],
            ];
            let l_med = median_f64(&collar).max(1e-18);
            let l_ratio = psd[b] / l_med;
            if l_ratio > best_local {
                best_local = l_ratio;
                best_bin = b;
            }
        }
        if best_local < LOCAL_RATIO_THRESH {
            break;
        }

        // 3-point parabolic log-PSD refinement around `best_bin`
        let ym = psd[(best_bin + N_FFT - 1) % N_FFT].max(1e-30).ln();
        let y0 = psd[best_bin].max(1e-30).ln();
        let yp = psd[(best_bin + 1) % N_FFT].max(1e-30).ln();
        let denom = ym - 2.0 * y0 + yp;
        let delta = if denom.abs() > 1e-12 {
            (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5)
        } else {
            0.0
        };
        let omega0 = TAU * ((best_bin as f64 + delta) / (N_FFT as f64));
        let (next_cur, omega_ref, cw_isr) = subtract_single_cw_tone(&cur, omega0);
        cur = next_cur;
        omegas.push(omega_ref);
        if let Some(i_new) = cw_isr {
            match &mut isr_acc {
                Some(acc) => {
                    for (a, &b) in acc.iter_mut().zip(i_new.iter()) {
                        *a = (*a + b).min(4.0);
                    }
                }
                None => isr_acc = Some(i_new),
            }
        }
    }

    (cur, omegas, isr_acc)
}

/// Detect and notch up to 2 narrowband CW/carrier QRM tones in a wide 2400-baud symbol stream,
/// returning `(filtered_syms, notch_omegas)` so callers can apply the identical transfer function
/// to an auxiliary preamble buffer.
pub fn suppress_narrowband_qrm_with_omegas(
    rx_syms: &[Complex64],
    narrow_mode: bool,
) -> (Vec<Complex64>, Vec<f64>) {
    let (cur, omegas, _) = suppress_narrowband_qrm_with_details(rx_syms, narrow_mode);
    (cur, omegas)
}

/// Returns `(filtered_syms, notch_count)`.
pub fn suppress_narrowband_qrm(rx_syms: &[Complex64], narrow_mode: bool) -> (Vec<Complex64>, usize) {
    let (cur, omegas) = suppress_narrowband_qrm_with_omegas(rx_syms, narrow_mode);
    (cur, omegas.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::zadoff_chu_sequence;

    fn make_framed_uw_stream(n_blocks: usize, n_data: usize, n_uw: usize) -> Vec<Complex64> {
        let uw = zadoff_chu_sequence(n_uw, ZC_ROOT);
        let mut syms = Vec::with_capacity(n_uw + n_blocks * (n_data + n_uw));
        syms.extend_from_slice(&uw);
        for k in 0..n_blocks {
            for i in 0..n_data {
                let ang = 2.0 * PI * (((k * 37 + i * 13) % 16) as f64) / 16.0;
                syms.push(Complex64::new(ang.cos(), ang.sin()));
            }
            syms.extend_from_slice(&uw);
        }
        syms
    }

    #[test]
    fn hum_canceller_does_not_fire_on_clean_signal() {
        let clean = make_framed_uw_stream(12, 96, 32);
        let (out, f0, gain_db) = cancel_uw_mains_hum(&clean, 12, 96, 32, 3, 11, 2400.0);
        assert_eq!(f0, 0.0);
        assert_eq!(gain_db, 0.0);
        assert_eq!(out, clean);
    }

    #[test]
    fn hum_canceller_detects_and_removes_60hz_and_50hz_ripple() {
        let clean = make_framed_uw_stream(14, 96, 32);
        let baud = 2400.0;
        for &mains_hz in &[60.0f64, 50.0f64] {
            let impaired: Vec<Complex64> = clean
                .iter()
                .enumerate()
                .map(|(i, &s)| {
                    let t = (i as f64) / baud;
                    let am = 1.0 + 0.02 * (2.0 * PI * 2.0 * mains_hz * t + 0.3).cos();
                    let pm_ang = (6.0f64.to_radians()) * (2.0 * PI * 2.0 * mains_hz * t - 0.5).sin();
                    s * am * Complex64::new(pm_ang.cos(), pm_ang.sin())
                })
                .collect();
            let err_before: f64 = clean
                .iter()
                .zip(impaired.iter())
                .map(|(&a, &b)| (a - b).norm_sqr())
                .sum();
            let (fixed, f0, gain_db) = cancel_uw_mains_hum(&impaired, 14, 96, 32, 3, 11, baud);
            assert!((f0 - mains_hz).abs() < 0.2, "expected {mains_hz} Hz, got {f0}");
            assert!(gain_db > 10.0, "expected strong hum gain, got {gain_db} dB");
            let err_after: f64 = clean
                .iter()
                .zip(fixed.iter())
                .map(|(&a, &b)| (a - b).norm_sqr())
                .sum();
            assert!(
                err_after < err_before * 0.02,
                "hum residual error did not drop enough: before={err_before} after={err_after}"
            );
        }
    }

    #[test]
    fn narrowband_qrm_notcher_is_noop_on_clean_and_multipath_but_suppresses_cw_tone() {
        // Generate realistic wideband framed stream (CAZAC ZC-UW + pseudorandom QPSK data)
        let uw = zadoff_chu_sequence(32, ZC_ROOT);
        let mut rng: u64 = 0x1234_5678_9ABC_DEF1;
        let mut clean = Vec::with_capacity(32 + 16 * 128);
        clean.extend_from_slice(&uw);
        for _ in 0..16 {
            for _ in 0..96 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let q = (rng & 3) as usize;
                let ang = (PI * 0.25) + (q as f64) * (PI * 0.5);
                clean.push(Complex64::new(ang.cos(), ang.sin()));
            }
            clean.extend_from_slice(&uw);
        }

        // 1. Clean wideband signal: 0 notches, bit-for-bit untouched
        let (out_clean, n_clean) = suppress_narrowband_qrm(&clean, false);
        assert_eq!(n_clean, 0);
        assert_eq!(out_clean, clean);

        // 2. Strong 2-tap 4.0 ms (10-symbol) multipath signal: still 0 notches (no false positives)
        let mut mp = vec![Complex64::new(0.0, 0.0); clean.len()];
        for i in 0..clean.len() {
            mp[i] = clean[i] * 0.707;
            if i >= 10 {
                mp[i] += clean[i - 10] * Complex64::new(0.0, 0.707);
            }
        }
        let (_, n_mp) = suppress_narrowband_qrm(&mp, false);
        assert_eq!(n_mp, 0, "multipath lobes must not falsely trigger CW notcher");

        // 3. Inject strong in-band CW tone at +420 Hz (baud=2400) -> detected and excised by >15 dB
        let baud = 2400.0;
        let f_cw = 420.0;
        let mut jammed = clean.clone();
        for (i, s) in jammed.iter_mut().enumerate() {
            let ph = TAU * f_cw * (i as f64) / baud;
            *s += Complex64::new(ph.cos(), ph.sin()) * 1.2;
        }
        let (fixed, n_jam) = suppress_narrowband_qrm(&jammed, false);
        assert!(n_jam >= 1, "expected CW tone to trigger notcher");
        let tone_pwr = |sig: &[Complex64]| -> f64 {
            let mut acc = Complex64::new(0.0, 0.0);
            for (i, &s) in sig.iter().enumerate().skip(32) {
                let ph = -TAU * f_cw * (i as f64) / baud;
                acc += s * Complex64::new(ph.cos(), ph.sin());
            }
            acc.norm_sqr() / ((sig.len() - 32) as f64).powi(2)
        };
        let p_before = tone_pwr(&jammed);
        let p_after = tone_pwr(&fixed);
        assert!(
            p_after < p_before * 0.03,
            "CW tone power did not drop >15 dB: before={p_before:.4}, after={p_after:.6}"
        );

        // 4. Keyed OOK CW (50% duty cycle) must suppress key-down tone while leaving key-up symbols
        // virtually untouched (zero causal IIR ringing tail!).
        let mut keyed = clean.clone();
        for (i, s) in keyed.iter_mut().enumerate() {
            if (i / 256) % 2 == 0 {
                let ph = TAU * f_cw * (i as f64) / baud;
                *s += Complex64::new(ph.cos(), ph.sin()) * 1.4;
            }
        }
        let (fixed_k, n_k) = suppress_narrowband_qrm(&keyed, false);
        assert!(n_k >= 1, "expected keyed OOK CW tone to trigger canceller");
        // Check deep interior of key-up blocks (away from 32-sym Hann edge): residual error < -20 dB
        let mut key_up_err = 0.0f64;
        let mut key_up_cnt = 0usize;
        for i in 0..clean.len() {
            let blk = i / 256;
            let pos = i % 256;
            if blk % 2 == 1 && (48..208).contains(&pos) {
                key_up_err += (fixed_k[i] - clean[i]).norm_sqr();
                key_up_cnt += 1;
            }
        }
        let key_up_mse = key_up_err / (key_up_cnt.max(1) as f64);
        assert!(
            key_up_mse < 0.01,
            "key-up interior suffered excessive distortion (expected < 0.01, got {key_up_mse:.5})"
        );
    }

    #[test]
    fn cw_notcher_details_emit_excess_isr_only_for_keyed_edges_not_continuous_carriers() {
        let uw = zadoff_chu_sequence(32, ZC_ROOT);
        let mut rng: u64 = 0x55AA_1234_9988_7766;
        let mut clean = uw.clone();
        for _ in 0..24 {
            for _ in 0..96 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let q = ((rng >> 32) & 3) as usize;
                let ang = (PI * 0.25) + (q as f64) * (PI * 0.5);
                clean.push(Complex64::new(ang.cos(), ang.sin()));
            }
            clean.extend_from_slice(&uw);
        }

        let baud = 2400.0;
        let f_cw = 420.0;

        // 1. Continuous unkeyed carrier at an arbitrary off-bin frequency on a long 96-block
        //    (5.1 s) burst -> burst-length-adaptive coherent zoom keeps exact phasor subtraction
        //    and emits None excess_isr (no misclassification as keyed CW).
        let mut long_clean = uw.clone();
        for _ in 0..96 {
            for _ in 0..96 {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let q = ((rng >> 32) & 3) as usize;
                let ang = (PI * 0.25) + (q as f64) * (PI * 0.5);
                long_clean.push(Complex64::new(ang.cos(), ang.sin()));
            }
            long_clean.extend_from_slice(&uw);
        }
        for f_off_bin in [420.37_f64, -317.83_f64, 608.19_f64] {
            let mut cont = long_clean.clone();
            for (i, s) in cont.iter_mut().enumerate() {
                let ph = TAU * f_off_bin * (i as f64) / baud;
                *s += Complex64::new(ph.cos(), ph.sin()) * 1.2;
            }
            let (_, omegas_c, isr_c) = suppress_narrowband_qrm_with_details(&cont, false);
            assert_eq!(
                omegas_c.len(),
                1,
                "expected 1 notch for off-bin continuous carrier at {f_off_bin} Hz"
            );
            assert!(
                isr_c.is_none(),
                "continuous unkeyed carrier at {f_off_bin} Hz on 96-block burst should emit None excess_isr"
            );
        }

        // 2. Keyed OOK CW (256-sym on/off blocks) -> excess_isr peaks at transition edges and is 0.0
        //    deep inside key-up intervals.
        let mut keyed = clean;
        for (i, s) in keyed.iter_mut().enumerate() {
            if (i / 256) % 2 == 0 {
                let ph = TAU * f_cw * (i as f64) / baud;
                *s += Complex64::new(ph.cos(), ph.sin()) * 1.4;
            }
        }
        let (_, omegas_k, isr_k_opt) = suppress_narrowband_qrm_with_details(&keyed, false);
        assert!(!omegas_k.is_empty());
        let isr_k = isr_k_opt.expect("keyed OOK CW must emit excess_isr");
        assert_eq!(isr_k.len(), keyed.len());
        // Edge around i = 256 (key-down -> key-up) should have substantial excess_isr.
        let edge_peak = isr_k[240..272]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        // Deep interior of key-up block [256..512] around i = 384 must be exact 0.0.
        let key_up_mid = isr_k[360..408]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        assert!(edge_peak > 0.10, "expected strong excess_isr at OOK edge, got {edge_peak:.4}");
        assert_eq!(key_up_mid, 0.0, "deep key-up interior must stay exact 0.0, got {key_up_mid:.4}");

        // 3. 20 WPM OOK CW (60 ms = 144-symbol dit/space at 2400 baud): deep key-up centers
        //    (>= 48 symbols away from each transition edge) must stay tightly bounded near 0.0.
        let mut keyed_20wpm = long_clean;
        for (i, s) in keyed_20wpm.iter_mut().enumerate() {
            if (i / 144) % 2 == 0 {
                let ph = TAU * f_cw * (i as f64) / baud;
                *s += Complex64::new(ph.cos(), ph.sin()) * 1.0;
            }
        }
        let (_, omegas_20, isr_20_opt) = suppress_narrowband_qrm_with_details(&keyed_20wpm, false);
        assert!(!omegas_20.is_empty());
        let isr_20 = isr_20_opt.expect("20 WPM keyed OOK CW must emit excess_isr");
        let mut deep_up_cnt = 0usize;
        let mut deep_up_nonzero = 0usize;
        let mut deep_up_max = 0.0f64;
        for (i, &v) in isr_20.iter().enumerate() {
            let blk = i / 144;
            let pos = i % 144;
            if blk % 2 == 1 && (48..96).contains(&pos) {
                deep_up_cnt += 1;
                if v > 0.0 {
                    deep_up_nonzero += 1;
                    deep_up_max = deep_up_max.max(v);
                }
            }
        }
        let frac_nz = (deep_up_nonzero as f64) / (deep_up_cnt.max(1) as f64);
        assert!(
            frac_nz < 0.03 && deep_up_max < 0.015,
            "20 WPM deep key-up interior leaked excessive excess_isr: frac_nonzero={frac_nz:.3}, max={deep_up_max:.4}"
        );
    }
}
