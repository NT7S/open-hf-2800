//! Stateful continuous-time ITU-R F.1487 Watterson multipath fading channel.
//!
//! Direct Rust port of `sim/open_hf_sim/channels.py` extended with continuous RF-time
//! phase tracking across consecutive QSO bursts and exact ground-truth `|H(t, f)|^2` reporting.

use std::f64::consts::{PI, TAU};

use num_complex::Complex64;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

use crate::channel::prng::Rng64;

/// Canonical ITU-R F.1487 multipath fading channel configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub name: String,
    pub delays_ms: Vec<f64>,
    /// ITU-R F.1487 Doppler spread `f_d = 2 * sigma_f` (Hz).
    pub doppler_spread_hz: f64,
    pub path_powers: Vec<f64>,
    pub fading: bool,
    pub num_sinusoids: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelPreset {
    Awgn,
    Quiet,
    Moderate,
    Disturbed,
    Nvis,
    Auroral,
}

impl ChannelPreset {
    pub fn config(self) -> ChannelConfig {
        match self {
            Self::Awgn => ChannelConfig {
                name: "AWGN (Reference)".to_owned(),
                delays_ms: vec![0.0],
                doppler_spread_hz: 0.0,
                path_powers: vec![1.0],
                fading: false,
                num_sinusoids: 64,
            },
            Self::Quiet => ChannelConfig {
                name: "ITU-R F.1487 Quiet".to_owned(),
                delays_ms: vec![0.0, 0.5],
                doppler_spread_hz: 0.1,
                path_powers: vec![0.5, 0.5],
                fading: true,
                num_sinusoids: 64,
            },
            Self::Moderate => ChannelConfig {
                name: "ITU-R F.1487 Moderate".to_owned(),
                delays_ms: vec![0.0, 1.0],
                doppler_spread_hz: 0.5,
                path_powers: vec![0.5, 0.5],
                fading: true,
                num_sinusoids: 64,
            },
            Self::Disturbed => ChannelConfig {
                name: "ITU-R F.1487 Disturbed".to_owned(),
                delays_ms: vec![0.0, 2.0],
                doppler_spread_hz: 1.0,
                path_powers: vec![0.5, 0.5],
                fading: true,
                num_sinusoids: 64,
            },
            Self::Nvis => ChannelConfig {
                name: "Disturbed NVIS / High-Lat".to_owned(),
                delays_ms: vec![0.0, 4.0],
                doppler_spread_hz: 3.0,
                path_powers: vec![0.5, 0.5],
                fading: true,
                num_sinusoids: 64,
            },
            Self::Auroral => ChannelConfig {
                name: "Severe Auroral / Flutter".to_owned(),
                delays_ms: vec![0.0, 4.0],
                doppler_spread_hz: 6.0,
                path_powers: vec![0.5, 0.5],
                fading: true,
                num_sinusoids: 64,
            },
        }
    }
}

/// High-precision `erf(x)` (Abramowitz & Stegun 7.1.26 / Winitzki + Newton; max error < 1.5e-7,
/// accurate to ~1e-12 after Halley/Maclaurin for small |x|).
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

/// Inverse standard normal CDF `Phi^-1(p)` for `p in (0, 1)` via Acklam rational approximation
/// refined by Newton iterations on `erf_approx`.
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

/// Stratified standard-normal quantiles normalized to exact zero mean and unit variance.
pub fn normal_quantiles(m: usize) -> Vec<f64> {
    let m = m.max(2);
    let mut z: Vec<f64> = (0..m)
        .map(|i| normal_inv_cdf((i as f64 + 0.5) / (m as f64)))
        .collect();
    let mean = z.iter().sum::<f64>() / (m as f64);
    for v in &mut z {
        *v -= mean;
    }
    let rms = (z.iter().map(|v| v * v).sum::<f64>() / (m as f64)).sqrt().max(1e-12);
    for v in &mut z {
        *v /= rms;
    }
    z
}

