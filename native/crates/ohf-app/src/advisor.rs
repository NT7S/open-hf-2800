//! Pure-Rust Best-Band & HF Propagation Advisor (`prop-gbdt-v1`).
//!
//! Strictly advisory (never auto-keys or auto-QSYs). Combines:
//! 1. Geodesic path + NOAA solar ephemeris + F2 MUF / D-layer / grey-line / auroral features
//! 2. Compiled zero-dependency GBDTs (`PROP_OPEN_MODEL` + `PROP_SNR_MODEL`)
//! 3. Bayesian fusion with live local `SPOT_RX` (`HeardEntry`) and `OHFD` (`OhfdRxRecord`) spots
//! 4. Filtering through the active regional [`BandplanProfile`] (authorized bands + Wide/Narrow)
//! 5. Optional on-demand NOAA SWPC solar index fetch (`SFI`, `Kp`, `A`) with graceful offline fallback

use std::collections::{BTreeMap, VecDeque};
use std::f64::consts::PI;

use chrono::{DateTime, Datelike, Timelike, Utc};
use ohf_proto::{BandplanProfile, CallingMode};
use serde::{Deserialize, Serialize};

use crate::adif::freq_to_band;
use crate::state::{HeardEntry, OhfdRxRecord};

pub const PROP_NUM_FEATURES: usize = 20;

pub const PROP_FEATURE_NAMES: [&str; PROP_NUM_FEATURES] = [
    "band_mhz",
    "log2_band_mhz",
    "dist_km",
    "log10_dist_km",
    "n_hops",
    "abs_mid_lat",
    "max_ctrl_abs_lat",
    "mid_solar_elev_deg",
    "min_solar_elev_deg",
    "max_solar_elev_deg",
    "mean_daylight_cos",
    "greyline_prox",
    "season_cos",
    "sfi",
    "kp",
    "tx_pwr_dbm",
    "est_muf_mhz",
    "freq_to_muf_ratio",
    "d_layer_abs_db",
    "auroral_penalty",
];

/// Compact flat GBDT node (12 bytes; `feature == 0xFF` marks a leaf with `value`).
#[derive(Debug, Clone, Copy)]
pub struct PropGbdtNode {
    pub feature: u8,
    pub left: u16,
    pub right: u16,
    pub value: f32,
}

/// Static compiled GBDT forest (binary classifier or regressor).
#[derive(Debug, Clone, Copy)]
pub struct PropGbdtModel {
    pub base_score: f32,
    pub trees: &'static [(u32, u16)],
    pub nodes: &'static [PropGbdtNode],
}

impl PropGbdtModel {
    /// Evaluate raw additive tree output (log-odds for classifier, dB for SNR regressor).
    pub fn predict_raw(&self, features: &[f32; PROP_NUM_FEATURES]) -> f32 {
        let mut acc = if self.base_score.is_finite() {
            self.base_score
        } else {
            0.0
        };
        for &(offset, len) in self.trees {
            let start = offset as usize;
            let Some(end) = start.checked_add(len as usize) else {
                continue;
            };
            let Some(tree) = self.nodes.get(start..end) else {
                continue;
            };
            if tree.is_empty() {
                continue;
            }
            let mut idx = 0usize;
            for _ in 0..32 {
                let Some(node) = tree.get(idx) else {
                    break;
                };
                if node.feature == 0xFF {
                    if node.value.is_finite() {
                        acc += node.value;
                    }
                    break;
                }
                let fidx = node.feature as usize;
                let x = features.get(fidx).copied().unwrap_or(0.0);
                let next = if x.is_finite() && x <= node.value {
                    node.left as usize
                } else {
                    node.right as usize
                };
                if next >= tree.len() || next == idx {
                    break;
                }
                idx = next;
            }
        }
        if acc.is_finite() {
            acc
        } else {
            0.0
        }
    }

    pub fn predict_proba(&self, features: &[f32; PROP_NUM_FEATURES]) -> f32 {
        let m = self.predict_raw(features).clamp(-20.0, 20.0);
        (1.0 / (1.0 + (-m).exp())).clamp(0.0, 1.0)
    }

    pub fn predict_snr_db(&self, features: &[f32; PROP_NUM_FEATURES]) -> f32 {
        self.predict_raw(features).clamp(-35.0, 35.0)
    }
}

#[allow(clippy::excessive_precision)]
mod weights {
    use super::{PropGbdtModel, PropGbdtNode};
    include!("advisor_weights.rs");
}
pub use weights::{PROP_MODEL_VERSION, PROP_OPEN_MODEL, PROP_SNR_MODEL};

/// Source of the active solar/geomagnetic indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolarSource {
    DefaultOffline,
    NoaaLive,
    ManualOverride,
}

impl SolarSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::DefaultOffline => "Default (offline)",
            Self::NoaaLive => "NOAA SWPC live",
            Self::ManualOverride => "Manual override",
        }
    }
}

/// Solar & geomagnetic indices driving propagation features.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SolarIndices {
    /// 10.7 cm solar flux index (typically 65..260).
    pub sfi: f32,
    /// Planetary geomagnetic K-index (`0.0..=9.0`).
    pub kp: f32,
    /// Estimated planetary A-index (`0..=400`).
    pub a_index: u16,
    pub source: SolarSource,
    pub updated_utc: Option<DateTime<Utc>>,
}

impl Default for SolarIndices {
    fn default() -> Self {
        Self {
            sfi: 145.0,
            kp: 2.0,
            a_index: 10,
            source: SolarSource::DefaultOffline,
            updated_utc: None,
        }
    }
}

/// NOAA SWPC public JSON endpoints (no API key required).
pub const NOAA_F107_URL: &str = "https://services.swpc.noaa.gov/json/f107_cm_flux.json";
pub const NOAA_KP_URL: &str = "https://services.swpc.noaa.gov/products/noaa-planetary-k-index.json";

/// Parse latest `flux` from NOAA SWPC `f107_cm_flux.json` (array of objects with `"flux"`).
pub fn parse_noaa_f107_json(raw: &[u8]) -> Result<f32, String> {
    let val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid F10.7 JSON: {e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "expected JSON array for F10.7 flux".to_owned())?;
    // NOAA orders entries most-recent-first or chronological; check the first valid entry with
    // maximum `time_tag` so order never matters.
    let mut best: Option<(&str, f32)> = None;
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let flux = obj.get("flux").and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        });
        let Some(f) = flux else {
            continue;
        };
        if !f.is_finite() || !(50.0..=400.0).contains(&f) {
            continue;
        }
        let tag = obj.get("time_tag").and_then(|v| v.as_str()).unwrap_or("");
        match best {
            None => best = Some((tag, f as f32)),
            Some((prev_tag, _)) if tag >= prev_tag => best = Some((tag, f as f32)),
            _ => {}
        }
    }
    best.map(|(_, f)| f)
        .ok_or_else(|| "no valid F10.7 flux entry found".to_owned())
}

/// Parse latest `(kp, a_index)` from NOAA SWPC `noaa-planetary-k-index.json`.
///
/// Supports both the current SCN 26-21 array-of-objects schema
/// (`[{"time_tag":"...","Kp":2.33,"a_running":9,"station_count":6}, ...]`)
/// and the legacy 2D-array schema (`[["time_tag","Kp","a_running","station_count"], ...]`).
pub fn parse_noaa_kp_json(raw: &[u8]) -> Result<(f32, u16), String> {
    let val: serde_json::Value =
        serde_json::from_slice(raw).map_err(|e| format!("invalid Kp JSON: {e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "expected JSON array for Kp index".to_owned())?;

    let parse_num = |v: &serde_json::Value| -> Option<f64> {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
    };

    // 1. Current SCN 26-21 object-array format (pick maximum time_tag).
    let mut best_obj: Option<(&str, f32, u16)> = None;
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kp_val = obj
            .get("Kp")
            .or_else(|| obj.get("kp"))
            .and_then(parse_num);
        let Some(kp) = kp_val else {
            continue;
        };
        if !kp.is_finite() || !(0.0..=9.0).contains(&kp) {
            continue;
        }
        let a = obj
            .get("a_running")
            .or_else(|| obj.get("a_index"))
            .and_then(parse_num)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| v.round().clamp(0.0, 400.0) as u16)
            .unwrap_or_else(|| kp_to_approx_a(kp as f32));
        let tag = obj.get("time_tag").and_then(|v| v.as_str()).unwrap_or("");
        match best_obj {
            None => best_obj = Some((tag, kp as f32, a)),
            Some((prev_tag, _, _)) if tag >= prev_tag => best_obj = Some((tag, kp as f32, a)),
            _ => {}
        }
    }
    if let Some((_, kp, a)) = best_obj {
        return Ok((kp, a));
    }

    // 2. Legacy 2D-array fallback.
    for row in arr.iter().rev() {
        let Some(cols) = row.as_array() else {
            continue;
        };
        if cols.len() < 3 {
            continue;
        }
        let kp_val = parse_num(&cols[1]);
        let a_val = parse_num(&cols[2]);
        if let Some(kp) = kp_val {
            if kp.is_finite() && (0.0..=9.0).contains(&kp) {
                let a = a_val
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .map(|v| v.round().clamp(0.0, 400.0) as u16)
                    .unwrap_or_else(|| kp_to_approx_a(kp as f32));
                return Ok((kp as f32, a));
            }
        }
    }
    Err("no valid Kp row found".to_owned())
}

