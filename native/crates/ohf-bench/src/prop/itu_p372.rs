//! Offline ITU-R P.372 external radio noise model (man-made, galactic, and atmospheric HF floor).

use serde::{Deserialize, Serialize};

/// ITU-R P.372 man-made noise environment class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoiseEnvironment {
    QuietRural,
    Rural,
    Residential,
    City,
}

impl NoiseEnvironment {
    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "quiet_rural" | "quiet-rural" | "quiet" => Self::QuietRural,
            "rural" => Self::Rural,
            "city" | "urban" => Self::City,
            _ => Self::Residential,
        }
    }

    /// ITU-R P.372-15 Table 1 coefficients `(c, d)` for `F_am = c - d * log10(f_mhz)`.
    pub fn man_made_coeffs(self) -> (f64, f64) {
        match self {
            Self::QuietRural => (53.6, 28.6),
            Self::Rural => (67.2, 27.7),
            Self::Residential => (72.5, 27.7),
            Self::City => (76.8, 27.7),
        }
    }
}

/// Man-made median external noise figure `F_am` (dB above kT0B) at `freq_mhz`.
pub fn man_made_fa_db(freq_mhz: f64, env: NoiseEnvironment) -> f64 {
    let f = freq_mhz.clamp(0.3, 100.0);
    let (c, d) = env.man_made_coeffs();
    (c - d * f.log10()).max(0.0)
}

/// Galactic median external noise figure `F_ag` (dB above kT0B) at `freq_mhz` (ITU-R P.372).
pub fn galactic_fa_db(freq_mhz: f64) -> f64 {
    let f = freq_mhz.clamp(1.0, 100.0);
    (52.0 - 23.0 * f.log10()).max(0.0)
}

/// Simplified mid-latitude atmospheric noise median `F_aa` (dB above kT0B) for day/night HF.
pub fn atmospheric_fa_db(freq_mhz: f64, is_night: bool) -> f64 {
    let f = freq_mhz.clamp(1.5, 54.0);
    let base = if is_night { 86.0 } else { 68.0 };
    let slope = if is_night { 36.0 } else { 32.0 };
    (base - slope * f.log10()).max(0.0)
}

/// Combined external noise factor `F_a` (dB above thermal kT0B) via power addition.
pub fn combined_external_fa_db(freq_mhz: f64, env: NoiseEnvironment, is_night: bool) -> f64 {
    let f_mm = 10.0_f64.powf(man_made_fa_db(freq_mhz, env) / 10.0);
    let f_gal = 10.0_f64.powf(galactic_fa_db(freq_mhz) / 10.0);
    let f_atm = 10.0_f64.powf(atmospheric_fa_db(freq_mhz, is_night) / 10.0);
    10.0 * (f_mm + f_gal + f_atm).max(1.0).log10()
}

/// Total external noise power (dBm) inside receiver bandwidth `bw_hz`.
pub fn noise_floor_dbm(freq_mhz: f64, bw_hz: f64, env: NoiseEnvironment, is_night: bool) -> f64 {
    let fa = combined_external_fa_db(freq_mhz, env, is_night);
    -174.0 + fa + 10.0 * bw_hz.max(1.0).log10()
}