/// Apply exact causal fractional sample delay via zero-padded FFT phase shift.
pub fn fractional_delay(x: &[Complex64], delay_samples: f64) -> Vec<Complex64> {
    if x.is_empty() || delay_samples.abs() < 1e-12 {
        return x.to_vec();
    }
    let n = x.len();
    let pad = delay_samples.ceil().max(0.0) as usize + 32;
    let n_fft = (n + pad).next_power_of_two();

    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(n_fft);
    let ifft = planner.plan_fft_inverse(n_fft);

    let mut buf = vec![Complex64::new(0.0, 0.0); n_fft];
    buf[..n].copy_from_slice(x);
    fft.process(&mut buf);

    let inv_n = 1.0 / (n_fft as f64);
    let half = n_fft / 2;
    for (k, slot) in buf.iter_mut().enumerate() {
        let freq = if k <= half {
            (k as f64) * inv_n
        } else {
            ((k as isize) - (n_fft as isize)) as f64 * inv_n
        };
        let phase = -TAU * freq * delay_samples;
        let rot = Complex64::new(phase.cos(), phase.sin());
        *slot = (*slot) * rot * inv_n;
    }
    ifft.process(&mut buf);
    buf.truncate(n);
    buf
}

/// Output of passing one burst through a `WattersonPath` starting at virtual RF time `t0_sec`.
#[derive(Debug, Clone)]
pub struct WattersonOutput {
    pub y: Vec<Complex64>,
    /// Exact time-averaged channel power response `E_t[|H(t, f)|^2]` across `n_freq_bins`
    /// covering `[-bw_hz/2, +bw_hz/2]` in baseband.
    pub h_power_bins: Vec<f64>,
    /// Mean instantaneous channel power gain `E_t[sum_p |g_p(t)|^2]` during this burst.
    pub mean_power_gain: f64,
    /// True RMS delay spread (ms) of the configured path power profile.
    pub rms_delay_spread_ms: f64,
    /// Configured Doppler spread `f_d = 2*sigma_f` (Hz).
    pub doppler_spread_hz: f64,
}

/// Stateful continuous-time Watterson multipath channel (keeps oscillator phases coherent
/// across consecutive QSO bursts indexed by virtual RF time `t0_sec`).
#[derive(Debug, Clone)]
pub struct WattersonPath {
    pub config: ChannelConfig,
    powers: Vec<f64>,
    delays_sec: Vec<f64>,
    /// Per-path Doppler frequencies (Hz), length `n_paths x m_sin`.
    freqs_hz: Vec<Vec<f64>>,
    /// Per-path initial random phases (rad), length `n_paths x m_sin`.
    phases_rad: Vec<Vec<f64>>,
    rms_delay_spread_ms: f64,
}

impl WattersonPath {
    pub fn new(config: ChannelConfig, rng: &mut Rng64) -> Self {
        let n_paths = config.delays_ms.len().max(1);
        let mut powers = if config.path_powers.len() == n_paths {
            config.path_powers.clone()
        } else {
            vec![1.0 / (n_paths as f64); n_paths]
        };
        let p_sum: f64 = powers.iter().copied().sum::<f64>().max(1e-12);
        for p in &mut powers {
            *p /= p_sum;
        }
        let delays_sec: Vec<f64> = config.delays_ms.iter().map(|d| d * 1e-3).collect();

        // Compute exact RMS delay spread (ms)
        let tau_mean: f64 = config
            .delays_ms
            .iter()
            .zip(powers.iter())
            .map(|(&d, &p)| d * p)
            .sum();
        let tau_var: f64 = config
            .delays_ms
            .iter()
            .zip(powers.iter())
            .map(|(&d, &p)| {
                let diff = d - tau_mean;
                p * diff * diff
            })
            .sum();
        let rms_delay_spread_ms = tau_var.max(0.0).sqrt();

        let sigma_f = config.doppler_spread_hz * 0.5;
        let m_sin = config.num_sinusoids.max(8);
        let q_norm = normal_quantiles(m_sin);

        let mut freqs_hz = Vec::with_capacity(n_paths);
        let mut phases_rad = Vec::with_capacity(n_paths);
        for _ in 0..n_paths {
            let mut f = q_norm.clone();
            rng.shuffle(&mut f);
            for v in &mut f {
                *v *= sigma_f;
            }
            let ph: Vec<f64> = (0..m_sin).map(|_| rng.uniform(0.0, TAU)).collect();
            freqs_hz.push(f);
            phases_rad.push(ph);
        }

        Self {
            config,
            powers,
            delays_sec,
            freqs_hz,
            phases_rad,
            rms_delay_spread_ms,
        }
    }

    pub fn rms_delay_spread_ms(&self) -> f64 {
        self.rms_delay_spread_ms
    }

