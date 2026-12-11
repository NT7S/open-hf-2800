//! Space weather snapshot schema & offline NOAA SWPC JSON parser.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Geomagnetic & solar flux state for an on-air QSO window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceWeatherSnapshot {
    /// 10.7 cm solar radio flux (sfu, typical 70..250).
    pub sfi: f64,
    /// Estimated smoothed sunspot number (SSN).
    pub ssn: f64,
    /// Planetary geomagnetic Kp index `[0.0..9.0]`.
    pub kp: f64,
    /// Optional storm-time Dst index (nT; negative during geomagnetic storms).
    pub dst_nt: Option<f64>,
    pub ts_utc: String,
    pub source: String,
}

impl Default for SpaceWeatherSnapshot {
    fn default() -> Self {
        Self {
            sfi: 140.0,
            ssn: 95.0,
            kp: 2.0,
            dst_nt: Some(-10.0),
            ts_utc: String::new(),
            source: "default-nominal".to_owned(),
        }
    }
}

/// Convert 10.7 cm solar flux (sfu) to approximate equivalent sunspot number (ITU-R P.371).
pub fn ssn_from_sfi(sfi: f64) -> f64 {
    let f = sfi.max(63.75);
    // Standard ITU-R P.371 / Johnson approximation
    let disc = (93918.4 - 1117.3 * (63.75 - f)).max(0.0);
    (disc.sqrt() - 306.46).max(0.0)
}

/// Load a `SpaceWeatherSnapshot` from either:
/// 1. Our normalized JSON format (`{"sfi": 155, "kp": 3.3, "dst_nt": -22, ...}`), OR
/// 2. Raw NOAA SWPC JSON array formats (`planetary_k_index_1m.json` / `noaa-planetary-k-index.json` / `f107_cm_flux.json`).
pub fn load_space_weather_json(path: &Path) -> Result<SpaceWeatherSnapshot, String> {
    let txt = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_space_weather_str(&txt)
}

pub fn parse_space_weather_str(txt: &str) -> Result<SpaceWeatherSnapshot, String> {
    let val: Value = serde_json::from_str(txt).map_err(|e| format!("invalid SWPC JSON: {e}"))?;
    if let Some(obj) = val.as_object() {
        let sfi = obj.get("sfi").and_then(Value::as_f64).unwrap_or(140.0);
        let ssn = obj
            .get("ssn")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| ssn_from_sfi(sfi));
        let kp = obj
            .get("kp")
            .or_else(|| obj.get("kp_index"))
            .and_then(Value::as_f64)
            .unwrap_or(2.0);
        let dst_nt = obj.get("dst_nt").or_else(|| obj.get("dst")).and_then(Value::as_f64);
        let ts_utc = obj
            .get("ts_utc")
            .or_else(|| obj.get("time_tag"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("swpc-json")
            .to_owned();
        return Ok(SpaceWeatherSnapshot {
            sfi,
            ssn,
            kp,
            dst_nt,
            ts_utc,
            source,
        });
    }

    // Handle raw NOAA SWPC array-of-objects (`planetary_k_index_1m.json` or `f107_cm_flux.json`)
    // or array-of-arrays (`[["time_tag","Kp",...], ["2026-...", "3.33", ...]]`)
    if let Some(arr) = val.as_array() {
        let mut snap = SpaceWeatherSnapshot {
            source: "noaa-swpc-feed".to_owned(),
            ..Default::default()
        };
        if let Some(last) = arr.last() {
            if let Some(o) = last.as_object() {
                if let Some(kp) = o
                    .get("kp_index")
                    .or_else(|| o.get("estimated_kp"))
                    .and_then(as_f64_loose)
                {
                    snap.kp = kp;
                }
                if let Some(flux) = o.get("flux").and_then(as_f64_loose) {
                    snap.sfi = flux;
                    snap.ssn = ssn_from_sfi(flux);
                }
                if let Some(t) = o.get("time_tag").and_then(Value::as_str) {
                    snap.ts_utc = t.to_owned();
                }
                return Ok(snap);
            }
            if let Some(row) = last.as_array() {
                // Header row at index 0, data row at end
                if let Some(hdr) = arr.first().and_then(Value::as_array) {
                    for (idx, col) in hdr.iter().enumerate() {
                        let cname = col.as_str().unwrap_or("").to_ascii_lowercase();
                        if let Some(cell) = row.get(idx) {
                            if cname == "kp" {
                                if let Some(v) = as_f64_loose(cell) {
                                    snap.kp = v;
                                }
                            } else if cname == "time_tag" {
                                if let Some(s) = cell.as_str() {
                                    snap.ts_utc = s.to_owned();
                                }
                            } else if cname.contains("flux") {
                                if let Some(v) = as_f64_loose(cell) {
                                    snap.sfi = v;
                                    snap.ssn = ssn_from_sfi(v);
                                }
                            }
                        }
                    }
                    return Ok(snap);
                }
            }
        }
    }

    Err("Unrecognized space weather JSON schema".to_owned())
}

fn as_f64_loose(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}