pub fn kp_to_approx_a(kp: f32) -> u16 {
    let k = kp.clamp(0.0, 9.0);
    // Standard approximate Kp -> Ap conversion table.
    const TABLE: [u16; 10] = [0, 4, 7, 15, 27, 48, 80, 140, 240, 400];
    let lo = (k.floor() as usize).min(9);
    let hi = (lo + 1).min(9);
    let frac = k - (lo as f32);
    ((TABLE[lo] as f32) * (1.0 - frac) + (TABLE[hi] as f32) * frac).round() as u16
}

/// Fetch live SFI & Kp from NOAA SWPC using the existing `curl` transport (off the UI thread).
/// Uses a bounded 15-second network timeout so stalled connections never wedge the UI.
pub fn fetch_noaa_solar_indices() -> Result<SolarIndices, String> {
    const NOAA_TIMEOUT_SEC: u32 = 15;
    let f107_raw = crate::updater::curl_get_bytes_plain(NOAA_F107_URL, NOAA_TIMEOUT_SEC)?;
    let kp_raw = crate::updater::curl_get_bytes_plain(NOAA_KP_URL, NOAA_TIMEOUT_SEC)?;
    let sfi = parse_noaa_f107_json(&f107_raw)?;
    let (kp, a_index) = parse_noaa_kp_json(&kp_raw)?;
    Ok(SolarIndices {
        sfi,
        kp,
        a_index,
        source: SolarSource::NoaaLive,
        updated_utc: Some(Utc::now()),
    })
}

/// Convert a 4-, 6-, or 8-character Maidenhead grid locator to `(lat_deg, lon_deg)` center.
pub fn maidenhead_to_latlon(raw: &str) -> Option<(f64, f64)> {
    let s = raw.trim();
    if s.len() < 4 || s.len() > 8 || !s.len().is_multiple_of(2) {
        return None;
    }
    let b = s.as_bytes();
    let f_lon = b[0].to_ascii_uppercase();
    let f_lat = b[1].to_ascii_uppercase();
    if !(b'A'..=b'R').contains(&f_lon) || !(b'A'..=b'R').contains(&f_lat) {
        return None;
    }
    if !b[2].is_ascii_digit() || !b[3].is_ascii_digit() {
        return None;
    }
    let mut lon = -180.0 + ((f_lon - b'A') as f64) * 20.0 + ((b[2] - b'0') as f64) * 2.0;
    let mut lat = -90.0 + ((f_lat - b'A') as f64) * 10.0 + ((b[3] - b'0') as f64) * 1.0;

    if s.len() >= 6 {
        let s_lon = b[4].to_ascii_uppercase();
        let s_lat = b[5].to_ascii_uppercase();
        if !(b'A'..=b'X').contains(&s_lon) || !(b'A'..=b'X').contains(&s_lat) {
            return None;
        }
        lon += ((s_lon - b'A') as f64) * (2.0 / 24.0);
        lat += ((s_lat - b'A') as f64) * (1.0 / 24.0);
        if s.len() == 8 {
            if !b[6].is_ascii_digit() || !b[7].is_ascii_digit() {
                return None;
            }
            lon += ((b[6] - b'0') as f64 + 0.5) * (2.0 / 240.0);
            lat += ((b[7] - b'0') as f64 + 0.5) * (1.0 / 240.0);
        } else {
            lon += 1.0 / 24.0;
            lat += 0.5 / 24.0;
        }
    } else {
        lon += 1.0;
        lat += 0.5;
    }
    Some((lat.clamp(-89.99, 89.99), lon.clamp(-180.0, 180.0)))
}

/// Canonicalize a valid 4- or 6-char Maidenhead grid string (`"CN85"` or `"CN85kc"`).
pub fn normalize_grid(raw: &str) -> Option<String> {
    maidenhead_to_latlon(raw)?;
    let s = raw.trim();
    let mut out = String::with_capacity(s.len());
    for (i, ch) in s.chars().enumerate() {
        if i < 2 {
            out.push(ch.to_ascii_uppercase());
        } else if i < 6 && ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push(ch);
        }
    }
    Some(out)
}

/// Great-circle `(distance_km, initial_bearing_deg)` between two `(lat, lon)` points in degrees.
pub fn great_circle_path(tx: (f64, f64), rx: (f64, f64)) -> (f64, f64) {
    let lat1 = tx.0.to_radians();
    let lon1 = tx.1.to_radians();
    let lat2 = rx.0.to_radians();
    let lon2 = rx.1.to_radians();
    let dlat = lat2 - lat1;
    let dlon = lon2 - lon1;
    let a = (dlat * 0.5).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon * 0.5).sin().powi(2);
    let c = 2.0 * a.clamp(0.0, 1.0).sqrt().asin();
    let dist_km = 6371.0 * c;

    let y = dlon.sin() * lat2.cos();
    let x = lat1.cos() * lat2.sin() - lat1.sin() * lat2.cos() * dlon.cos();
    let brg = (y.atan2(x).to_degrees() + 360.0) % 360.0;
    (dist_km, brg)
}

