//! Time-varying QSB fading profiles, CFO/SRO clock offsets, and 50/60 Hz mains hum injection.

use std::f64::consts::{PI, TAU};

use num_complex::Complex64;
use ohf_phy::filters::resample_fractional_sro;
use serde::{Deserialize, Serialize};

/// Realistic SSB transceiver IF passband filter (4th-order Butterworth complex baseband model).
///
/// Models an operator running a narrow IF filter (e.g. 2.2 kHz or 2.4 kHz crystal/DSP filter)
/// on a 2.8 kHz wide waveform, rolling off the band edges and adding realistic causal group delay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IfFilterConfig {
    /// Two-sided -3 dB passband width in Hz (e.g. `2200.0` for a narrow SSB IF filter).
    pub passband_bw_hz: f64,
    /// Optional center-frequency offset from baseband DC in Hz (e.g. `-100.0` for asymmetric skirt).
    pub center_offset_hz: f64,
}

/// Active in-band CW (Morse) QRM interferer inside the receiver passband.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CwQrmConfig {
    /// Tone offset from baseband center in Hz (e.g. `+420.0` Hz inside a 2400 Hz passband).
    pub offset_hz: f64,
    /// Signal-to-interference ratio relative to rated PEP `a_sat` (dB; e.g. `+8.0` = CW -8 dB below PEP).
    pub sir_pep_db: f64,
    /// Keying speed in words per minute (e.g. `18.0` WPM).
    pub wpm: f64,
}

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

fn apply_biquad_complex(buf: &mut [Complex64], fc_hz: f64, fs_hz: f64, damping: f64) {
    let k = (PI * fc_hz.clamp(50.0, fs_hz * 0.48) / fs_hz).tan();
    let k2 = k * k;
    let norm = 1.0 / (1.0 + damping * k + k2);
    let b0 = k2 * norm;
    let b1 = 2.0 * b0;
    let b2 = b0;
    let a1 = 2.0 * (k2 - 1.0) * norm;
    let a2 = (1.0 - damping * k + k2) * norm;

    let mut x1 = Complex64::new(0.0, 0.0);
    let mut x2 = Complex64::new(0.0, 0.0);
    let mut y1 = Complex64::new(0.0, 0.0);
    let mut y2 = Complex64::new(0.0, 0.0);
    for s in buf.iter_mut() {
        let x0 = *s;
        let y0 = x0 * b0 + x1 * b1 + x2 * b2 - y1 * a1 - y2 * a2;
        x2 = x1;
        x1 = x0;
        y2 = y1;
        y1 = y0;
        *s = y0;
    }
}

/// Filter a complex baseband burst through a causal 4th-order Butterworth SSB IF filter.
pub fn apply_if_passband_filter(
    x: &[Complex64],
    fs_hz: f64,
    cfg: &IfFilterConfig,
) -> Vec<Complex64> {
    if x.is_empty() || cfg.passband_bw_hz <= 0.0 {
        return x.to_vec();
    }
    let fc = (cfg.passband_bw_hz * 0.5).clamp(50.0, fs_hz * 0.48);
    let mut y = x.to_vec();
    let shift = cfg.center_offset_hz.abs() > 1e-6;
    if shift {
        let inv_fs = 1.0 / fs_hz;
        for (i, s) in y.iter_mut().enumerate() {
            let ph = -TAU * cfg.center_offset_hz * (i as f64) * inv_fs;
            *s *= Complex64::new(ph.cos(), ph.sin());
        }
    }
    // 4th-order Butterworth damping factors: 2*cos(pi/8) and 2*cos(3*pi/8)
    apply_biquad_complex(&mut y, fc, fs_hz, 1.847_759_065_022_573_5);
    apply_biquad_complex(&mut y, fc, fs_hz, 0.765_366_864_730_179_5);
    if shift {
        let inv_fs = 1.0 / fs_hz;
        for (i, s) in y.iter_mut().enumerate() {
            let ph = TAU * cfg.center_offset_hz * (i as f64) * inv_fs;
            *s *= Complex64::new(ph.cos(), ph.sin());
        }
    }
    y
}

