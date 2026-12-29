//! SondeHub Amateur telemetry uploader (`PUT https://api.v2.sondehub.org/amateur/telemetry`)
//! for Schema 1 (`OHFD` high-altitude balloon) frames.
//!
//! Uses OS `curl` (matching `ohf-app::updater` / `profiles_sync`) so TLS uses the system trust
//! store with zero extra Rust dependencies.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::model::{clean_callsign, grid_to_lat_lon, OhfdDecodeEvent};

pub const DEFAULT_SONDEHUB_URL: &str = "https://api.v2.sondehub.org/amateur/telemetry";

/// Returns `true` for the public SondeHub API (blocked under simulated `--backend udp`).
pub fn is_public_sondehub_url(url: &str) -> bool {
    url.to_ascii_lowercase().contains("sondehub.org")
}

/// Parse an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SS[.fff]Z`) into Unix epoch seconds.
fn parse_rfc3339_utc_secs(ts: &str) -> Option<i64> {
    let b = ts.trim().as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b't') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let y: i64 = std::str::from_utf8(&b[0..4]).ok()?.parse().ok()?;
    let m: i64 = std::str::from_utf8(&b[5..7]).ok()?.parse().ok()?;
    let d: i64 = std::str::from_utf8(&b[8..10]).ok()?.parse().ok()?;
    let hh: i64 = std::str::from_utf8(&b[11..13]).ok()?.parse().ok()?;
    let mm: i64 = std::str::from_utf8(&b[14..16]).ok()?.parse().ok()?;
    let ss: i64 = std::str::from_utf8(&b[17..19]).ok()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=59).contains(&ss) {
        return None;
    }
    // Howard Hinnant civil-from-epoch algorithm (days since 1970-01-01).
    let y_adj = y - i64::from(m <= 2);
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