/// Spherical linear interpolation along the great-circle path (`frac` in `0.0..=1.0`).
pub fn slerp_latlon(tx: (f64, f64), rx: (f64, f64), frac: f64) -> (f64, f64) {
    let f = frac.clamp(0.0, 1.0);
    let to_xyz = |(lat, lon): (f64, f64)| -> [f64; 3] {
        let la = lat.to_radians();
        let lo = lon.to_radians();
        [la.cos() * lo.cos(), la.cos() * lo.sin(), la.sin()]
    };
    let a = to_xyz(tx);
    let b = to_xyz(rx);
    let dot = (a[0] * b[0] + a[1] * b[1] + a[2] * b[2]).clamp(-1.0, 1.0);
    let omega = dot.acos();
    let p = if omega < 1e-6 {
        [
            a[0] * (1.0 - f) + b[0] * f,
            a[1] * (1.0 - f) + b[1] * f,
            a[2] * (1.0 - f) + b[2] * f,
        ]
    } else if (PI - omega).abs() < 1e-5 {
        // Antipodal / near-antipodal fallback: rotate in a great circle perpendicular to `a`.
        let ref_axis = if a[2].abs() < 0.9 {
            [0.0, 0.0, 1.0]
        } else {
            [1.0, 0.0, 0.0]
        };
        let ux = a[1] * ref_axis[2] - a[2] * ref_axis[1];
        let uy = a[2] * ref_axis[0] - a[0] * ref_axis[2];
        let uz = a[0] * ref_axis[1] - a[1] * ref_axis[0];
        let un = (ux * ux + uy * uy + uz * uz).sqrt().max(1e-12);
        let u = [ux / un, uy / un, uz / un];
        let ang = f * PI;
        let ca = ang.cos();
        let sa = ang.sin();
        [
            ca * a[0] + sa * u[0],
            ca * a[1] + sa * u[1],
            ca * a[2] + sa * u[2],
        ]
    } else {
        let s = omega.sin();
        let wa = ((1.0 - f) * omega).sin() / s;
        let wb = (f * omega).sin() / s;
        [
            wa * a[0] + wb * b[0],
            wa * a[1] + wb * b[1],
            wa * a[2] + wb * b[2],
        ]
    };
    let norm = (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt().max(1e-12);
    let lat = (p[2] / norm).clamp(-1.0, 1.0).asin().to_degrees();
    let lon = p[1].atan2(p[0]).to_degrees();
    (lat, lon)
}

/// Compute a destination `(lat, lon)` given start point, bearing (deg), and distance (km).
pub fn destination_latlon(start: (f64, f64), bearing_deg: f64, dist_km: f64) -> (f64, f64) {
    let lat1 = start.0.to_radians();
    let lon1 = start.1.to_radians();
    let brg = bearing_deg.to_radians();
    let ang = (dist_km / 6371.0).clamp(0.0, PI);
    let lat2 = (lat1.sin() * ang.cos() + lat1.cos() * ang.sin() * brg.cos())
        .clamp(-1.0, 1.0)
        .asin();
    let lon2 = lon1
        + (brg.sin() * ang.sin() * lat1.cos())
            .atan2(ang.cos() - lat1.sin() * lat2.sin());
    let mut lon_deg = lon2.to_degrees();
    while lon_deg > 180.0 {
        lon_deg -= 360.0;
    }
    while lon_deg < -180.0 {
        lon_deg += 360.0;
    }
    (lat2.to_degrees(), lon_deg)
}

/// Low-precision NOAA solar elevation angle in degrees (`-90..+90`) at `(lat, lon)` and `utc`.
pub fn solar_elevation_deg(lat_deg: f64, lon_deg: f64, utc: DateTime<Utc>) -> f64 {
    let doy = utc.ordinal() as f64;
    let utc_hours =
        (utc.hour() as f64) + (utc.minute() as f64) / 60.0 + (utc.second() as f64) / 3600.0;
    let gamma = 2.0 * PI / 365.25 * (doy - 1.0 + (utc_hours - 12.0) / 24.0);
    // Solar declination (radians)
    let decl = 0.006918
        - 0.399912 * gamma.cos()
        + 0.070257 * gamma.sin()
        - 0.006758 * (2.0 * gamma).cos()
        + 0.000907 * (2.0 * gamma).sin()
        - 0.002697 * (3.0 * gamma).cos()
        + 0.00148 * (3.0 * gamma).sin();
    // Equation of time (minutes)
    let eqtime = 229.18
        * (0.000075
            + 0.001868 * gamma.cos()
            - 0.032077 * gamma.sin()
            - 0.014615 * (2.0 * gamma).cos()
            - 0.040849 * (2.0 * gamma).sin());
    let tst_min = (utc_hours * 60.0 + eqtime + 4.0 * lon_deg).rem_euclid(1440.0);
    let ha_rad = ((tst_min / 4.0) - 180.0).to_radians();
    let lat_rad = lat_deg.to_radians();
    let sin_elev = (lat_rad.sin() * decl.sin() + lat_rad.cos() * decl.cos() * ha_rad.cos())
        .clamp(-1.0, 1.0);
    sin_elev.asin().to_degrees()
}

/// Analytical F2 critical frequency `foF2` (MHz) estimate for a single ionospheric control point.
pub fn estimate_fof2_mhz(
    lat_deg: f64,
    solar_elev_deg: f64,
    sfi: f64,
    kp: f64,
    season_cos_hemi: f64,
) -> f64 {
    let sfi_c = sfi.clamp(65.0, 260.0);
    let sun_factor = ((sfi_c - 50.0) / 100.0).max(0.15).powf(0.55);
    let cos_chi = solar_elev_deg.to_radians().sin().max(0.0);
    let lat_abs = lat_deg.abs().clamp(0.0, 90.0);
    // Equatorial anomaly peak near ~15 deg, polar drop above ~60 deg.
    let eq_anom = 1.0 + 0.16 * (-((lat_abs - 15.0) / 18.0).powi(2)).exp();
    let polar_drop = 1.0 - 0.22 * ((lat_abs - 55.0) / 35.0).clamp(0.0, 1.0);
    // Daytime winter anomaly (+8% in winter midday at mid-latitudes) & night maintenance in summer.
    let day_base = 3.2 + 5.6 * cos_chi.powf(0.45) * (1.0 - 0.08 * season_cos_hemi);
    // Post-sunset / night F2 decay (reaches ~2.6-4.2 MHz depending on SFI and summer night).
    let night_lift = if solar_elev_deg < 0.0 {
        let dark_frac = ((-solar_elev_deg) / 45.0).clamp(0.0, 1.0);
        -0.9 * dark_frac * (1.0 - 0.35 * season_cos_hemi)
    } else {
        0.0
    };
    let fof2 = ((day_base + night_lift) * sun_factor * eq_anom * polar_drop).max(1.8);
    // Geomagnetic storm depression (especially at mid/high latitudes when Kp >= 4).
    let storm_dep = 1.0
        - 0.055
            * (kp - 2.5).max(0.0)
            * (0.4 + 0.6 * ((lat_abs - 30.0) / 35.0).clamp(0.0, 1.0));
    (fof2 * storm_dep.clamp(0.45, 1.0)).clamp(1.6, 16.5)
}

/// M(3000)F2 obliquity factor mapping `foF2` to single-hop path MUF as a function of hop distance.
pub fn obliquity_m_factor(hop_km: f64) -> f64 {
    let d = hop_km.clamp(0.0, 4000.0);
    // Vertical incidence (NVIS, d=0): M=1.0; ~3000-3500 km F2 hop: M~3.05..3.35
    let h_f2 = 310.0; // nominal F2 peak height (km)
    let r_e = 6371.0;
    let half_ang = (d * 0.5) / r_e;
    let sin_i = (r_e * half_ang.sin())
        / (r_e * r_e + (r_e + h_f2).powi(2) - 2.0 * r_e * (r_e + h_f2) * half_ang.cos())
            .sqrt()
            .max(1.0);
    let sec_i = 1.0 / (1.0 - sin_i * sin_i).max(0.06).sqrt();
    // Empirical Martyn/Smith correction for curved ionosphere
    (1.0 + 0.88 * (sec_i - 1.0)).clamp(1.0, 3.45)
}

#[inline]
fn clean_f32(v: f64, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        (v as f32).clamp(lo, hi)
    } else {
        fallback
    }
}

/// Extract the exact 20-element physics feature vector for one `(tx, rx, utc, band_mhz, solar, pwr)` tuple.
pub fn extract_prop_features(
    tx: (f64, f64),
    rx: (f64, f64),
    utc: DateTime<Utc>,
    band_mhz: f64,
    solar: &SolarIndices,
    tx_pwr_dbm: f64,
) -> [f32; PROP_NUM_FEATURES] {
    let (dist_km, _brg) = great_circle_path(tx, rx);
    let n_hops = (dist_km / 3200.0).ceil().clamp(1.0, 8.0);
    let hop_km = dist_km / n_hops;

    let ctrl_fracs = [0.0, 0.25, 0.50, 0.75, 1.0];
    let mut ctrl_elevs = [0.0_f64; 5];
    let mut max_ctrl_abs_lat = 0.0_f64;
    let mut mid_lat = 0.0_f64;

    let doy = utc.ordinal() as f64;
    let nh_season = (2.0 * PI * (doy - 172.0) / 365.25).cos(); // +1 June solstice, -1 Dec solstice

    for (i, &frac) in ctrl_fracs.iter().enumerate() {
        let pt = slerp_latlon(tx, rx, frac);
        if i == 2 {
            mid_lat = pt.0;
        }
        max_ctrl_abs_lat = max_ctrl_abs_lat.max(pt.0.abs());
        ctrl_elevs[i] = solar_elevation_deg(pt.0, pt.1, utc);
    }

    let abs_mid_lat = mid_lat.abs();
    let season_cos = if mid_lat >= 0.0 {
        nh_season
    } else {
        -nh_season
    };
    let mid_solar_elev = ctrl_elevs[2];
    let min_solar_elev = ctrl_elevs.iter().copied().fold(90.0_f64, f64::min);
    let max_solar_elev = ctrl_elevs.iter().copied().fold(-90.0_f64, f64::max);
    let mean_daylight_cos = ctrl_elevs
        .iter()
        .map(|&e| e.to_radians().sin().max(0.0))
        .sum::<f64>()
        / 5.0;
    let min_abs_term = [ctrl_elevs[0].abs(), ctrl_elevs[2].abs(), ctrl_elevs[4].abs()]
        .into_iter()
        .fold(90.0_f64, f64::min);
    let greyline_prox = (-(min_abs_term / 8.0).powi(2)).exp();

    let sfi = (solar.sfi as f64).clamp(65.0, 260.0);
    let kp = (solar.kp as f64).clamp(0.0, 9.0);

    // Control-point bottleneck MUF: lowest hop MUF along interior reflection points (25%, 50%, 75%)
    let m_fac = obliquity_m_factor(hop_km);
    let mut est_muf_mhz = f64::INFINITY;
    for &idx in &[1usize, 2, 3] {
        let pt = slerp_latlon(tx, rx, ctrl_fracs[idx]);
        let hemi_s = if pt.0 >= 0.0 { nh_season } else { -nh_season };
        let fof2 = estimate_fof2_mhz(pt.0, ctrl_elevs[idx], sfi, kp, hemi_s);
        est_muf_mhz = est_muf_mhz.min(fof2 * m_fac);
    }
    if !est_muf_mhz.is_finite() {
        est_muf_mhz = 10.0;
    }

    let freq_to_muf_ratio = band_mhz / est_muf_mhz.max(1.5);
    // D-layer absorption (dB): peaks at low bands in daylight and scales with hop count + SFI.
    let d_layer_abs_db = (1.0 + 0.004 * sfi)
        * mean_daylight_cos.powf(0.8)
        * (38.0 * n_hops)
        / (band_mhz + 1.4).powi(2);
    // Auroral oval / polar cap absorption penalty when path crosses > 52 deg latitude under Kp >= 2.
    let auroral_lat = ((max_ctrl_abs_lat - 50.0) / 20.0).clamp(0.0, 1.5);
    let auroral_penalty = auroral_lat * (kp - 1.5).max(0.0).powf(1.35) * (12.0 / (band_mhz + 3.0));

    [
        clean_f32(band_mhz, 1.8, 54.0, 14.0),
        clean_f32(band_mhz.max(1.0).log2(), 0.5, 6.0, 3.8),
        clean_f32(dist_km, 0.0, 20015.0, 1000.0),
        clean_f32(dist_km.max(10.0).log10(), 1.0, 4.35, 3.0),
        clean_f32(n_hops, 1.0, 8.0, 1.0),
        clean_f32(abs_mid_lat, 0.0, 90.0, 40.0),
        clean_f32(max_ctrl_abs_lat, 0.0, 90.0, 40.0),
        clean_f32(mid_solar_elev, -90.0, 90.0, 0.0),
        clean_f32(min_solar_elev, -90.0, 90.0, 0.0),
        clean_f32(max_solar_elev, -90.0, 90.0, 0.0),
        clean_f32(mean_daylight_cos, 0.0, 1.0, 0.0),
        clean_f32(greyline_prox, 0.0, 1.0, 0.0),
        clean_f32(season_cos, -1.0, 1.0, 0.0),
        clean_f32(sfi, 60.0, 280.0, 145.0),
        clean_f32(kp, 0.0, 9.0, 2.0),
        clean_f32(tx_pwr_dbm, 20.0, 60.0, 40.0),
        clean_f32(est_muf_mhz, 2.0, 65.0, 14.0),
        clean_f32(freq_to_muf_ratio, 0.05, 4.0, 1.0),
        clean_f32(d_layer_abs_db, 0.0, 80.0, 0.0),
        clean_f32(auroral_penalty, 0.0, 30.0, 0.0),
    ]
}

