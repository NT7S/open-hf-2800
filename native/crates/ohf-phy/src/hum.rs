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

/// Spectral-outlier-gated narrowband CW / carrier QRM notcher for wide 2400-baud symbol streams.
///
/// Computes a 50%-overlapped 128-point Hann Welch PSD (18.75 Hz bins). A bin is a candidate when
/// it exceeds `5×` the global median PSD; the strongest candidate is notched only if it also
/// exceeds `4×` (`+6 dB`) the median of its `±2..±3`-bin (`±37..±56 Hz`) collar. Up to 2 causal
/// 1st-order complex notches (`r = 0.86`, ~114 Hz BW, decay < `l_post = 11` symbols so the LMMSE
/// equalizer absorbs the notch transfer function) are applied, each at a parabolic-refined
/// frequency.
///
/// No-op on AWGN, Watterson multipath, QRN and narrow IF roll-off. It **can** falsely fire on
/// low-entropy payloads (long runs of identical bytes; there is no TX scrambler), so
/// `HarqPhyModem::decode_harq_baseband` retries un-notched whenever a notched decode fails.
///
/// Pole radius for the causal 1st-order IIR CW/carrier QRM notch filter (`suppress_narrowband_qrm`).
pub const QRM_NOTCH_POLE_R: f64 = 0.86;

/// Apply one or more causal 1st-order IIR notches at normalized angular frequencies `omegas`
/// (radians/symbol) matching `suppress_narrowband_qrm`.
pub fn apply_narrowband_notches(rx_syms: &[Complex64], omegas: &[f64]) -> Vec<Complex64> {
    let mut cur = rx_syms.to_vec();
    let gain = 0.5 * (1.0 + QRM_NOTCH_POLE_R);
    for &omega0 in omegas {
        let z0 = Complex64::new(omega0.cos(), omega0.sin());
        let p0 = z0 * QRM_NOTCH_POLE_R;
        let mut x_prev = Complex64::new(0.0, 0.0);
        let mut y_prev = Complex64::new(0.0, 0.0);
        for s in &mut cur {
            let x_cur = *s;
            let y_cur = (x_cur - z0 * x_prev) * gain + p0 * y_prev;
            x_prev = x_cur;
            y_prev = y_cur;
            *s = y_cur;
        }
    }
    cur
}

/// Detect and notch up to 2 narrowband CW/carrier QRM tones in a wide 2400-baud symbol stream,
/// returning `(filtered_syms, notch_omegas)` so callers can apply the identical transfer function
/// to an auxiliary preamble buffer.
pub fn suppress_narrowband_qrm_with_omegas(
    rx_syms: &[Complex64],
    narrow_mode: bool,
) -> (Vec<Complex64>, Vec<f64>) {
    // N_FFT = 128 matches the wide block period (n_data=96 + n_uw=32), avoiding periodic UW
    // even/odd comb lines while keeping 18.75 Hz bin resolution at 2400 baud.
    const N_FFT: usize = 128;
    const HOP: usize = 64;
    const GLOBAL_RATIO_THRESH: f64 = 5.0;
    const LOCAL_RATIO_THRESH: f64 = 4.0;
    const MAX_NOTCHES: usize = 2;

    if narrow_mode || rx_syms.len() < N_FFT * 4 {
        return (rx_syms.to_vec(), Vec::new());
    }

    let hann: Vec<f64> = (0..N_FFT)
        .map(|i| 0.5 * (1.0 - (TAU * (i as f64) / (N_FFT as f64)).cos()))
        .collect();

    let mut cur = rx_syms.to_vec();
    let mut omegas = Vec::with_capacity(MAX_NOTCHES);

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
        cur = apply_narrowband_notches(&cur, &[omega0]);
        omegas.push(omega0);
    }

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
    }
}