/// Format Unix epoch seconds into RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`).
fn format_unix_utc_iso(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(m <= 2);
    let hh = sod / 3_600;
    let mm = (sod % 3_600) / 60;
    let ss = sod % 60;
    format!("{year:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Snap an estimated frame-start UTC timestamp to the nearest whole UTC second matching
/// `gps_even_sec` (`0..=58` even, ±29 s skew tolerance) so every receiver worldwide reports the
/// exact same `datetime` for SondeHub `(payload_callsign, datetime)` merging (#169).
pub fn snap_utc_to_even_sec(ref_utc: &str, gps_even_sec: u8) -> Option<String> {
    if gps_even_sec > 59 || !gps_even_sec.is_multiple_of(2) {
        return None;
    }
    let ref_sec = parse_rfc3339_utc_secs(ref_utc)?;
    let ref_mod = ref_sec.rem_euclid(60);
    let mut delta = (gps_even_sec as i64) - ref_mod;
    if delta == 30 || delta == -30 {
        return None;
    }
    if delta > 30 {
        delta -= 60;
    } else if delta < -30 {
        delta += 60;
    }
    Some(format_unix_utc_iso(ref_sec + delta))
}

/// Build a SondeHub Amateur JSON telemetry array (1 element) from a Schema 1 Balloon decode.
/// Returns `None` for other schemas, stale/unfixed GPS, missing `gps_even_sec`, or missing `lat`/`lon`/`alt`.
pub fn format_sondehub_payload(
    ev: &OhfdDecodeEvent,
    uploader_callsign: &str,
    uploader_grid: &str,
    software_ver: &str,
) -> Option<Value> {
    if ev.schema != 1 {
        return None;
    }
    if ev.payload.get("gps_live").and_then(Value::as_bool) != Some(true)
        || ev.payload.get("gps_stale").and_then(Value::as_bool) == Some(true)
    {
        return None;
    }
    // Require payload-originated `gps_even_sec` (#169) so multi-receiver uploads always merge cleanly.
    let even_sec = ev
        .payload
        .get("gps_even_sec")
        .and_then(Value::as_u64)
        .filter(|&s| s <= 58 && s.is_multiple_of(2))? as u8;
    let payload_call = clean_callsign(&ev.full_callsign)?;
    let uploader_call = clean_callsign(uploader_callsign)?;
    let alt_m = ev.payload.get("altitude_m").and_then(Value::as_u64)?;

    let grid_full = match (ev.grid.as_deref(), ev.payload.get("grid8_suffix").and_then(Value::as_u64)) {
        (Some(g), Some(s)) if g.trim().len() == 6 && s <= 99 => format!("{}{s:02}", g.trim()),
        (Some(g), _) => g.trim().to_owned(),
        _ => return None,
    };
    let (lat, lon) = grid_to_lat_lon(&grid_full)?;
    let ref_utc = ev.frame_start_utc.as_deref().unwrap_or(&ev.ts_utc);
    let snapped_datetime = snap_utc_to_even_sec(ref_utc, even_sec)?;

    let mut obj = serde_json::Map::new();
    obj.insert("software_name".into(), json!("open-hf-2800"));
    obj.insert("software_version".into(), json!(software_ver));
    obj.insert("uploader_callsign".into(), json!(uploader_call));
    if let Some((ulat, ulon)) = grid_to_lat_lon(uploader_grid) {
        obj.insert("uploader_position".into(), json!([ulat, ulon, 0.0]));
    }
    obj.insert("snr".into(), json!(ev.snr_2500_db));
    if let Some(f_hz) = ev.rf_freq_hz.filter(|f| f.is_finite() && *f >= 100_000.0) {
        obj.insert("frequency".into(), json!(f_hz / 1e6));
    }
    obj.insert("modulation".into(), json!(ev.mode));
    obj.insert("time_received".into(), json!(ev.ts_utc));
    obj.insert("payload_callsign".into(), json!(payload_call));
    obj.insert("datetime".into(), json!(snapped_datetime));
    obj.insert("lat".into(), json!(lat));
    obj.insert("lon".into(), json!(lon));
    obj.insert("alt".into(), json!(alt_m as f64));
    obj.insert("frame".into(), json!(ev.seq));
    if let Some(tc) = ev.payload.get("temp_c").and_then(Value::as_i64) {
        obj.insert("temp".into(), json!(tc));
    }
    if let Some(mv) = ev.payload.get("voltage_mv").and_then(Value::as_u64) {
        obj.insert("batt".into(), json!(mv as f64 / 1000.0));
    }
    if let Some(kt) = ev.payload.get("speed_kt").and_then(Value::as_u64) {
        obj.insert("vel_h".into(), json!((kt as f64) * 0.514_444));
    }
    Some(Value::Array(vec![Value::Object(obj)]))
}

/// Transport abstraction for HTTP PUT JSON uploads (enables offline unit testing).
pub trait HttpPutTransport: Send {
    fn put_json(&mut self, url: &str, body_json: &str) -> Result<(), String>;
}

fn find_curl_binary() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(sys_root) = std::env::var("SystemRoot") {
            let sys_curl = PathBuf::from(sys_root).join("System32").join("curl.exe");
            if sys_curl.is_file() {
                return sys_curl;
            }
        }
        PathBuf::from("curl.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("curl")
    }
}

/// OS `curl`-backed HTTP/HTTPS PUT uploader (body passed on stdin, zero shell interpolation).
pub struct CurlHttpPutTransport {
    user_agent: String,
    timeout_sec: u32,
}

impl CurlHttpPutTransport {
    pub fn new(software_ver: &str, timeout_sec: u32) -> Self {
        Self {
            user_agent: format!("open-hf-2800-{software_ver}"),
            timeout_sec: timeout_sec.clamp(3, 60),
        }
    }
}

impl HttpPutTransport for CurlHttpPutTransport {
    fn put_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
        if url.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
            return Err("SondeHub URL must not contain whitespace or control characters".to_owned());
        }
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err("SondeHub URL must start with https:// or http://".to_owned());
        }
        let curl = find_curl_binary();
        let mut child = Command::new(&curl)
            .args([
                "-sS",
                "-f",
                "-X",
                "PUT",
                "--proto",
                "=http,https",
                "--proto-redir",
                "=http,https",
                "--max-time",
                &self.timeout_sec.to_string(),
                "-H",
                "Content-Type: application/json",
                "-A",
                &self.user_agent,
                "--data-binary",
                "@-",
                "--",
                url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // Ignore BrokenPipe here so wait_with_output() always reaps curl and reports its stderr.
            let _ = stdin.write_all(body_json.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("curl wait failed: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("SondeHub PUT failed: {}", err.trim()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sondehub_payload_emits_only_for_schema1_with_position_and_altitude() {
        let mut ev = OhfdDecodeEvent {
            ts_utc: "2026-12-18T20:00:00Z".into(),
            frame_start_utc: None,
            reporter_callsign: "K7RX".into(),
            reporter_grid: "CN85".into(),
            mode: "OHFD60".into(),
            rf_freq_hz: Some(14_074_000.0),
            carrier_hz: 2600.0,
            snr_2500_db: -24.0,
            drift_hz_per_min: 0.2,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-11".into(),
            grid: Some("CN85kb".into()),
            power_dbm: Some(10),
            seq: 2,
            schema: 1,
            payload: json!({
                "kind": "balloon",
                "gps_even_sec": 48,
                "gps_live": true,
                "gps_stale": false,
                "grid8_suffix": 42,
                "altitude_m": 12000,
                "temp_c": -40,
                "voltage_mv": 4100,
                "speed_kt": 36
            }),
            raw_hex: "00".repeat(15),
        };
        let arr = format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").expect("schema 1");
        let item = &arr[0];
        assert_eq!(item["payload_callsign"], "NT7S-11");
        assert_eq!(item["uploader_callsign"], "K7RX");
        assert_eq!(item["alt"], 12000.0);
        assert_eq!(item["temp"], -40);
        assert_eq!(item["batt"], 4.1);
        assert_eq!(item["modulation"], "OHFD60");
        assert!((item["frequency"].as_f64().unwrap() - 14.074).abs() < 1e-6);
        assert_eq!(item["datetime"], "2026-12-18T19:59:48Z", "snaps to nearest :48");

        // Two receivers with clock/latency skew across a minute boundary produce the exact same datetime!
        ev.payload["gps_even_sec"] = json!(0);
        ev.frame_start_utc = Some("2026-12-18T19:59:48Z".into());
        let rx_a = format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").unwrap();
        ev.frame_start_utc = Some("2026-12-18T20:00:18Z".into());
        let rx_b = format_sondehub_payload(&ev, "VK5ARG", "PF95", "0.7.0").unwrap();
        assert_eq!(rx_a[0]["datetime"], "2026-12-18T20:00:00Z");
        assert_eq!(rx_b[0]["datetime"], "2026-12-18T20:00:00Z");
        assert_eq!(rx_a[0]["time_received"], "2026-12-18T20:00:00Z");

        // Year boundary rollover check & strict ±29 s skew boundary (exact ±30 s is ambiguous -> None)
        assert_eq!(
            snap_utc_to_even_sec("2026-12-31T23:59:55Z", 2).as_deref(),
            Some("2027-01-01T00:00:02Z")
        );
        assert_eq!(
            snap_utc_to_even_sec("2026-12-28T20:00:29Z", 0).as_deref(),
            Some("2026-12-28T20:00:00Z")
        );
        assert_eq!(snap_utc_to_even_sec("2026-12-28T20:00:30Z", 0), None);
        assert_eq!(
            snap_utc_to_even_sec("2026-12-28T20:00:31Z", 0).as_deref(),
            Some("2026-12-28T20:01:00Z")
        );

        // Non-balloon schema -> None
        ev.schema = 0;
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").is_none());
        // Missing altitude -> None
        ev.schema = 1;
        ev.payload = json!({"kind":"balloon","gps_even_sec":0,"gps_live":true});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").is_none());
        // Stale, missing gps_live, or missing GPS timestamp -> None
        ev.payload = json!({"kind":"balloon","altitude_m":5000,"gps_live":false,"gps_stale":true,"gps_even_sec":null});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").is_none());
        ev.payload = json!({"kind":"balloon","altitude_m":5000,"gps_even_sec":0});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").is_none());
        ev.payload = json!({"kind":"balloon","altitude_m":5000,"gps_live":true});
        assert!(format_sondehub_payload(&ev, "K7RX", "CN85", "0.7.0").is_none());
    }
}