/// Simple rule-of-thumb heuristic baseline (used in `ohf-prop-bench` to measure ML uplift).
pub fn heuristic_band_score(
    tx: (f64, f64),
    rx: (f64, f64),
    utc: DateTime<Utc>,
    band_mhz: f64,
) -> (f32, f32) {
    let (dist_km, _) = great_circle_path(tx, rx);
    let mid = slerp_latlon(tx, rx, 0.5);
    let elev = solar_elevation_deg(mid.0, mid.1, utc);
    let is_day = elev > 0.0;
    // Naive amateur rule of thumb: high bands by day / DX, low bands by night / short hop.
    let ideal_mhz = match (is_day, dist_km) {
        (true, d) if d < 500.0 => 7.1,
        (true, d) if d < 1800.0 => 14.1,
        (true, _) => 18.1,
        (false, d) if d < 600.0 => 3.6,
        (false, d) if d < 2500.0 => 7.1,
        (false, _) => 10.1,
    };
    let octaves = (band_mhz / ideal_mhz).log2().abs();
    let est_snr = (10.0 - 9.5 * octaves - (dist_km / 6000.0) * 3.0).clamp(-26.0, 22.0);
    let p_open = (1.0 / (1.0 + (-((est_snr + 6.0) / 4.5)).exp())).clamp(0.01, 0.99);
    (p_open as f32, est_snr as f32)
}

/// Normalized live spot observation extracted from `HeardEntry` or `OhfdRxRecord`.
#[derive(Debug, Clone)]
pub struct SpotObservation {
    pub band: String,
    pub callsign: String,
    pub grid: Option<String>,
    pub snr_2500_db: f32,
    pub age_min: f32,
    pub is_ohfd: bool,
}

/// Bandwidth offset converting 400 Hz narrow-gear in-band SNR (`G0`/`N1`/`N2`/`N3`) to 2500 Hz
/// reference bandwidth (`10*log10(2500/400) ≈ 7.8 dB`, matching `ohf-l2` and `pskreporter.rs`).
pub const NARROW_SNR_OFFSET_DB: f32 = 7.8;

fn is_narrow_gear_name(gear: &str) -> bool {
    matches!(
        gear.trim().to_ascii_uppercase().as_str(),
        "G0" | "N0" | "N1" | "N1H" | "N2" | "N2H" | "N3" | "N4" | "N5"
    )
}

/// Collect recent (`<= 45 min`) live spot observations from `AppState.heard` and `ohfd_rx_log`.
///
/// Normalizes narrow-gear (`G0`/`N1`/`N2`/`N3`) in-band SNR to 2500 Hz reference bandwidth,
/// drops non-finite SNRs and timestamps >5 min in the future, and deduplicates by `(band, callsign)`
/// keeping the freshest valid observation per station per band.
pub fn collect_live_spots(
    heard: &BTreeMap<String, HeardEntry>,
    ohfd_log: &VecDeque<OhfdRxRecord>,
    now: DateTime<Utc>,
) -> Vec<SpotObservation> {
    let mut dedup: BTreeMap<(String, String), SpotObservation> = BTreeMap::new();
    let mut insert_spot = |obs: SpotObservation| {
        let key = (obs.band.clone(), obs.callsign.clone());
        match dedup.get(&key) {
            Some(prev) if prev.age_min <= obs.age_min => {}
            _ => {
                dedup.insert(key, obs);
            }
        }
    };

    for entry in heard.values() {
        let Some(hz) = entry.rf_freq_hz else {
            continue;
        };
        let band = freq_to_band(hz);
        if band.is_empty() || !entry.snr_db.is_finite() {
            continue;
        }
        let delta_sec = (now - entry.last_seen).num_seconds();
        if !(-300..=2700).contains(&delta_sec) {
            continue;
        }
        let age_min = (delta_sec.max(0) as f32) / 60.0;
        let snr_2500_db = if is_narrow_gear_name(&entry.gear) {
            entry.snr_db - NARROW_SNR_OFFSET_DB
        } else {
            entry.snr_db
        }
        .clamp(-30.0, 35.0);
        insert_spot(SpotObservation {
            band: band.to_owned(),
            callsign: entry.callsign.trim().to_ascii_uppercase(),
            grid: normalize_grid(&entry.grid),
            snr_2500_db,
            age_min,
            is_ohfd: false,
        });
    }
    for rec in ohfd_log {
        let Some(hz) = rec.rf_freq_hz else {
            continue;
        };
        let band = freq_to_band(hz);
        if band.is_empty() || !rec.snr_2500_db.is_finite() {
            continue;
        }
        let Ok(ts) = DateTime::parse_from_rfc3339(&rec.ts_utc) else {
            continue;
        };
        let delta_sec = (now - ts.with_timezone(&Utc)).num_seconds();
        if !(-300..=2700).contains(&delta_sec) {
            continue;
        }
        let age_min = (delta_sec.max(0) as f32) / 60.0;
        insert_spot(SpotObservation {
            band: band.to_owned(),
            callsign: rec.full_callsign.trim().to_ascii_uppercase(),
            grid: rec.grid.as_deref().and_then(normalize_grid),
            snr_2500_db: rec.snr_2500_db.clamp(-30.0, 35.0),
            age_min,
            is_ohfd: true,
        });
    }
    dedup.into_values().collect()
}

/// Resolved target description for an advisor query.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedTarget {
    pub label: String,
    pub callsign: Option<String>,
    pub grid: Option<String>,
    pub latlon: (f64, f64),
    pub distance_km: f64,
    pub bearing_deg: f64,
}

