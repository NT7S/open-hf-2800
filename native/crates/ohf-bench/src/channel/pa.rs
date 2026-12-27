//! Rapp Solid-State Power Amplifier (SSPA) AM/AM + AM/PM model and Part 97 backoff presets.
//!
//! Matches the Phase 1 calibrated Rapp PA presets in `sim/open_hf_sim/config.py` and
//! `sim/results/summary.md` (`tier1_class_ab`, `tier2_dpd`), plus an `overdriven_alc` preset
//! to test EVM-ceiling detection.

use num_complex::Complex64;
use ohf_proto::GearId;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaPreset {
    /// Ideal linear unity-gain amplifier backed off to match rated PEP (no distortion).
    LinearBypass,
    /// Tier 1: Typical 100 W Class AB SSB transceiver (IC-7300 / FT-991A class), clean Part 97 backoff.
    Tier1ClassAb,
    /// Tier 2: 100 W SDR + Digital Predistortion (PureSignal / ANAN / HL2 class).
    Tier2Dpd,
    /// Misadjusted rig: overdriven Class AB PA pushed ~4.5 dB too hard into ALC compression (~-18 dB EVM).
    OverdrivenAlc,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaConfig {
    pub name: String,
    pub rated_pep_w: f64,
    pub a_sat: f64,
    pub smoothness_p: f64,
    pub alpha_phi_rad: f64,
    pub beta_phi: f64,
    pub q1: f64,
    pub q2: f64,
    pub linear_bypass: bool,
    /// Extra drive above Part 97 calibrated IBO (dB); 0.0 = clean, >0 = overdriven.
    pub overdrive_db: f64,
}

impl PaPreset {
    pub fn config(self) -> PaConfig {
        match self {
            Self::LinearBypass => PaConfig {
                name: "Ideal Linear PA".to_owned(),
                rated_pep_w: 100.0,
                a_sat: 1.0,
                smoothness_p: 20.0,
                alpha_phi_rad: 0.0,
                beta_phi: 1.0,
                q1: 4.0,
                q2: 4.0,
                linear_bypass: true,
                overdrive_db: 0.0,
            },
            Self::Tier1ClassAb => PaConfig {
                name: "Tier 1: 100W Class AB SSB".to_owned(),
                rated_pep_w: 100.0,
                a_sat: 1.0,
                smoothness_p: 2.2,
                alpha_phi_rad: 0.12,
                beta_phi: 0.85,
                q1: 4.0,
                q2: 4.0,
                linear_bypass: false,
                overdrive_db: 0.0,
            },
            Self::Tier2Dpd => PaConfig {
                name: "Tier 2: 100W SDR + DPD".to_owned(),
                rated_pep_w: 100.0,
                a_sat: 1.0,
                smoothness_p: 12.0,
                alpha_phi_rad: 0.0,
                beta_phi: 1.0,
                q1: 4.0,
                q2: 4.0,
                linear_bypass: false,
                overdrive_db: 0.0,
            },
            Self::OverdrivenAlc => PaConfig {
                name: "Overdriven Class AB / Heavy ALC".to_owned(),
                rated_pep_w: 100.0,
                a_sat: 1.0,
                smoothness_p: 1.8,
                alpha_phi_rad: 0.30,
                beta_phi: 0.70,
                q1: 3.0,
                q2: 3.0,
                linear_bypass: false,
                overdrive_db: 6.0,
            },
        }
    }

    /// Calibrated Part 97 Input Backoff (dB below `A_sat^2 = 1.0`) for `UW-SC-FDE` gears
    /// from `sim/results/summary.md`.
    pub fn calibrated_ibo_db(self, gear: Option<GearId>) -> f64 {
        let g = gear.unwrap_or(GearId::G4);
        let base_ibo = match self {
            Self::LinearBypass => match g {
                GearId::G0 | GearId::N0 | GearId::N1 | GearId::N1H => 3.9,
                GearId::G1 | GearId::G1H | GearId::G2 | GearId::N2 | GearId::N2H | GearId::N3 => 4.8,
                GearId::G3 | GearId::G4 => 5.4,
                GearId::G5 | GearId::G6 | GearId::N4 | GearId::N5 => 5.6,
                GearId::G7 => 5.9,
            },
            Self::Tier1ClassAb | Self::OverdrivenAlc => match g {
                GearId::G0 | GearId::N0 | GearId::N1 | GearId::N1H => 5.78,
                GearId::G1 | GearId::G1H | GearId::G2 | GearId::N2 => 6.52,
                GearId::G3 | GearId::N2H | GearId::N3 => 6.80,
                GearId::G4 => 6.99,
                GearId::G5 | GearId::N4 => 7.10,
                GearId::G6 | GearId::N5 => 7.19,
                GearId::G7 => 7.42,
            },
            Self::Tier2Dpd => match g {
                GearId::G0 | GearId::N0 | GearId::N1 | GearId::N1H => 3.12,
                GearId::G1 | GearId::G1H | GearId::G2 | GearId::N2 => 3.59,
                GearId::G3 | GearId::N2H | GearId::N3 => 3.95,
                GearId::G4 => 4.22,
                GearId::G5 | GearId::N4 => 4.38,
                GearId::G6 | GearId::N5 => 4.49,
                GearId::G7 => 4.65,
            },
        };
        let overdrive = self.config().overdrive_db;
        (base_ibo - overdrive).max(1.0)
    }
}

#[derive(Debug, Clone)]
pub struct PaOutput {
    pub y: Vec<Complex64>,
    /// Mean output power normalized to `A_sat^2 = 1.0` (so `100.0 * avg_power_norm == avg_watts`).
    pub avg_power_norm: f64,
    /// Output Backoff `OBO = -10 * log10(avg_power_norm)` (dB).
    pub obo_db: f64,
    /// Nonlinear PA EVM relative to best-fit complex linear gain (dB).
    pub pa_evm_db: f64,
}

/// Pass a unit-RMS complex baseband burst through the Rapp SSPA model at the specified IBO (dB).
pub fn apply_rapp_pa(x: &[Complex64], cfg: &PaConfig, ibo_db: f64) -> PaOutput {
    if x.is_empty() {
        return PaOutput {
            y: Vec::new(),
            avg_power_norm: 0.0,
            obo_db: 0.0,
            pa_evm_db: -99.0,
        };
    }
    // Normalize input to unit steady-state RMS before applying IBO scaling
    let mean_p = x.iter().map(|c| c.norm_sqr()).sum::<f64>() / (x.len() as f64);
    let rms_in = mean_p.sqrt().max(1e-12);
    let target_rms = cfg.a_sat * 10.0_f64.powf(-ibo_db / 20.0);
    let gain_in = target_rms / rms_in;

    let mut y = Vec::with_capacity(x.len());
    let mut sum_y2 = 0.0f64;
    let mut num_g = Complex64::new(0.0, 0.0);
    let mut den_g = 0.0f64;

    if cfg.linear_bypass {
        for &s in x {
            let v = s * gain_in;
            sum_y2 += v.norm_sqr();
            y.push(v);
        }
        let avg_p = (sum_y2 / (x.len() as f64)).max(1e-12);
        return PaOutput {
            y,
            avg_power_norm: avg_p,
            obo_db: -10.0 * avg_p.log10(),
            pa_evm_db: -99.0,
        };
    }

    let two_p = 2.0 * cfg.smoothness_p;
    let inv_two_p = 1.0 / two_p;
    let a_sat = cfg.a_sat.max(1e-6);

    for &s in x {
        let u = s * gain_in;
        let r = u.norm();
        let out = if r <= 1e-15 {
            Complex64::new(0.0, 0.0)
        } else {
            let rn = r / a_sat;
            let am_gain = 1.0 / (1.0 + rn.powf(two_p)).powf(inv_two_p);
            let phi = if cfg.alpha_phi_rad.abs() > 1e-12 {
                cfg.alpha_phi_rad * rn.powf(cfg.q1)
                    / (1.0 + (rn / cfg.beta_phi).powf(cfg.q2))
            } else {
                0.0
            };
            let rot = Complex64::new(phi.cos(), phi.sin());
            u * (am_gain * rot)
        };
        sum_y2 += out.norm_sqr();
        num_g += out * u.conj();
        den_g += u.norm_sqr();
        y.push(out);
    }

    // Best-fit linear complex gain g_opt = E[y u*] / E[|u|^2] for true distortion EVM
    let g_opt = if den_g > 1e-18 {
        num_g / den_g
    } else {
        Complex64::new(1.0, 0.0)
    };
    let mut err2 = 0.0f64;
    let mut ref2 = 0.0f64;
    for (&s, &o) in x.iter().zip(y.iter()) {
        let u_fit = s * gain_in * g_opt;
        err2 += (o - u_fit).norm_sqr();
        ref2 += u_fit.norm_sqr();
    }
    let pa_evm_db = 10.0 * (err2 / ref2.max(1e-18)).max(1e-12).log10();
    let avg_p = (sum_y2 / (x.len() as f64)).max(1e-12);

    PaOutput {
        y,
        avg_power_norm: avg_p,
        obo_db: -10.0 * avg_p.log10(),
        pa_evm_db,
    }
}

/// Measure in-band PA distortion EVM (dB) strictly within `|f| <= occ_bw_hz / 2`.
///
/// `PaOutput::pa_evm_db` is computed on the full 19.2 kHz (8x oversampled) TX waveform, which
/// includes out-of-band IMD3/IMD5 spectral regrowth that the receiver's RRC matched filter
/// rejects. For Genie-L2 ceiling evaluation (`effective_post_eq_sinr_db`), only the in-band
/// distortion energy inside the occupied passband degrades demodulator SINR.
pub fn inband_pa_evm_db(x: &[Complex64], y: &[Complex64], fs_hz: f64, occ_bw_hz: f64) -> f64 {
    let n = x.len().min(y.len());
    if n < 64 || fs_hz <= 0.0 || occ_bw_hz <= 0.0 {
        return -99.0;
    }
    // Best-fit linear complex gain g_opt = E[y x*] / E[|x|^2]
    let mut num_g = Complex64::new(0.0, 0.0);
    let mut den_g = 0.0f64;
    for i in 0..n {
        num_g += y[i] * x[i].conj();
        den_g += x[i].norm_sqr();
    }
    if den_g <= 1e-18 {
        return -99.0;
    }
    let g_opt = num_g / den_g;

    // Next power of two (capped at 65536 samples ~3.4 s for speed) for exact frequency-domain masking
    let seg_n = n.min(65_536);
    let nfft = seg_n.next_power_of_two();
    let mut err_buf = vec![Complex64::new(0.0, 0.0); nfft];
    let mut ref_buf = vec![Complex64::new(0.0, 0.0); nfft];
    for i in 0..seg_n {
        let u_fit = x[i] * g_opt;
        err_buf[i] = y[i] - u_fit;
        ref_buf[i] = u_fit;
    }
    let mut planner = FftPlanner::<f64>::new();
    let fft = planner.plan_fft_forward(nfft);
    fft.process(&mut err_buf);
    fft.process(&mut ref_buf);

    let f_cut = 0.5 * occ_bw_hz;
    let df = fs_hz / (nfft as f64);
    let mut err_inband = 0.0f64;
    let mut ref_inband = 0.0f64;
    for k in 0..nfft {
        let f = if k <= nfft / 2 {
            (k as f64) * df
        } else {
            ((k as f64) - (nfft as f64)) * df
        };
        if f.abs() <= f_cut {
            err_inband += err_buf[k].norm_sqr();
            ref_inband += ref_buf[k].norm_sqr();
        }
    }
    if ref_inband <= 1e-18 {
        return -99.0;
    }
    10.0 * (err_inband / ref_inband).max(1e-12).log10()
}
