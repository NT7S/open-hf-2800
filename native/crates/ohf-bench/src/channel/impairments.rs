//! Time-varying QSB fading profiles, CFO/SRO clock offsets, and 50/60 Hz mains hum injection.

use std::f64::consts::TAU;

use num_complex::Complex64;
use ohf_phy::filters::resample_fractional_sro;
use serde::{Deserialize, Serialize};

/// Slow ionospheric QSB attenuation/gain profile evaluated against virtual RF time `t_sec`.
///
/// Returns an instantaneous SNR delta in dB (e.g., `0.0` nominal, `-15.0` during a deep fade).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum QsbProfile {
    Static,
    /// Sinusoidal QSB fade oscillating between `-depth_db` and `0.0` dB (so peak is nominal).
    Sinusoidal {
        depth_db: f64,
        period_sec: f64,
        phase_rad: f64,
    },
    /// Sudden deep fade window: drops by `drop_db` (positive number, e.g. 15.0) during
    /// `[start_sec, start_sec + duration_sec]` with smooth 1.5 s raised-cosine edges.
    StepFade {
        start_sec: f64,
        duration_sec: f64,
        drop_db: f64,
    },
    /// Linear SNR ramp (e.g., dawn/dusk opening or closing).
    Ramp {
        rate_db_per_sec: f64,
        min_db: f64,
        max_db: f64,
    },
    /// Piecewise-linear empirical SNR-delta trace `(t_sec, delta_db)` for Digital Twin replay.
    EmpiricalTrace(Vec<(f64, f64)>),
}

impl QsbProfile {
    pub fn delta_db_at(&self, t_sec: f64) -> f64 {
        match self {
            Self::Static => 0.0,
            Self::Sinusoidal {
                depth_db,
                period_sec,
                phase_rad,
            } => {
                if *period_sec <= 0.0 || *depth_db <= 0.0 {
                    return 0.0;
                }
                let s = (TAU * t_sec / period_sec + phase_rad).cos();
                // 0 dB at peak, -depth_db at trough
                -0.5 * depth_db * (1.0 - s)
            }
            Self::StepFade {
                start_sec,
                duration_sec,
                drop_db,
            } => {
                let end_sec = start_sec + duration_sec.max(0.0);
                let edge = 1.5_f64.min(duration_sec.max(0.1) * 0.25);
                if t_sec < *start_sec || t_sec > end_sec {
                    0.0
                } else if t_sec < start_sec + edge {
                    let u = (t_sec - start_sec) / edge;
                    -drop_db * 0.5 * (1.0 - (std::f64::consts::PI * u).cos())
                } else if t_sec > end_sec - edge {
                    let u = (end_sec - t_sec) / edge;
                    -drop_db * 0.5 * (1.0 - (std::f64::consts::PI * u).cos())
                } else {
                    -*drop_db
                }
            }
            Self::Ramp {
                rate_db_per_sec,
                min_db,
                max_db,
            } => (rate_db_per_sec * t_sec).clamp(*min_db, *max_db),
            Self::EmpiricalTrace(pts) => {
                if pts.is_empty() {
                    return 0.0;
                }
                if t_sec <= pts[0].0 {
                    return pts[0].1;
                }
                if t_sec >= pts[pts.len() - 1].0 {
                    return pts[pts.len() - 1].1;
                }
                for w in pts.windows(2) {
                    let (t0, v0) = w[0];
                    let (t1, v1) = w[1];
                    if t_sec >= t0 && t_sec <= t1 {
                        let span = (t1 - t0).max(1e-9);
                        let alpha = (t_sec - t0) / span;
                        return v0 + alpha * (v1 - v0);
                    }
                }
                pts[pts.len() - 1].1
            }
        }
    }

    /// Apply smooth per-sample amplitude QSB envelope over `[t0_sec, t0_sec + len/fs_hz]`.
    /// Returns mean amplitude-squared power factor across the burst.
    pub fn apply_to_signal(&self, sig: &mut [Complex64], fs_hz: f64, t0_sec: f64) -> f64 {
        if matches!(self, Self::Static) || sig.is_empty() {
            return 1.0;
        }
        let inv_fs = 1.0 / fs_hz;
        let mut p_sum = 0.0f64;
        for (i, s) in sig.iter_mut().enumerate() {
            let db = self.delta_db_at(t0_sec + (i as f64) * inv_fs);
            let gain = 10.0_f64.powf(db / 20.0);
            *s *= gain;
            p_sum += gain * gain;
        }
        p_sum / (sig.len() as f64)
    }
}

/// Apply CFO frequency offset (Hz), optional SRO resampling (ppm), and optional multiplicative
/// 50/60 Hz mains hum (`hum_freq_hz`, `hum_depth_linear`) to a complex baseband burst.
pub fn apply_rf_impairments(
    x: &[Complex64],
    fs_hz: f64,
    t0_sec: f64,
    cfo_hz: f64,
    sro_ppm: f64,
    hum: Option<(f64, f64)>,
) -> Vec<Complex64> {
    let mut y = if sro_ppm.abs() > 1e-3 {
        resample_fractional_sro(x, 1.0 + sro_ppm * 1e-6)
    } else {
        x.to_vec()
    };
    let inv_fs = 1.0 / fs_hz;
    if cfo_hz.abs() > 1e-6 {
        for (i, s) in y.iter_mut().enumerate() {
            let t = t0_sec + (i as f64) * inv_fs;
            let ph = TAU * cfo_hz * t;
            *s *= Complex64::new(ph.cos(), ph.sin());
        }
    }
    if let Some((f_hum, depth)) = hum {
        if f_hum > 0.0 && depth > 0.0 {
            for (i, s) in y.iter_mut().enumerate() {
                let t = t0_sec + (i as f64) * inv_fs;
                let mod_f = 1.0 + depth * (TAU * f_hum * t).sin();
                *s *= mod_f;
            }
        }
    }
    y
}