/// Resolve an operator query (`"W7AW"`, `"EM12"`, `"EM12ab"`, `"local"`, `"regional"`, `"dx"`, or blank)
/// into a concrete geographic target using the operator's own grid and heard/OHFD station tables.
pub fn resolve_target(
    query: &str,
    my_grid: &str,
    heard: &BTreeMap<String, HeardEntry>,
    ohfd_log: &VecDeque<OhfdRxRecord>,
) -> Result<ResolvedTarget, String> {
    let my_ll = maidenhead_to_latlon(my_grid).ok_or_else(|| {
        format!(
            "Set your station Maidenhead Grid in Setup (Step 1) first (got {:?})",
            my_grid.trim()
        )
    })?;
    let q = query.trim();
    let q_low = q.to_ascii_lowercase();

    // Presets when operator asks for a general distance class or leaves target blank
    if q.is_empty() || matches!(q_low.as_str(), "regional" | "mid" | "medium") {
        let dest = destination_latlon(my_ll, 90.0, 900.0);
        let (d, b) = great_circle_path(my_ll, dest);
        return Ok(ResolvedTarget {
            label: "Regional (~900 km E)".into(),
            callsign: None,
            grid: None,
            latlon: dest,
            distance_km: d,
            bearing_deg: b,
        });
    }
    if matches!(q_low.as_str(), "local" | "nvis") {
        let dest = destination_latlon(my_ll, 90.0, 250.0);
        let (d, b) = great_circle_path(my_ll, dest);
        return Ok(ResolvedTarget {
            label: "Local / NVIS (~250 km)".into(),
            callsign: None,
            grid: None,
            latlon: dest,
            distance_km: d,
            bearing_deg: b,
        });
    }
    if q_low == "dx" {
        let dest = destination_latlon(my_ll, 60.0, 4500.0);
        let (d, b) = great_circle_path(my_ll, dest);
        return Ok(ResolvedTarget {
            label: "DX (~4500 km ENE)".into(),
            callsign: None,
            grid: None,
            latlon: dest,
            distance_km: d,
            bearing_deg: b,
        });
    }

    // Direct Maidenhead grid locator
    if let Some(norm_grid) = normalize_grid(q) {
        let ll = maidenhead_to_latlon(&norm_grid).unwrap();
        let (d, b) = great_circle_path(my_ll, ll);
        return Ok(ResolvedTarget {
            label: norm_grid.clone(),
            callsign: None,
            grid: Some(norm_grid),
            latlon: ll,
            distance_km: d,
            bearing_deg: b,
        });
    }

    // Look up a callsign in HeardEntry or OhfdRxRecord
    let q_up = q.to_ascii_uppercase();
    if let Some(h) = heard.get(&q_up) {
        if let Some(norm_grid) = normalize_grid(&h.grid) {
            let ll = maidenhead_to_latlon(&norm_grid).unwrap();
            let (d, b) = great_circle_path(my_ll, ll);
            return Ok(ResolvedTarget {
                label: format!("{q_up} ({norm_grid})"),
                callsign: Some(q_up),
                grid: Some(norm_grid),
                latlon: ll,
                distance_km: d,
                bearing_deg: b,
            });
        }
    }
    for rec in ohfd_log.iter().rev() {
        if rec.full_callsign.eq_ignore_ascii_case(&q_up) {
            if let Some(norm_grid) = rec.grid.as_deref().and_then(normalize_grid) {
                let ll = maidenhead_to_latlon(&norm_grid).unwrap();
                let (d, b) = great_circle_path(my_ll, ll);
                return Ok(ResolvedTarget {
                    label: format!("{q_up} ({norm_grid})"),
                    callsign: Some(q_up),
                    grid: Some(norm_grid),
                    latlon: ll,
                    distance_km: d,
                    bearing_deg: b,
                });
            }
        }
    }

    Err(format!(
        "Could not resolve {q:?}: enter a 4/6-char Maidenhead grid (e.g. EM12, CN85kc), a recently heard callsign with grid, or local/regional/dx."
    ))
}

/// Evidence backing one band's recommendation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BandEvidence {
    LiveTarget { age_min: u32 },
    LiveCorridor { spots: usize },
    BandActive { spots: usize },
    PhysicsMl,
}

impl BandEvidence {
    pub fn badge(&self) -> String {
        match self {
            Self::LiveTarget { age_min } => format!("Live target ({age_min}m)"),
            Self::LiveCorridor { spots } => format!("Corridor ({spots})"),
            Self::BandActive { spots } => format!("Band active ({spots})"),
            Self::PhysicsMl => "Physics+ML".into(),
        }
    }
}

/// Advisory recommendation for one authorized band in the active bandplan profile.
#[derive(Debug, Clone)]
pub struct BandAdvice {
    pub band: String,
    pub band_mhz: f64,
    pub dial_hz: f64,
    pub preset_label: String,
    pub calling_mode: CallingMode,
    pub open_prob: f32,
    pub expected_snr_db: f32,
    pub rec_mode_gear: String,
    pub evidence: BandEvidence,
    pub rationale: String,
    pub score: f32,
}

/// Full advisory report returned for an operator query.
#[derive(Debug, Clone)]
pub struct BandAdvisorReport {
    pub generated_utc: DateTime<Utc>,
    pub model_version: &'static str,
    pub profile_id: String,
    pub my_grid: String,
    pub target: ResolvedTarget,
    pub solar: SolarIndices,
    pub bands: Vec<BandAdvice>,
}

fn angular_diff_deg(a: f64, b: f64) -> f64 {
    let d = (a - b).abs() % 360.0;
    if d > 180.0 {
        360.0 - d
    } else {
        d
    }
}

fn recommend_mode_and_gear(
    expected_snr_db: f32,
    open_prob: f32,
    wide_allowed: bool,
    narrow_locked: bool,
) -> (String, CallingMode) {
    let use_wide = wide_allowed && !narrow_locked;
    if expected_snr_db >= 9.0 && open_prob >= 0.45 && use_wide {
        ("Wide G4-G7".into(), CallingMode::Wide)
    } else if expected_snr_db >= 1.0 && open_prob >= 0.35 && use_wide {
        ("Wide G1-G3".into(), CallingMode::Wide)
    } else if expected_snr_db >= -6.0 && open_prob >= 0.25 {
        if use_wide && expected_snr_db >= -2.0 {
            ("Wide G0-G1".into(), CallingMode::Wide)
        } else {
            ("Narrow N1-N3 / G0".into(), CallingMode::Narrow)
        }
    } else if expected_snr_db >= -23.0 {
        ("OHFD30/60/120".into(), CallingMode::Narrow)
    } else {
        (
            "Closed / Unlikely".into(),
            if use_wide {
                CallingMode::Wide
            } else {
                CallingMode::Narrow
            },
        )
    }
}

fn build_rationale(feats: &[f32; PROP_NUM_FEATURES], evidence: &BandEvidence) -> String {
    let ratio = feats[17]; // freq_to_muf_ratio
    let d_abs = feats[18]; // d_layer_abs_db
    let grey = feats[11]; // greyline_prox
    let auroral = feats[19]; // auroral_penalty
    let dist = feats[2];

    let mut parts = Vec::new();
    match evidence {
        BandEvidence::LiveTarget { age_min } => {
            parts.push(format!("Heard target {age_min}m ago"));
        }
        BandEvidence::LiveCorridor { spots } => {
            parts.push(format!("{spots} live corridor spot(s)"));
        }
        BandEvidence::BandActive { spots } => {
            parts.push(format!("{spots} live spot(s) on band"));
        }
        BandEvidence::PhysicsMl => {}
    }

    if ratio > 1.15 {
        parts.push(format!("Above MUF ({ratio:.2}x)"));
    } else if (0.60..=0.95).contains(&ratio) && d_abs < 8.0 {
        parts.push(format!("Near F2 peak ({ratio:.2}x MUF)"));
    } else if d_abs >= 14.0 {
        parts.push(format!("Daytime D-layer abs ({d_abs:.0} dB)"));
    } else if dist < 450.0 && feats[0] <= 8.0 {
        parts.push("Good NVIS geometry".into());
    } else {
        parts.push(format!("{ratio:.2}x MUF"));
    }

    if grey >= 0.45 {
        parts.push("grey-line boost".into());
    }
    if auroral >= 4.0 {
        parts.push("polar Kp drag".into());
    }
    parts.join("; ")
}

