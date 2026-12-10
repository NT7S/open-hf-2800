//! F-test-gated blind UW-only mains PSU hum (50/60 Hz AM+PM harmonic) canceller.
//!
//! Direct port of `BenchModem._cancel_uw_mains_hum` in `bench/open_hf_bench/modem.py`.

use std::f64::consts::PI;

use num_complex::Complex64;

use crate::linalg::{mat_conj_t, matmul, matvec, solve_hpd_multi, solve_ls_complex, uw_toeplitz_matrix};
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
    let coh = num_c.norm() / den_c.max(1e-12);
    if coh < 0.94 {
        return (rx_syms.to_vec(), 0.0, 0.0);
    }

    let mut h_mean = vec![Complex64::new(0.0, 0.0); n_taps];
    let inv_uws = 1.0 / (n_uws as f64);
    for k in 0..n_uws {
        for t in 0..n_taps {
            h_mean[t] += h_arr[k * n_taps + t] * inv_uws;
        }
    }
    let yhat_one = matvec(&u, &h_mean, n_obs, n_taps);
    let mut yhat_all = Vec::with_capacity(total_obs);
    for _ in 0..n_uws {
        yhat_all.extend_from_slice(&yhat_one);
    }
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

    for _ in 0..3 {
        let mut y_mean_obs = vec![Complex64::new(0.0, 0.0); n_obs];
        for k in 0..n_uws {
            for i in 0..n_obs {
                y_mean_obs[i] += (y_all[k * n_obs + i] / g_uw[k * n_obs + i]) * inv_uws;
            }
        }
        h_mean = matvec(&pinv_ls, &y_mean_obs, n_taps, n_obs);
        let yh1 = matvec(&u, &h_mean, n_obs, n_taps);
        yhat_all.clear();
        for _ in 0..n_uws {
            yhat_all.extend_from_slice(&yh1);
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
    let dof_den = total_obs.saturating_sub(n_taps + n_h).max(1) as f64;
    let f_stat = ((p_before - p_after) / (n_h as f64)) / (p_after / dof_den).max(1e-12);
    let gain_db = 10.0 * (p_before.max(1e-12) / p_after.max(1e-12)).log10();

    let max_mod = g_uw
        .iter()
        .map(|&g| (g - Complex64::new(1.0, 0.0)).norm())
        .fold(0.0f64, f64::max);
    if f_stat < 8.0 || gain_db < 0.8 || max_mod > 0.35 {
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
}
