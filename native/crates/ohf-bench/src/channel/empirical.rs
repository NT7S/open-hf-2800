//! Empirical channel trace (`EmpiricalChannelTrace`) captured from real on-air / KiwiSDR
//! WAV recordings via the passive ZC-UW channel sounder, and deterministic convolution replay.

use num_complex::Complex64;
use serde::{Deserialize, Serialize};

use crate::channel::prng::Rng64;

/// One time-indexed complex impulse-response snapshot `h[t, lag]` extracted from a UW block.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CirSnapshot {
    /// Timestamp relative to trace start (seconds).
    pub t_sec: f64,
    /// Complex CIR tap values `(re, im)` for lags `-l_pre ..= +l_post` at `baud` Hz.
    pub taps: Vec<(f64, f64)>,
    /// Estimated symbol-domain noise variance at this snapshot.
    pub noise_var: f64,
    /// Estimated SNR (dB) at this snapshot.
    pub snr_db: f64,
}

/// Replayable empirical HF channel trace extracted from a real recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmpiricalChannelTrace {
    pub source_name: String,
    pub narrow_mode: bool,
    pub baud_hz: f64,
    pub l_pre: usize,
    pub l_post: usize,
    pub duration_sec: f64,
    pub median_snr_db: f64,
    pub median_delay_spread_ms: f64,
    pub median_doppler_hz: f64,
    pub noise_excess_kurtosis: f64,
    pub snapshots: Vec<CirSnapshot>,
    /// Optional captured real in-band noise samples `(re, im)` at `BASEBAND_FS_HZ` (normalized
    /// to unit variance so playback scales them cleanly to the target/measured SNR).
    pub noise_pool: Vec<(f32, f32)>,
}

impl EmpiricalChannelTrace {
    /// Interpolate complex CIR taps at time `t_sec` (wrapping cleanly across `duration_sec`).
    pub fn taps_at(&self, t_sec: f64) -> Vec<Complex64> {
        if self.snapshots.is_empty() {
            return vec![Complex64::new(1.0, 0.0)];
        }
        let dur = self.duration_sec.max(1e-3);
        let tw = t_sec.rem_euclid(dur);

        let idx = self
            .snapshots
            .partition_point(|s| s.t_sec <= tw)
            .saturating_sub(1);
        let s0 = &self.snapshots[idx];
        let s1 = &self.snapshots[(idx + 1).min(self.snapshots.len() - 1)];
        let dt = (s1.t_sec - s0.t_sec).max(1e-9);
        let alpha = ((tw - s0.t_sec) / dt).clamp(0.0, 1.0);

        let n_taps = s0.taps.len().min(s1.taps.len());
        let mut out = Vec::with_capacity(n_taps);
        for i in 0..n_taps {
            let a = Complex64::new(s0.taps[i].0, s0.taps[i].1);
            let b = Complex64::new(s1.taps[i].0, s1.taps[i].1);
            out.push(a * (1.0 - alpha) + b * alpha);
        }
        // Normalize total snapshot energy so SNR scaling stays well-calibrated
        let p: f64 = out.iter().map(|c| c.norm_sqr()).sum();
        if p > 1e-12 {
            let inv = 1.0 / p.sqrt();
            for c in &mut out {
                *c *= inv;
            }
        }
        out
    }

    /// Convolve baseband signal `x` (at `fs_hz`) through the empirical time-varying CIR
    /// over `[t0_sec, t0_sec + len/fs_hz]`. Returns `(y, h_power_bins)`.
    pub fn apply(
        &self,
        x: &[Complex64],
        fs_hz: f64,
        t0_sec: f64,
        occ_bw_hz: f64,
        n_freq_bins: usize,
    ) -> (Vec<Complex64>, Vec<f64>) {
        let n = x.len();
        let n_bins = n_freq_bins.max(8);
        if n == 0 || self.snapshots.is_empty() {
            return (x.to_vec(), vec![1.0; n_bins]);
        }

        let sps = (fs_hz / self.baud_hz.max(1.0)).round().max(1.0) as isize;
        let block_step = ((fs_hz * 0.025).round().max(1.0)) as usize; // update taps every 25 ms
        let mut y = vec![Complex64::new(0.0, 0.0); n];
        let mut h_power_bins = vec![0.0f64; n_bins];
        let mut evals = 0usize;

        let mut pos = 0usize;
        while pos < n {
            let end = (pos + block_step).min(n);
            let t_mid = t0_sec + ((pos + end) as f64 * 0.5) / fs_hz;
            let taps = self.taps_at(t_mid);

            for (i, y_slot) in y.iter_mut().enumerate().take(end).skip(pos) {
                let mut acc = Complex64::new(0.0, 0.0);
                for (tap_i, &h_val) in taps.iter().enumerate() {
                    let lag_sym = (tap_i as isize) - (self.l_pre as isize);
                    let src = (i as isize) - lag_sym * sps;
                    if src >= 0 && (src as usize) < n {
                        acc += h_val * x[src as usize];
                    }
                }
                *y_slot = acc;
            }

            evals += 1;
            for (b, slot) in h_power_bins.iter_mut().enumerate() {
                let f_hz = -0.5 * occ_bw_hz + ((b as f64 + 0.5) / (n_bins as f64)) * occ_bw_hz;
                let mut hf = Complex64::new(0.0, 0.0);
                for (tap_i, &h_val) in taps.iter().enumerate() {
                    let lag_sec = ((tap_i as isize) - (self.l_pre as isize)) as f64 / self.baud_hz;
                    let ph = -std::f64::consts::TAU * f_hz * lag_sec;
                    hf += h_val * Complex64::new(ph.cos(), ph.sin());
                }
                *slot += hf.norm_sqr();
            }
            pos = end;
        }

        let inv_e = 1.0 / (evals.max(1) as f64);
        for v in &mut h_power_bins {
            *v *= inv_e;
        }
        (y, h_power_bins)
    }

    /// Draw `n_samples` of scaled empirical noise (from `noise_pool` if available, else AWGN).
    pub fn sample_noise(&self, n_samples: usize, sigma2: f64, rng: &mut Rng64) -> Vec<Complex64> {
        if self.noise_pool.len() < 64 {
            return (0..n_samples).map(|_| rng.complex_normal(sigma2)).collect();
        }
        let scale = sigma2.max(0.0).sqrt();
        let start = (rng.next_u64() as usize) % self.noise_pool.len();
        let len = self.noise_pool.len();
        (0..n_samples)
            .map(|i| {
                let (re, im) = self.noise_pool[(start + i) % len];
                Complex64::new(re as f64 * scale, im as f64 * scale)
            })
            .collect()
    }
}