/// Evaluate every authorized HF/6m band in `profile` and return a ranked [`BandAdvisorReport`].
#[allow(clippy::too_many_arguments)]
pub fn advise_bands(
    profile: &BandplanProfile,
    my_grid: &str,
    target: ResolvedTarget,
    utc: DateTime<Utc>,
    solar: &SolarIndices,
    tx_pwr_dbm: f64,
    narrow_locked: bool,
    live_spots: &[SpotObservation],
) -> BandAdvisorReport {
    let Some(my_ll) = maidenhead_to_latlon(my_grid) else {
        return BandAdvisorReport {
            generated_utc: utc,
            my_grid: my_grid.to_owned(),
            target,
            profile_id: profile.id.clone(),
            solar: solar.clone(),
            model_version: PROP_MODEL_VERSION,
            bands: Vec::new(),
        };
    };
    let mut advice = Vec::new();

    for bdef in &profile.bands {
        if bdef.calling.is_empty() {
            continue;
        }
        // Skip VHF/UHF above 6m (above 54 MHz)
        let rep_hz = bdef.calling[0].dial_hz as f64;
        let band_mhz = rep_hz / 1e6;
        if !(1.7..=54.5).contains(&band_mhz) {
            continue;
        }

        let wide_preset = bdef
            .calling
            .iter()
            .find(|c| c.mode == CallingMode::Wide);
        let narrow_preset = bdef
            .calling
            .iter()
            .find(|c| c.mode == CallingMode::Narrow);
        let wide_allowed = wide_preset.is_some();

        let feats = extract_prop_features(my_ll, target.latlon, utc, band_mhz, solar, tx_pwr_dbm);
        let mut open_prob = PROP_OPEN_MODEL.predict_proba(&feats);
        let mut expected_snr_db = PROP_SNR_MODEL.predict_snr_db(&feats);

        // Bayesian fusion with live local heard / OHFD spots on this band
        let mut target_best: Option<(f32, f32, u32)> = None; // (weight, snr, age_min)
        let mut corridor_w_sum = 0.0_f32;
        let mut corridor_snr_sum = 0.0_f32;
        let mut corridor_cnt = 0usize;
        let mut band_open_cnt = 0usize;
        let mut band_open_w_sum = 0.0_f32;
        let mut band_open_snr_sum = 0.0_f32;

        let target_grid4 = target
            .grid
            .as_deref()
            .filter(|g| g.len() >= 4)
            .map(|g| &g[..4]);

        for sp in live_spots.iter().filter(|s| s.band.eq_ignore_ascii_case(&bdef.band)) {
            if !sp.snr_2500_db.is_finite() || !sp.age_min.is_finite() || sp.age_min < 0.0 {
                continue;
            }
            let obs_snr_c = sp.snr_2500_db.clamp(-30.0, 35.0);
            let recency = (-sp.age_min / 20.0).exp().clamp(0.05, 1.0);
            if obs_snr_c >= -6.0 {
                band_open_cnt += 1;
                band_open_w_sum += recency;
                band_open_snr_sum += recency * obs_snr_c;
            }
            let is_call_match = target
                .callsign
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(&sp.callsign));
            // Only treat a 4-char grid match as LiveTarget on pure grid queries; on a callsign
            // query, another station in the same 4-char grid falls through to LiveCorridor.
            let is_grid4_match = target.callsign.is_none()
                && target_grid4.is_some_and(|tg| {
                    sp.grid
                        .as_deref()
                        .filter(|sg| sg.len() >= 4)
                        .is_some_and(|sg| sg[..4].eq_ignore_ascii_case(tg))
                });
            if is_call_match || is_grid4_match {
                let w = 0.85 * recency;
                let age_u = sp.age_min.round() as u32;
                if target_best.is_none_or(|(bw, _, _)| w > bw) {
                    target_best = Some((w, obs_snr_c, age_u));
                }
                continue;
            }
            if let Some(sg) = sp.grid.as_deref().and_then(maidenhead_to_latlon) {
                let (d_sp, brg_sp) = great_circle_path(my_ll, sg);
                let brg_ok = target.distance_km < 300.0
                    || angular_diff_deg(brg_sp, target.bearing_deg) <= 35.0;
                let dist_ratio = (d_sp.max(50.0)) / target.distance_km.max(50.0);
                if brg_ok && (0.45..=2.0).contains(&dist_ratio) {
                    corridor_w_sum += recency;
                    corridor_snr_sum += recency * obs_snr_c;
                    corridor_cnt += 1;
                }
            }
        }

        let evidence = if let Some((w, obs_snr, age_min)) = target_best {
            expected_snr_db = (1.0 - w) * expected_snr_db + w * obs_snr;
            let obs_open = if obs_snr >= -6.0 { 0.96 } else { 0.35 };
            open_prob = ((1.0 - w) * open_prob + w * obs_open).clamp(0.0, 0.99);
            BandEvidence::LiveTarget { age_min }
        } else if corridor_cnt > 0 && corridor_w_sum > 0.0 {
            let mean_snr = corridor_snr_sum / corridor_w_sum;
            let w = (0.25 + 0.15 * corridor_w_sum).min(0.58);
            expected_snr_db = (1.0 - w) * expected_snr_db + w * mean_snr;
            let obs_open = if mean_snr >= -6.0 { 0.90 } else { 0.35 };
            open_prob = ((1.0 - w) * open_prob + w * obs_open).clamp(0.0, 0.99);
            BandEvidence::LiveCorridor {
                spots: corridor_cnt,
            }
        } else if band_open_cnt > 0 && band_open_w_sum > 0.0 {
            let mean_active_snr = band_open_snr_sum / band_open_w_sum;
            // Conservative SNR-aware ceiling (0.60 at -6 dB up to 0.88 at >= +8 dB):
            // lifts pessimistic physics predictions without inflating already-open bands
            // or promoting sub-threshold (-18 dB) gridless scrapes.
            let active_target_p = (0.60 + 0.02 * (mean_active_snr + 6.0).max(0.0)).clamp(0.60, 0.88);
            if open_prob < active_target_p {
                let w = (0.10 + 0.06 * band_open_w_sum).min(0.28);
                open_prob = ((1.0 - w) * open_prob + w * active_target_p).clamp(0.0, 0.99);
            }
            BandEvidence::BandActive {
                spots: band_open_cnt,
            }
        } else {
            BandEvidence::PhysicsMl
        };

        let (rec_mode_gear, rec_calling_mode) =
            recommend_mode_and_gear(expected_snr_db, open_prob, wide_allowed, narrow_locked);
        let effective_calling_mode = if narrow_locked {
            CallingMode::Narrow
        } else {
            rec_calling_mode
        };
        let chosen = match effective_calling_mode {
            CallingMode::Wide => wide_preset.or(narrow_preset).unwrap(),
            CallingMode::Narrow => narrow_preset.or(wide_preset).unwrap(),
        };
        let live_bonus = match evidence {
            BandEvidence::LiveTarget { .. } if expected_snr_db >= -6.0 => 6.0,
            BandEvidence::LiveCorridor { .. } if expected_snr_db >= -6.0 => 3.0,
            BandEvidence::BandActive { .. } => 0.4,
            _ => 0.0,
        };
        let wide_bonus = if effective_calling_mode == CallingMode::Wide && expected_snr_db >= 2.0 {
            1.5
        } else {
            0.0
        };
        let score = 40.0 * open_prob + expected_snr_db + live_bonus + wide_bonus;
        let rationale = build_rationale(&feats, &evidence);

        advice.push(BandAdvice {
            band: bdef.band.clone(),
            band_mhz: (chosen.dial_hz as f64) / 1e6,
            dial_hz: chosen.dial_hz as f64,
            preset_label: chosen.label.clone(),
            calling_mode: effective_calling_mode,
            open_prob,
            expected_snr_db,
            rec_mode_gear,
            evidence,
            rationale,
            score,
        });
    }

    advice.sort_by(|a, b| b.score.total_cmp(&a.score));

    BandAdvisorReport {
        generated_utc: utc,
        model_version: PROP_MODEL_VERSION,
        profile_id: profile.id.clone(),
        my_grid: normalize_grid(my_grid).unwrap_or_else(|| my_grid.trim().to_owned()),
        target,
        solar: solar.clone(),
        bands: advice,
    }
}