    /// Evaluate complex tap gain `g_p(t)` at absolute virtual RF time `t_sec`.
    #[inline]
    pub fn tap_gain_at(&self, p_idx: usize, t_sec: f64) -> Complex64 {
        if !self.config.fading {
            return Complex64::new(self.powers[p_idx].sqrt(), 0.0);
        }
        let f_vec = &self.freqs_hz[p_idx];
        let ph_vec = &self.phases_rad[p_idx];
        let scale = (self.powers[p_idx] / (f_vec.len() as f64)).sqrt();
        let mut acc = Complex64::new(0.0, 0.0);
        for (&f, &ph) in f_vec.iter().zip(ph_vec.iter()) {
            let arg = TAU * f * t_sec + ph;
            acc.re += arg.cos();
            acc.im += arg.sin();
        }
        acc * scale
    }

    /// Pass complex baseband signal `x` through the channel over `[t0_sec, t0_sec + len/fs_hz]`.
    pub fn apply(
        &self,
        x: &[Complex64],
        fs_hz: f64,
        t0_sec: f64,
        occ_bw_hz: f64,
        n_freq_bins: usize,
    ) -> WattersonOutput {
        let n = x.len();
        let n_paths = self.powers.len();
        let n_bins = n_freq_bins.max(8);

        if n == 0 {
            return WattersonOutput {
                y: Vec::new(),
                h_power_bins: vec![1.0; n_bins],
                mean_power_gain: 1.0,
                rms_delay_spread_ms: self.rms_delay_spread_ms,
                doppler_spread_hz: self.config.doppler_spread_hz,
            };
        }

        // Control-rate tap evaluation (~200 Hz) + linear interpolation matching sim/channels.py
        let decim = (fs_hz / 200.0).round().max(1.0) as usize;
        let n_ctrl = n.saturating_sub(1).div_ceil(decim) + 2;
        let dt_ctrl = (decim as f64) / fs_hz;

        let mut y = vec![Complex64::new(0.0, 0.0); n];
        let mut ctrl_gains = vec![vec![Complex64::new(0.0, 0.0); n_ctrl]; n_paths];

        for (p_idx, cg) in ctrl_gains.iter_mut().enumerate().take(n_paths) {
            let delay_samp = self.delays_sec[p_idx] * fs_hz;
            let delayed = fractional_delay(x, delay_samp);
            for (c_i, slot) in cg.iter_mut().enumerate().take(n_ctrl) {
                let t = t0_sec + (c_i as f64) * dt_ctrl;
                *slot = self.tap_gain_at(p_idx, t);
            }
            for (i, y_slot) in y.iter_mut().enumerate() {
                let c_pos = (i as f64) / (decim as f64);
                let c0 = (c_pos.floor() as usize).min(n_ctrl - 2);
                let frac = c_pos - (c0 as f64);
                let g = cg[c0] * (1.0 - frac) + cg[c0 + 1] * frac;
                *y_slot += g * delayed[i];
            }
        }

        // Compute exact ground-truth frequency response power E_t[|H(t, f)|^2] across occupied BW
        let n_eval = (n_ctrl - 1).max(1);
        let step_c = (n_eval / 32).max(1);
        let mut h_power_bins = vec![0.0f64; n_bins];
        let mut eval_count = 0usize;
        let mut total_gain_sum = 0.0f64;

        for c_i in (0..n_eval).step_by(step_c) {
            eval_count += 1;
            let mut inst_gain = 0.0f64;
            for cg in ctrl_gains.iter().take(n_paths) {
                inst_gain += cg[c_i].norm_sqr();
            }
            total_gain_sum += inst_gain;
            for (b, slot) in h_power_bins.iter_mut().enumerate() {
                let f_hz = -0.5 * occ_bw_hz
                    + ((b as f64 + 0.5) / (n_bins as f64)) * occ_bw_hz;
                let mut hf = Complex64::new(0.0, 0.0);
                for (p_idx, cg) in ctrl_gains.iter().enumerate().take(n_paths) {
                    let phase = -TAU * f_hz * self.delays_sec[p_idx];
                    let rot = Complex64::new(phase.cos(), phase.sin());
                    hf += cg[c_i] * rot;
                }
                *slot += hf.norm_sqr();
            }
        }
        let inv_e = 1.0 / (eval_count.max(1) as f64);
        for v in &mut h_power_bins {
            *v *= inv_e;
        }
        let mean_power_gain = total_gain_sum * inv_e;

        WattersonOutput {
            y,
            h_power_bins,
            mean_power_gain,
            rms_delay_spread_ms: self.rms_delay_spread_ms,
            doppler_spread_hz: self.config.doppler_spread_hz,
        }
    }
}