/// Exact analytical power transfer function `|H_if(f)|^2` across `[-occ_bw/2, +occ_bw/2]`.
pub fn if_filter_power_response(
    cfg: &IfFilterConfig,
    occ_bw_hz: f64,
    n_bins: usize,
) -> Vec<f64> {
    let fc = (cfg.passband_bw_hz * 0.5).max(50.0);
    let mut out = Vec::with_capacity(n_bins);
    for k in 0..n_bins {
        let frac = ((k as f64) + 0.5) / (n_bins.max(1) as f64) - 0.5;
        let f_hz = frac * occ_bw_hz;
        let ratio = (f_hz - cfg.center_offset_hz).abs() / fc;
        out.push(1.0 / (1.0 + ratio.powi(8)));
    }
    out
}

/// Repeating Morse key-down pattern (1 = key down, 0 = key up) per dit unit for `"CQ DE K7QRM "`.
const CW_QRM_PATTERN: &[u8] = &[
    // C: -.-. (11)
    1, 1, 1, 0, 1, 0, 1, 1, 1, 0, 1, 0, 0, 0, // Q: --.- (13)
    1, 1, 1, 0, 1, 1, 1, 0, 1, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, // word space
    // D: -..
    1, 1, 1, 0, 1, 0, 1, 0, 0, 0, // E: .
    1, 0, 0, 0, 0, 0, 0, 0, // K: -.-
    1, 1, 1, 0, 1, 0, 1, 1, 1, 0, 0, 0, // 7: --...
    1, 1, 1, 0, 1, 1, 1, 0, 1, 0, 1, 0, 1, 0, 0, 0, // Q: --.-
    1, 1, 1, 0, 1, 1, 1, 0, 1, 0, 1, 1, 1, 0, 0, 0, // R: .-.
    1, 0, 1, 1, 1, 0, 1, 0, 0, 0, // M: --
    1, 1, 1, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0,
];

/// Add a continuous-time keyed CW (Morse) interferer with 5 ms raised-cosine edges into `rx_bb`.
pub fn add_cw_qrm(
    rx_bb: &mut [Complex64],
    fs_hz: f64,
    t0_sec: f64,
    a_sat: f64,
    cfg: &CwQrmConfig,
) {
    if rx_bb.is_empty() || cfg.wpm <= 0.0 {
        return;
    }
    let dot_sec = (1.2 / cfg.wpm).max(0.02);
    let edge_sec = 0.005_f64.min(dot_sec * 0.25);
    let amp = a_sat * 10.0_f64.powf(-cfg.sir_pep_db / 20.0);
    let pat_len = CW_QRM_PATTERN.len();
    let inv_fs = 1.0 / fs_hz;

    for (i, s) in rx_bb.iter_mut().enumerate() {
        let t = t0_sec + (i as f64) * inv_fs;
        let u = (t / dot_sec).max(0.0);
        let idx = (u.floor() as usize) % pat_len;
        let cur = CW_QRM_PATTERN[idx];
        if cur == 0 {
            continue;
        }
        let prev = CW_QRM_PATTERN[(idx + pat_len - 1) % pat_len];
        let next = CW_QRM_PATTERN[(idx + 1) % pat_len];
        let in_dot_sec = (u - u.floor()) * dot_sec;
        let mut env = 1.0;
        if prev == 0 && in_dot_sec < edge_sec {
            env = 0.5 * (1.0 - (PI * in_dot_sec / edge_sec).cos());
        } else if next == 0 && (dot_sec - in_dot_sec) < edge_sec {
            env = 0.5 * (1.0 - (PI * (dot_sec - in_dot_sec) / edge_sec).cos());
        }
        let ph = TAU * cfg.offset_hz * t;
        *s += Complex64::new(ph.cos(), ph.sin()) * (amp * env);
    }
}