/// Format a compact multi-line plain-text summary (used by TUI `/advise` and diagnostics).
pub fn format_advisor_report_lines(rep: &BandAdvisorReport, max_rows: usize) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "Band Advisor ({}, profile={}) | {} -> {} ({:.0} km, {:.0} deg) | SFI {:.0} Kp {:.1} [{}]",
        rep.model_version,
        rep.profile_id,
        rep.my_grid,
        rep.target.label,
        rep.target.distance_km,
        rep.target.bearing_deg,
        rep.solar.sfi,
        rep.solar.kp,
        rep.solar.source.label(),
    ));
    for (i, b) in rep.bands.iter().take(max_rows.max(1)).enumerate() {
        lines.push(format!(
            "  {}. {:<4} {:>7.4} MHz | Open {:>3.0}% | SNR {:>+5.1} dB | {:<17} | {:<16} | {}",
            i + 1,
            b.band,
            b.dial_hz / 1e6,
            b.open_prob * 100.0,
            b.expected_snr_db,
            b.rec_mode_gear,
            b.evidence.badge(),
            b.rationale,
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn maidenhead_and_great_circle_geometry_are_accurate() {
        let cn85 = maidenhead_to_latlon("CN85kc").expect("CN85kc");
        assert!((cn85.0 - 45.104).abs() < 0.05, "lat={}", cn85.0);
        assert!((cn85.1 - (-123.125)).abs() < 0.05, "lon={}", cn85.1);

        let fn31 = maidenhead_to_latlon("FN31").expect("FN31");
        let (dist_km, brg) = great_circle_path(cn85, fn31);
        assert!((3800.0..=4200.0).contains(&dist_km), "dist={dist_km}");
        assert!((65.0..=95.0).contains(&brg), "brg={brg}");

        assert!(maidenhead_to_latlon("ZZ99").is_none());
        assert!(maidenhead_to_latlon("CN8").is_none());
    }

    #[test]
    fn noaa_solar_parsers_handle_real_shapes_and_reject_garbage() {
        let f107 = br#"[
            {"time_tag":"2026-12-19T20:00:00","flux":162.4},
            {"time_tag":"2026-12-20T20:00:00","flux":171.2}
        ]"#;
        assert!((parse_noaa_f107_json(f107).unwrap() - 171.2).abs() < 1e-3);

        let kp_legacy = br#"[
            ["time_tag","Kp","a_running","station_count"],
            ["2026-12-20 18:00:00.000","2.33","9","8"],
            ["2026-12-20 21:00:00.000","3.67","22","8"]
        ]"#;
        let (k, a) = parse_noaa_kp_json(kp_legacy).unwrap();
        assert!((k - 3.67).abs() < 1e-2);
        assert_eq!(a, 22);

        // Current SCN 26-21 NOAA SWPC object-array schema (out-of-order time_tag check)
        let kp_obj = br#"[
            {"time_tag":"2026-12-20T21:00:00","Kp":4.33,"a_running":32,"station_count":8},
            {"time_tag":"2026-12-20T18:00:00","Kp":2.00,"a_running":7,"station_count":8}
        ]"#;
        let (k2, a2) = parse_noaa_kp_json(kp_obj).unwrap();
        assert!((k2 - 4.33).abs() < 1e-2);
        assert_eq!(a2, 32);

        assert!(parse_noaa_f107_json(b"{}").is_err());
        assert!(parse_noaa_kp_json(b"[]").is_err());
    }

    #[test]
    fn slerp_latlon_handles_antipodal_paths_without_cancellation() {
        // Exact antipodal 4-char Maidenhead pair: CN85 (45.5, -123.0) <-> LE84 (-45.5, +57.0).
        let tx = maidenhead_to_latlon("CN85").unwrap();
        let rx = maidenhead_to_latlon("LE84").unwrap();
        for frac in [0.25, 0.5, 0.75] {
            let pt = slerp_latlon(tx, rx, frac);
            assert!(pt.0.is_finite() && pt.1.is_finite());
            let (d_tx, _) = great_circle_path(tx, pt);
            let (d_rx, _) = great_circle_path(rx, pt);
            let exp_tx = frac * 20_015.0;
            let exp_rx = (1.0 - frac) * 20_015.0;
            assert!((d_tx - exp_tx).abs() < 50.0, "frac={frac} d_tx={d_tx}");
            assert!((d_rx - exp_rx).abs() < 50.0, "frac={frac} d_rx={d_rx}");
        }
    }

    #[test]
    fn collect_live_spots_normalizes_narrow_snr_dedups_and_rejects_nan_and_future() {
        let now = Utc.with_ymd_and_hms(2026, 12, 20, 20, 0, 0).unwrap();
        let mut heard = BTreeMap::new();
        heard.insert(
            "W7NAR".into(),
            HeardEntry {
                callsign: "W7NAR".into(),
                last_seen: now - chrono::Duration::minutes(3),
                snr_db: 0.0, // 0 dB in 400 Hz -> -7.8 dB in 2500 Hz
                evm_db: -5.0,
                carrier_hz: 1500.0,
                rf_freq_hz: Some(10_130_000.0),
                gear: "G0".into(),
                grid: "EM12".into(),
                caps: vec![],
                last_kind: "BEACON".into(),
                rx_count: 1,
            },
        );
        heard.insert(
            "W7BAD".into(),
            HeardEntry {
                callsign: "W7BAD".into(),
                last_seen: now - chrono::Duration::minutes(1),
                snr_db: f32::NAN,
                evm_db: -5.0,
                carrier_hz: 1500.0,
                rf_freq_hz: Some(14_115_000.0),
                gear: "G2".into(),
                grid: "EM12".into(),
                caps: vec![],
                last_kind: "DATA".into(),
                rx_count: 1,
            },
        );
        heard.insert(
            "W7FUT".into(),
            HeardEntry {
                callsign: "W7FUT".into(),
                last_seen: now + chrono::Duration::minutes(15),
                snr_db: 12.0,
                evm_db: -12.0,
                carrier_hz: 1500.0,
                rf_freq_hz: Some(14_115_000.0),
                gear: "G4".into(),
                grid: "EM12".into(),
                caps: vec![],
                last_kind: "DATA".into(),
                rx_count: 1,
            },
        );
        let mut ohfd = VecDeque::new();
        for (mins_ago, snr) in [(10, -16.0_f32), (2, -12.5_f32)] {
            ohfd.push_back(OhfdRxRecord {
                ts_utc: (now - chrono::Duration::minutes(mins_ago)).to_rfc3339(),
                tier: "OHFD30".into(),
                full_callsign: "K7DUP".into(),
                grid: Some("EM12ab".into()),
                power_dbm: Some(30),
                seq: 1,
                schema: 0,
                payload: serde_json::json!({}),
                carrier_hz: 2600.0,
                rf_freq_hz: Some(14_115_000.0),
                snr_2500_db: snr,
                drift_hz_per_min: 0.0,
                decoder_stage: "ldpc".into(),
                raw_hex: String::new(),
            });
        }
        let spots = collect_live_spots(&heard, &ohfd, now);
        assert_eq!(spots.len(), 2, "expected W7NAR + 1 deduped K7DUP, got {spots:?}");
        let nar = spots.iter().find(|s| s.callsign == "W7NAR").unwrap();
        assert!((nar.snr_2500_db - (-NARROW_SNR_OFFSET_DB)).abs() < 1e-3);
        let dup = spots.iter().find(|s| s.callsign == "K7DUP").unwrap();
        assert!((dup.snr_2500_db - (-12.5)).abs() < 1e-3, "must keep freshest decode");
    }

    #[test]
    fn advise_bands_respects_us_60m_narrow_mode_and_clamps_non_finite_spots() {
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc");
        let utc = Utc.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let heard = BTreeMap::new();
        let ohfd = VecDeque::new();
        let target = resolve_target("EM12", "CN85kc", &heard, &ohfd).unwrap();

        let bad_spots = vec![SpotObservation {
            band: "160m".into(),
            callsign: "N0NAN".into(),
            grid: Some("EM12".into()),
            snr_2500_db: f32::NAN,
            age_min: 1.0,
            is_ohfd: false,
        }];
        let rep = advise_bands(&profile, "CN85kc", target, utc, &solar, 40.0, true, &bad_spots);
        for b in &rep.bands {
            assert!(b.score.is_finite() && b.expected_snr_db.is_finite());
            assert_eq!(
                b.calling_mode,
                CallingMode::Narrow,
                "band {} must respect narrow_locked=true even when presets are wide-only",
                b.band
            );
        }
        assert_ne!(
            rep.bands[0].band, "160m",
            "NaN spot on 160m must never poison ranking to #1"
        );
    }

    #[test]
    fn malformed_prop_gbdt_never_panics_and_produces_finite_outputs() {
        static BAD_TREES: &[(u32, u16)] = &[(0, 8), (u32::MAX, 2)];
        static BAD_NODES: &[PropGbdtNode] = &[
            PropGbdtNode {
                feature: 99,
                left: 1,
                right: 1,
                value: 0.0,
            },
            PropGbdtNode {
                feature: 0xFF,
                left: 0,
                right: 0,
                value: f32::NAN,
            },
        ];
        let bad = PropGbdtModel {
            base_score: f32::NAN,
            trees: BAD_TREES,
            nodes: BAD_NODES,
        };
        let feats = [0.0f32; PROP_NUM_FEATURES];
        let p = bad.predict_proba(&feats);
        let snr = bad.predict_snr_db(&feats);
        assert!(p.is_finite() && (0.0..=1.0).contains(&p));
        assert!(snr.is_finite() && (-35.0..=35.0).contains(&snr));
    }

    #[test]
    fn callsign_query_does_not_promote_other_station_in_same_grid_to_live_target() {
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc");
        let utc = Utc.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let mut heard = BTreeMap::new();
        heard.insert(
            "W7AW".to_owned(),
            HeardEntry {
                callsign: "W7AW".into(),
                last_seen: utc - chrono::Duration::hours(2),
                snr_db: 5.0,
                evm_db: -10.0,
                carrier_hz: 1500.0,
                rf_freq_hz: Some(14_105_000.0),
                gear: "G4".into(),
                grid: "EM12".into(),
                caps: vec![],
                last_kind: "DATA".into(),
                rx_count: 1,
            },
        );
        let ohfd = VecDeque::new();
        let target = resolve_target("W7AW", "CN85kc", &heard, &ohfd).unwrap();
        assert_eq!(target.callsign.as_deref(), Some("W7AW"));
        assert_eq!(target.grid.as_deref(), Some("EM12"));

        // Different station in the same 4-char grid must fuse as LiveCorridor, NOT LiveTarget.
        let other_spot = vec![SpotObservation {
            band: "17m".into(),
            callsign: "K7NEAR".into(),
            grid: Some("EM12ab".into()),
            snr_2500_db: 18.0,
            age_min: 2.0,
            is_ohfd: false,
        }];
        let rep = advise_bands(
            &profile,
            "CN85kc",
            target.clone(),
            utc,
            &solar,
            40.0,
            false,
            &other_spot,
        );
        let b17 = rep.bands.iter().find(|b| b.band == "17m").expect("17m");
        assert!(
            matches!(b17.evidence, BandEvidence::LiveCorridor { spots: 1 }),
            "expected LiveCorridor for neighbor K7NEAR in EM12, got {:?}",
            b17.evidence
        );
        assert!(
            !b17.rationale.contains("Heard target"),
            "neighbor spot must not claim Heard target: {}",
            b17.rationale
        );

        // Exact callsign match MUST still fuse as LiveTarget.
        let exact_spot = vec![SpotObservation {
            band: "17m".into(),
            callsign: "W7AW".into(),
            grid: Some("EM12ab".into()),
            snr_2500_db: 18.0,
            age_min: 2.0,
            is_ohfd: false,
        }];
        let rep2 = advise_bands(
            &profile,
            "CN85kc",
            target,
            utc,
            &solar,
            40.0,
            false,
            &exact_spot,
        );
        let b17_2 = rep2.bands.iter().find(|b| b.band == "17m").expect("17m");
        assert!(matches!(b17_2.evidence, BandEvidence::LiveTarget { .. }));
    }

    #[test]
    fn weak_gridless_spot_does_not_boost_band_active_or_rank() {
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc");
        let utc = Utc.with_ymd_and_hms(2026, 12, 21, 3, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let heard = BTreeMap::new();
        let ohfd = VecDeque::new();
        let target = resolve_target("EM12", "CN85kc", &heard, &ohfd).unwrap();

        let base = advise_bands(
            &profile,
            "CN85kc",
            target.clone(),
            utc,
            &solar,
            40.0,
            false,
            &[],
        );
        let base_40 = base.bands.iter().find(|b| b.band == "40m").expect("40m");

        // Sub-threshold (-18 dB) gridless spot on 40m must NOT trigger BandActive or change open_prob/rank.
        let weak_spot = vec![SpotObservation {
            band: "40m".into(),
            callsign: "K7WEAK".into(),
            grid: None,
            snr_2500_db: -18.0,
            age_min: 1.0,
            is_ohfd: false,
        }];
        let with_weak = advise_bands(
            &profile,
            "CN85kc",
            target.clone(),
            utc,
            &solar,
            40.0,
            false,
            &weak_spot,
        );
        let weak_40 = with_weak.bands.iter().find(|b| b.band == "40m").expect("40m");
        assert_eq!(weak_40.evidence, BandEvidence::PhysicsMl);
        assert!((weak_40.open_prob - base_40.open_prob).abs() < 1e-6);
        assert_eq!(
            base.bands.iter().map(|b| &b.band).collect::<Vec<_>>(),
            with_weak.bands.iter().map(|b| &b.band).collect::<Vec<_>>()
        );

        // Open-band (+10 dB) gridless spot on a low-open-prob band (10m at night) tags BandActive
        // and lifts open_prob conservatively without inflating already-open bands.
        let base_10 = base.bands.iter().find(|b| b.band == "10m").expect("10m");
        let strong_spot = vec![SpotObservation {
            band: "10m".into(),
            callsign: "K7OPEN".into(),
            grid: None,
            snr_2500_db: 10.0,
            age_min: 2.0,
            is_ohfd: false,
        }];
        let with_strong = advise_bands(
            &profile,
            "CN85kc",
            target,
            utc,
            &solar,
            40.0,
            false,
            &strong_spot,
        );
        let strong_10 = with_strong.bands.iter().find(|b| b.band == "10m").expect("10m");
        assert_eq!(strong_10.evidence, BandEvidence::BandActive { spots: 1 });
        if base_10.open_prob < 0.88 {
            assert!(strong_10.open_prob > base_10.open_prob);
            assert!(strong_10.open_prob <= 0.88);
        }
    }

    #[test]
    #[allow(clippy::excessive_precision)]
    fn advise_bands_returns_empty_on_invalid_my_grid_and_preserves_deep_closed_snr() {
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc");
        let utc = Utc.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let heard = BTreeMap::new();
        let ohfd = VecDeque::new();
        let target = resolve_target("EM12", "CN85kc", &heard, &ohfd).unwrap();

        let rep = advise_bands(&profile, "ZZ99", target, utc, &solar, 40.0, false, &[]);
        assert!(
            rep.bands.is_empty(),
            "invalid my_grid must return empty bands instead of fallback coordinates"
        );

        // Fixture row 3 (closed 6m path at night, raw SNR -33.3491 dB) must stay < -30 dB
        // rather than collapsing at the old -30 dB floor.
        let deep_closed: [f32; PROP_NUM_FEATURES] = [
            50.31300, 5.65286, 1533.44385, 3.18567, 1.00000, 31.30389, 35.95854, -62.94892,
            -69.01595, -56.57832, 0.00000, 0.00000, -0.82416, 77.17928, 0.61811, 39.47688,
            3.96913, 4.00000, 0.00000, 0.00000,
        ];
        let snr = PROP_SNR_MODEL.predict_snr_db(&deep_closed);
        assert!(
            (-35.0..-30.5).contains(&snr),
            "expected deep closed SNR in -35.0..-30.5, got {snr}"
        );
    }

    #[test]
    fn advise_bands_respects_bandplan_and_fuses_live_target_spots() {
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc");
        let utc = Utc.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let heard = BTreeMap::new();
        let ohfd = VecDeque::new();
        let target = resolve_target("EM12", "CN85kc", &heard, &ohfd).unwrap();

        let live = vec![SpotObservation {
            band: "17m".into(),
            callsign: "W5TEST".into(),
            grid: Some("EM12ab".into()),
            snr_2500_db: 18.0,
            age_min: 2.0,
            is_ohfd: false,
        }];
        let rep = advise_bands(&profile, "CN85kc", target, utc, &solar, 40.0, false, &live);
        assert!(!rep.bands.is_empty());
        // 30m in US FCC must NEVER recommend Wide mode
        if let Some(b30) = rep.bands.iter().find(|b| b.band == "30m") {
            assert_eq!(b30.calling_mode, CallingMode::Narrow);
            assert!(!b30.rec_mode_gear.starts_with("Wide"));
        }
        // Live target spot on 17m must tag LiveTarget evidence and boost expected SNR
        let b17 = rep.bands.iter().find(|b| b.band == "17m").expect("17m");
        assert!(matches!(b17.evidence, BandEvidence::LiveTarget { .. }));
        assert!(b17.expected_snr_db > 5.0);
    }

    #[test]
    #[allow(clippy::excessive_precision)]
    fn rust_f32_prop_gbdt_evaluator_matches_sklearn_validation_fixtures() {
        assert_ne!(PROP_MODEL_VERSION, "prop-stub-v0");
        assert!(!PROP_OPEN_MODEL.trees.is_empty());
        assert!(!PROP_SNR_MODEL.trees.is_empty());
        // 3 closed + 3 open grouped-validation rows from train_prop.py (exact shipped weights).
        let fixtures: [([f32; PROP_NUM_FEATURES], f32, f32); 6] = [
            ([1.84500, 0.88362, 5786.65137, 3.76243, 2.00000, 57.52148, 75.01435, 49.14612, 24.08529, 72.05060, 0.71795, 0.00012, 1.00000, 221.18855, 4.19085, 43.37814, 23.83797, 0.07740, 10.43549, 11.78683], 0.080750_f32, -27.8461_f32),
            ([1.84500, 0.88362, 5812.10303, 3.76433, 2.00000, 33.72111, 52.49096, 43.81489, 36.50684, 43.81489, 0.65685, 0.00000, 0.12546, 239.52689, 0.84329, 48.32988, 33.24789, 0.05549, 10.09698, 0.00000], 0.201951_f32, -13.2183_f32),
            ([50.31300, 5.65286, 1533.44385, 3.18567, 1.00000, 31.30389, 35.95854, -62.94892, -69.01595, -56.57832, 0.00000, 0.00000, -0.82416, 77.17928, 0.61811, 39.47688, 3.96913, 4.00000, 0.00000, 0.00000], 0.045999_f32, -33.3491_f32),
            ([5.35700, 2.42143, 5786.65137, 3.76243, 2.00000, 57.52148, 75.01435, 49.14612, 24.08529, 72.05060, 0.71795, 0.00012, 1.00000, 221.18855, 4.19085, 43.37814, 23.83797, 0.22473, 2.40677, 6.83346], 0.683311_f32, -6.6959_f32),
            ([5.35700, 2.42143, 3050.11279, 3.48432, 1.00000, 13.52750, 23.62229, 62.71945, 51.45061, 70.87224, 0.87609, 0.00000, -0.55658, 230.87909, 3.90281, 43.14650, 39.52579, 0.13553, 1.44016, 0.00000], 0.957242_f32, 9.1185_f32),
            ([3.58100, 1.84036, 1533.44385, 3.18567, 1.00000, 31.30389, 35.95854, -62.94892, -69.01595, -56.57832, 0.00000, 0.00000, -0.82416, 77.17928, 0.61811, 39.47688, 3.96913, 0.90221, 0.00000, 0.00000], 0.921493_f32, 5.8882_f32),
        ];
        for (i, (feats, exp_p, exp_snr)) in fixtures.iter().enumerate() {
            let got_p = PROP_OPEN_MODEL.predict_proba(feats);
            let got_snr = PROP_SNR_MODEL.predict_raw(feats);
            assert!(
                (got_p - exp_p).abs() < 1e-4,
                "row {i} open parity mismatch: rust={got_p:.6} sklearn={exp_p:.6}"
            );
            assert!(
                (got_snr - exp_snr).abs() < 1e-3,
                "row {i} snr parity mismatch: rust={got_snr:.4} sklearn={exp_snr:.4}"
            );
        }
    }
}
