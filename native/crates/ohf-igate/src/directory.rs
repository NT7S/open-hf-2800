//! Opt-in OHFD Skimmer Directory client (`ohfd.org` API v1).
//!
//! Sends lightweight periodic heartbeats (`POST <url>/api/v1/heartbeat`) and optional
//! decoded spot reports (`POST <url>/api/v1/spot`) from a non-blocking background thread
//! using OS `curl` (system TLS trust store, zero extra Rust dependencies, JSON body on stdin).
//!
//! All reporting is strictly opt-in (off by default). Optional station ownership tokens are
//! read strictly from the environment (`OHF_DIRECTORY_TOKEN`) and never logged.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ohf_proto::pskreporter::{extract_base_call, is_valid_callsign, normalize_grid};
use serde_json::{json, Map, Value};

use crate::model::OhfdDecodeEvent;

pub const DEFAULT_DIRECTORY_HEARTBEAT_SEC: u64 = 600;
const MIN_HEARTBEAT_SEC: u64 = 60;
const MAX_HEARTBEAT_SEC: u64 = 3600;
const DIRECTORY_QUEUE_CAP: usize = 128;
const CURL_TIMEOUT_SEC: u32 = 12;
const QSY_BAND_CHANGE_COOLDOWN_SEC: u64 = 245;

/// Canonical OHFD sub-band audio center in USB passband (2500–2700 Hz).
pub const OHFD_CANONICAL_AUDIO_CENTER_HZ: f64 = 2600.0;
/// Maximum RF center offset (Hz) allowed when matching a receiver's OHFD passband
/// (`dial_hz + ohfd_center_hz`) against a canonical OHFD RF frequency (`narrow_dial + 2600 Hz`).
/// Wide calling frequencies are >= 4,000 Hz away on every band, so 200 Hz cleanly allows minor
/// VFO trim or custom IF offset while strictly excluding Wide / FT8 / SSB / other frequencies.
pub const OHFD_DIAL_MATCH_TOLERANCE_HZ: u64 = 200;

/// Canonical Narrow + OHFD calling USB dial frequencies across all supported bands
/// (matching `profiles/*.toml` and `docs/22-ohfd-skimmer-guide.md`, including US 60m Ch2/Ch4).
pub const CANONICAL_OHFD_DIALS_HZ: &[(&str, u64)] = &[
    ("160m", 1_850_000),
    ("80m", 3_585_000),
    ("60m", 5_354_000),
    ("60m", 5_346_500), // US 60m Ch2
    ("60m", 5_371_500), // US 60m Ch4
    ("40m", 7_044_000),
    ("30m", 10_145_000),
    ("20m", 14_085_000),
    ("17m", 18_106_200),
    ("15m", 21_085_000),
    ("12m", 24_926_000),
    ("10m", 28_105_000),
    ("6m", 50_335_000),
    ("4m", 70_275_000),
];

/// Returns `Some((band, canonical_dial_hz))` iff the receiver's active OHFD RF passband center
/// (`dial_hz + ohfd_center_hz`) is within `OHFD_DIAL_MATCH_TOLERANCE_HZ` (±200 Hz) of a canonical
/// OHFD Narrow calling RF center (`canonical_dial_hz + 2600 Hz`).
pub fn canonical_ohfd_band_for_rx_freq(
    dial_hz: u64,
    ohfd_center_hz: f64,
) -> Option<(&'static str, u64)> {
    if !ohfd_center_hz.is_finite() || !(300.0..=4000.0).contains(&ohfd_center_hz) {
        return None;
    }
    let rx_rf_hz = dial_hz.saturating_add(ohfd_center_hz.round() as u64);
    let canonical_offset = OHFD_CANONICAL_AUDIO_CENTER_HZ as u64;
    for &(band, narrow_dial_hz) in CANONICAL_OHFD_DIALS_HZ {
        let target_rf_hz = narrow_dial_hz + canonical_offset;
        if rx_rf_hz.abs_diff(target_rf_hz) <= OHFD_DIAL_MATCH_TOLERANCE_HZ {
            return Some((band, narrow_dial_hz));
        }
    }
    None
}

/// Returns `true` iff the receiver is actively tuned to a canonical OHFD Narrow calling frequency.
pub fn is_canonical_ohfd_rx_freq(dial_hz: u64, ohfd_center_hz: f64) -> bool {
    canonical_ohfd_band_for_rx_freq(dial_hz, ohfd_center_hz).is_some()
}

/// Returns `true` iff a decoded OHFD spot's RF frequency lies within ±400 Hz
/// (`OHFD_DIAL_MATCH_TOLERANCE_HZ` + 200 Hz decoder search bandwidth) of a canonical
/// OHFD Narrow calling RF center (`canonical_dial_hz + 2600 Hz`).
pub fn is_canonical_ohfd_spot_rf_freq(rf_freq_hz: f64) -> bool {
    if !rf_freq_hz.is_finite() || !(1_800_000.0..=71_000_000.0).contains(&rf_freq_hz) {
        return false;
    }
    let rf_hz = rf_freq_hz.round() as u64;
    let canonical_offset = OHFD_CANONICAL_AUDIO_CENTER_HZ as u64;
    let spot_tol = OHFD_DIAL_MATCH_TOLERANCE_HZ + 200;
    CANONICAL_OHFD_DIALS_HZ
        .iter()
        .any(|&(_, narrow_dial_hz)| rf_hz.abs_diff(narrow_dial_hz + canonical_offset) <= spot_tol)
}

/// Optional dynamic dial-frequency provider (Hz) for daemons like `ohf-modemd` whose dial can QSY live.
/// Live single-dial callback (used by `ohf-modemd` when CAT/manual QSY changes band).
pub type DialFreqSourceFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;
/// Live multi-dial callback (used by `ohfd-decode --ka9q` when multiple SSRCs are active).
pub type DialsFreqSourceFn = Arc<dyn Fn() -> Vec<u64> + Send + Sync>;

/// Optional dynamic callsign provider (e.g. `ohf-modemd` live `MYCALL`).
pub type DirectoryCallsignSourceFn = Arc<dyn Fn() -> String + Send + Sync>;

/// Extract `(host_lowercase_no_trailing_dot, valid_authority)` from an authority string (`host[:port]` or `[ipv6][:port]`).
/// Rejects empty hosts, embedded `user:pass@` userinfo, invalid ports, and leading/trailing dots.
fn parse_url_host(authority: &str) -> Option<String> {
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let close = after_open.find(']')?;
        let after_bracket = &after_open[close + 1..];
        if !after_bracket.is_empty() {
            let port = after_bracket.strip_prefix(':')?;
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        &after_open[..close]
    } else {
        match authority.split_once(':') {
            Some((h, p)) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => h,
            Some(_) => return None,
            None => authority,
        }
    };
    let trimmed = host.trim_end_matches('.');
    if trimmed.is_empty() || trimmed.starts_with('.') {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn is_loopback_host(host_lower: &str) -> bool {
    matches!(host_lower, "localhost" | "127.0.0.1" | "::1")
}

/// Returns `true` for the public `ohfd.org` directory (blocked under simulated `--backend udp` / offline `--wav`).
pub fn is_public_directory_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip optional userinfo even if malformed so `https://a@ohfd.org` cannot bypass detection.
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, h)| h);
    let host = if let Some(after_open) = host_port.strip_prefix('[') {
        after_open.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    }
    .trim_end_matches('.');
    host == "ohfd.org" || host.ends_with(".ohfd.org")
}

/// Configuration for `OhfdDirectoryClient`.
pub struct DirectoryConfig {
    /// Base URL (e.g. `https://ohfd.org`). Trailing `/` is stripped automatically.
    pub base_url: String,
    /// Receiver callsign (SSID preserved if valid; placeholder `N0CALL` rejected).
    pub rx_callsign: String,
    /// Receiver 4- or 6-character Maidenhead locator.
    pub rx_grid: String,
    /// Static dial frequencies in Hz (e.g. `[14_085_000]`).
    pub dials_hz: Vec<u64>,
    /// Optional explicit band names (e.g. `["20m"]`) when dials are not fixed.
    pub bands: Vec<String>,
    /// Software version label (e.g. `"ohfd-decode 0.6.1-beta.4"`).
    pub software: String,
    /// Optional receiver/rig description (e.g. `"KiwiSDR"`, `"RX888 MkII"`).
    pub rig: String,
    /// Optional antenna description.
    pub antenna: String,
    /// Optional public HTTPS station page URL (e.g. IonoSpotter / KiwiSDR link).
    pub web_url: String,
    /// Optional soft station-ownership token (from `OHF_DIRECTORY_TOKEN` env var; never logged).
    pub token: Option<String>,
    /// Whether to also POST decoded OHFD spots to `/api/v1/spot` (default: `true`).
    pub report_spots: bool,
    /// Heartbeat interval (default: 600 s; clamped to 60..=3600 s unless overridden in tests).
    pub heartbeat_interval: Duration,
    /// Block live uploads to public `ohfd.org` when running on simulated `--backend udp`.
    pub simulated_udp_block: bool,
    /// Optional live dial-frequency callback (used by `ohf-modemd` when CAT/manual QSY changes band).
    pub dial_source: Option<DialFreqSourceFn>,
    /// Optional live multi-dial callback (used by `ohfd-decode --ka9q` multi-band mode).
    pub dials_source: Option<DialsFreqSourceFn>,
    /// Optional live callsign callback (used by `ohf-modemd` when `MYCALL` changes).
    pub callsign_source: Option<DirectoryCallsignSourceFn>,
}

impl Default for DirectoryConfig {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            rx_callsign: String::new(),
            rx_grid: String::new(),
            dials_hz: Vec::new(),
            bands: Vec::new(),
            software: format!("open-hf-2800 {}", env!("CARGO_PKG_VERSION")),
            rig: String::new(),
            antenna: String::new(),
            web_url: String::new(),
            token: None,
            report_spots: true,
            heartbeat_interval: Duration::from_secs(DEFAULT_DIRECTORY_HEARTBEAT_SEC),
            simulated_udp_block: false,
            dial_source: None,
            dials_source: None,
            callsign_source: None,
        }
    }
}

/// Transport abstraction for HTTP/HTTPS POST JSON requests (enables deterministic offline tests).
pub trait HttpPostTransport: Send {
    fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String>;

    /// POST JSON and return the UTF-8 response body (capped at 64 KiB).
    fn post_json_response(&mut self, url: &str, body_json: &str) -> Result<String, String> {
        self.post_json(url, body_json).map(|()| String::new())
    }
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

/// OS `curl`-backed HTTP/HTTPS POST JSON transport (body on stdin, zero shell interpolation).
pub struct CurlHttpPostTransport {
    user_agent: String,
    timeout_sec: u32,
}

impl CurlHttpPostTransport {
    pub fn new(user_agent: &str, timeout_sec: u32) -> Self {
        Self {
            user_agent: user_agent.to_owned(),
            timeout_sec: timeout_sec.clamp(3, 60),
        }
    }
}

impl HttpPostTransport for CurlHttpPostTransport {
    fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
        self.post_json_response(url, body_json).map(|_| ())
    }

    fn post_json_response(&mut self, url: &str, body_json: &str) -> Result<String, String> {
        if url.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
            return Err("directory URL must not contain whitespace or control characters".to_owned());
        }
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err("directory URL must start with https:// or http://".to_owned());
        }
        let curl = find_curl_binary();
        let mut child = Command::new(&curl)
            .args([
                "-sS",
                "-X",
                "POST",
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
                "-w",
                "\n%{http_code}",
                "--",
                url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // Ignore BrokenPipe so wait() always reaps curl and surfaces stderr.
            let _ = stdin.write_all(body_json.as_bytes());
        }
        // Drain stdout (64 KiB + 16 B for status trailer) and stderr (8 KiB) concurrently so a
        // verbose stderr stream can never deadlock against a synchronous stdout read (M2).
        const MAX_STDOUT_BYTES: u64 = 65_552;
        const MAX_STDERR_BYTES: u64 = 8_192;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (stdout_buf, stderr_buf) = thread::scope(|s| {
            let err_handle = s.spawn(move || {
                let mut buf = Vec::new();
                if let Some(err) = stderr_pipe {
                    let _ = err.take(MAX_STDERR_BYTES).read_to_end(&mut buf);
                }
                buf
            });
            let mut out_buf = Vec::new();
            if let Some(out) = stdout_pipe {
                let _ = out.take(MAX_STDOUT_BYTES + 1).read_to_end(&mut out_buf);
            }
            let err_buf = err_handle.join().unwrap_or_default();
            (out_buf, err_buf)
        });
        let status = child
            .wait()
            .map_err(|e| format!("curl wait failed: {e}"))?;
        if (stdout_buf.len() as u64) > MAX_STDOUT_BYTES {
            return Err("directory response exceeded 64 KiB size cap".to_owned());
        }
        if !status.success() {
            let err = String::from_utf8_lossy(&stderr_buf).trim().to_owned();
            return Err(if err.is_empty() {
                format!("curl exited with {status}")
            } else {
                err
            });
        }
        let raw = String::from_utf8_lossy(&stdout_buf);
        let (body, code_str) = raw.rsplit_once('\n').unwrap_or(("", raw.trim()));
        let http_code: u16 = code_str.trim().parse().unwrap_or(0);
        if (200..300).contains(&http_code) {
            Ok(body.to_owned())
        } else {
            let api_err = serde_json::from_str::<Value>(body)
                .ok()
                .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned));
            Err(match api_err {
                Some(msg) if !msg.trim().is_empty() => {
                    let capped: String = msg.trim().chars().take(200).collect();
                    format!("HTTP {http_code}: {capped}")
                }
                _ => format!("HTTP {http_code}"),
            })
        }
    }
}

fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("directory URL must not be empty".to_owned());
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("directory URL must not contain whitespace or control characters".to_owned());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("directory URL must not contain query parameters or fragments".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    let (is_https, rest) = if let Some(r) = lower.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = lower.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!(
            "invalid --directory-url '{raw}' (must start with https://, or http:// for localhost/127.0.0.1)"
        ));
    };
    let authority = rest.split('/').next().unwrap_or("");
    let host = parse_url_host(authority).ok_or_else(|| {
        format!("invalid --directory-url '{raw}' (missing or malformed host, or embedded userinfo)")
    })?;
    if !is_https && !is_loopback_host(&host) {
        return Err(format!(
            "invalid --directory-url '{raw}' (non-loopback hosts must use https://)"
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_optional_web_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 200 {
        return Err("--directory-web-url exceeds 200 characters".to_owned());
    }
    if trimmed
        .chars()
        .any(|c| c.is_ascii_control() || c.is_whitespace())
    {
        return Err("--directory-web-url must not contain whitespace or control characters".to_owned());
    }
    let lower = trimmed.to_ascii_lowercase();
    let Some(rest) = lower.strip_prefix("https://") else {
        return Err("--directory-web-url must use https://".to_owned());
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = parse_url_host(authority)
        .ok_or_else(|| "--directory-web-url must have a valid public hostname".to_owned())?;
    if is_loopback_host(&host) || host.ends_with(".local") {
        return Err("--directory-web-url must be a public hostname (not localhost or .local)".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn split_callsign_ssid(full_call: &str) -> Option<(String, u8)> {
    let cleaned = full_call.trim().to_ascii_uppercase();
    if cleaned.is_empty() {
        return None;
    }
    if let Some((base, suf)) = cleaned.rsplit_once('-') {
        if let Ok(ssid) = suf.parse::<u8>() {
            if ssid <= 15 && !base.is_empty() {
                return Some((base.to_owned(), ssid));
            }
        }
    }
    Some((cleaned, 0))
}

/// Extract the clean telemetry JSON object expected by `ohfd.org`'s `POST /api/v1/spot`.
pub fn format_directory_telemetry(ev: &OhfdDecodeEvent) -> Option<Value> {
    let src = ev.payload.as_object()?;
    let mut out = Map::new();
    match ev.schema {
        0 => {
            if let Some(tag) = src.get("tag").and_then(Value::as_str) {
                let t = tag.trim();
                if !t.is_empty() {
                    out.insert("tag".into(), json!(t));
                }
            }
        }
        1 => {
            if let Some(v) = src.get("altitude_m").and_then(Value::as_i64) {
                out.insert("altitude_m".into(), json!(v));
            }
            if let Some(v) = src.get("temp_c").and_then(Value::as_i64) {
                out.insert("temp_c".into(), json!(v));
            }
            if let Some(mv) = src.get("voltage_mv").and_then(Value::as_f64) {
                let volts = (mv / 10.0).round() / 100.0;
                out.insert("voltage_v".into(), json!(volts));
            }
            if let Some(v) = src.get("speed_kt").and_then(Value::as_i64) {
                out.insert("speed_kt".into(), json!(v));
            }
            if let Some(v) = src.get("gps_live").and_then(Value::as_bool) {
                out.insert("gps_live".into(), json!(v));
            }
            if let Some(v) = src.get("gps_even_sec").and_then(Value::as_u64) {
                out.insert("gps_even_sec".into(), json!(v));
            }
            if src.get("gps_stale").and_then(Value::as_bool) == Some(true) {
                out.insert("gps_stale".into(), json!(true));
            }
            if let Some(v) = src.get("grid8_suffix").and_then(Value::as_u64) {
                out.insert("grid8_suffix".into(), json!(v));
            }
        }
        2 => {
            if let Some(v) = src.get("voltage_v").and_then(Value::as_f64) {
                out.insert("voltage_v".into(), json!((v * 10.0).round() / 10.0));
            }
            if let Some(v) = src.get("temp_c").and_then(Value::as_f64) {
                out.insert("temp_c".into(), json!((v * 10.0).round() / 10.0));
            }
            if let Some(v) = src.get("pressure_hpa").and_then(Value::as_i64) {
                out.insert("pressure_hpa".into(), json!(v));
            }
            if let Some(v) = src.get("humidity_pct").and_then(Value::as_i64) {
                out.insert("humidity_pct".into(), json!(v));
            }
            if let Some(v) = src.get("wind_kt").and_then(Value::as_i64) {
                out.insert("wind_kt".into(), json!(v));
            }
            if let Some(v) = src.get("alarm_flags").and_then(Value::as_u64) {
                out.insert("alarm_flags".into(), json!(v));
            }
        }
        3 => {
            if let Some(ch) = src.get("ch").and_then(Value::as_array) {
                if ch.len() == 4 {
                    out.insert("channels".into(), Value::Array(ch.clone()));
                }
            }
        }
        4 => {
            if let Some(c) = src.get("category").and_then(Value::as_u64) {
                out.insert("category".into(), json!(c));
            }
            if let Some(txt) = src.get("text").and_then(Value::as_str) {
                let t = txt.trim();
                if !t.is_empty() {
                    out.insert("text".into(), json!(t));
                }
            }
        }
        5 => {
            if let Some(v) = src.get("freq_hz").and_then(Value::as_u64) {
                out.insert("freq_hz".into(), json!(v));
            }
            if let Some(v) = src.get("band").and_then(Value::as_str) {
                out.insert("band".into(), json!(v));
            }
            if let Some(v) = src.get("mode").and_then(Value::as_str) {
                out.insert("mode".into(), json!(v));
            }
            if let Some(v) = src
                .get("activity")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                out.insert("activity".into(), json!(v));
            }
            if let Some(v) = src.get("activity_ref").and_then(Value::as_u64) {
                out.insert("activity_ref".into(), json!(v));
            }
        }
        6 => {
            if let Some(v) = src.get("course_deg").and_then(Value::as_u64) {
                out.insert("course_deg".into(), json!(v));
            }
            if let Some(v) = src.get("speed_kt").and_then(Value::as_i64) {
                out.insert("speed_kt".into(), json!(v));
            }
            if let Some(v) = src.get("voltage_v").and_then(Value::as_f64) {
                out.insert("voltage_v".into(), json!((v * 10.0).round() / 10.0));
            } else if let Some(mv) = src.get("voltage_mv").and_then(Value::as_f64) {
                let volts = (mv / 100.0).round() / 10.0;
                out.insert("voltage_v".into(), json!(volts));
            }
            if let Some(v) = src.get("temp_c").and_then(Value::as_i64) {
                out.insert("temp_c".into(), json!(v));
            }
            if let Some(v) = src.get("check_in_status").and_then(Value::as_u64) {
                out.insert("check_in_status".into(), json!(v));
            }
            if let Some(v) = src
                .get("check_in_status_label")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "NONE")
            {
                out.insert("check_in_status_label".into(), json!(v));
            }
            if let Some(v) = src.get("lat_sub7").and_then(Value::as_u64) {
                out.insert("lat_sub7".into(), json!(v));
            }
            if let Some(v) = src.get("lon_sub7").and_then(Value::as_u64) {
                out.insert("lon_sub7".into(), json!(v));
            }
        }
        7 => {
            if let Some(sub) = src.get("sub_id").and_then(Value::as_u64) {
                out.insert("sub_id".into(), json!(sub));
                if let Some(k) = src.get("kind").and_then(Value::as_str) {
                    out.insert("kind".into(), json!(k));
                }
                match sub {
                    0 => {
                        if let Some(v) = src.get("target_call").and_then(Value::as_str) {
                            out.insert("target_call".into(), json!(v));
                        }
                        if let Some(v) = src.get("reason").and_then(Value::as_u64) {
                            out.insert("reason".into(), json!(v));
                        }
                        if let Some(v) = src.get("reason_label").and_then(Value::as_str) {
                            out.insert("reason_label".into(), json!(v));
                        }
                    }
                    1 => {
                        if let Some(v) = src.get("severity").and_then(Value::as_u64) {
                            out.insert("severity".into(), json!(v));
                        }
                        if let Some(v) = src.get("needs_mask").and_then(Value::as_u64) {
                            out.insert("needs_mask".into(), json!(v));
                        }
                        if let Some(v) = src.get("headcount_bucket").and_then(Value::as_u64) {
                            out.insert("headcount_bucket".into(), json!(v));
                        }
                        if let Some(v) = src.get("battery_v").and_then(Value::as_f64) {
                            out.insert("battery_v".into(), json!((v * 10.0).round() / 10.0));
                        }
                        if let Some(v) = src.get("net_freq_hz").and_then(Value::as_u64) {
                            out.insert("net_freq_hz".into(), json!(v));
                        }
                        if let Some(v) = src.get("net_band").and_then(Value::as_str) {
                            out.insert("net_band".into(), json!(v));
                        }
                        if let Some(v) = src.get("net_mode_label").and_then(Value::as_str) {
                            out.insert("net_mode_label".into(), json!(v));
                        }
                    }
                    2 => {
                        if let Some(v) = src.get("call_suffix").and_then(Value::as_str) {
                            out.insert("call_suffix".into(), json!(v));
                        }
                        if let Some(v) = src.get("caps").and_then(Value::as_u64) {
                            out.insert("caps".into(), json!(v));
                        }
                        if let Some(v) = src.get("aux11").and_then(Value::as_u64) {
                            out.insert("aux11".into(), json!(v));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

/// Build the `POST /api/v1/heartbeat` JSON payload. Returns `None` if no valid dial or band is known yet.
#[allow(clippy::too_many_arguments)]
pub fn format_directory_heartbeat(
    callsign: &str,
    grid: &str,
    bands: &[String],
    dials_hz: &[u64],
    software: &str,
    rig: &str,
    antenna: &str,
    web_url: &str,
    spots_24h: usize,
    token: Option<&str>,
) -> Option<Value> {
    let valid_dials: Vec<u64> = dials_hz
        .iter()
        .copied()
        .filter(|&hz| (1_800_000..=71_000_000).contains(&hz))
        .collect();
    if bands.is_empty() && valid_dials.is_empty() {
        return None;
    }
    let mut obj = Map::new();
    obj.insert("callsign".into(), json!(callsign));
    obj.insert("grid".into(), json!(grid));
    if !bands.is_empty() {
        obj.insert("bands".into(), json!(bands));
    }
    if !valid_dials.is_empty() {
        obj.insert("dials_hz".into(), json!(valid_dials));
    }
    obj.insert("software".into(), json!(software));
    if !rig.is_empty() {
        obj.insert("rig".into(), json!(rig));
    }
    if !antenna.is_empty() {
        obj.insert("antenna".into(), json!(antenna));
    }
    if !web_url.is_empty() {
        obj.insert("web_url".into(), json!(web_url));
    }
    obj.insert("spots_24h".into(), json!(spots_24h));
    if let Some(tok) = token {
        if !tok.is_empty() {
            obj.insert("token".into(), json!(tok));
        }
    }
    Some(Value::Object(obj))
}

/// Build the `POST /api/v1/spot` JSON payload from a decoded `OhfdDecodeEvent`.
/// Returns `None` if mandatory fields (`rf_freq_hz`, valid `tx_call`/`rx_call`, valid `rx_grid`) are missing.
pub fn format_directory_spot(
    ev: &OhfdDecodeEvent,
    rx_call: &str,
    rx_grid: &str,
) -> Option<Value> {
    format_directory_spot_with_token(ev, rx_call, rx_grid, None)
}

/// Build the `POST /api/v1/spot` JSON payload, optionally attaching the station ownership
/// `token` (`OHF_DIRECTORY_TOKEN`) for cryptographic dual-stack / roaming skimmer authentication.
pub fn format_directory_spot_with_token(
    ev: &OhfdDecodeEvent,
    rx_call: &str,
    rx_grid: &str,
    token: Option<&str>,
) -> Option<Value> {
    let freq_hz = ev
        .rf_freq_hz
        .filter(|f| f.is_finite() && (1_800_000.0..=71_000_000.0).contains(f))?
        .round() as u64;
    if !ev.snr_2500_db.is_finite() || !(-45.0..=60.0).contains(&ev.snr_2500_db) {
        return None;
    }
    let (tx_call, tx_ssid) = split_callsign_ssid(&ev.full_callsign)?;
    let (_, tx_base) = extract_base_call(&tx_call)?;
    if !is_valid_callsign(&tx_base) {
        return None;
    }
    let (rx_full, rx_base) = extract_base_call(rx_call)?;
    if !is_valid_callsign(&rx_base) {
        return None;
    }
    let rx_grid_norm = normalize_grid(rx_grid);
    if rx_grid_norm.is_empty() {
        return None;
    }

    let mut obj = Map::new();
    obj.insert("tx_call".into(), json!(tx_call));
    obj.insert("tx_ssid".into(), json!(tx_ssid));
    if let Some(ref g) = ev.grid {
        let g_norm = normalize_grid(g);
        if !g_norm.is_empty() {
            obj.insert("tx_grid".into(), json!(g_norm));
        }
    }
    if let Some(pwr) = ev.power_dbm {
        obj.insert("tx_pwr_dbm".into(), json!(pwr));
    }
    obj.insert("tier".into(), json!(ev.mode));
    obj.insert("schema_id".into(), json!(ev.schema));
    if let Some(telem) = format_directory_telemetry(ev) {
        obj.insert("telemetry".into(), telem);
    }
    obj.insert("rx_call".into(), json!(rx_full));
    obj.insert("rx_grid".into(), json!(rx_grid_norm));
    obj.insert("freq_hz".into(), json!(freq_hz));
    obj.insert("snr_db".into(), json!((ev.snr_2500_db * 10.0).round() / 10.0));
    obj.insert("ts_utc".into(), json!(ev.ts_utc));
    if let Some(tok) = token {
        let t = tok.trim();
        if t.len() >= 8 && t.len() <= 128 {
            obj.insert("token".into(), json!(t));
        }
    }
    Some(Value::Object(obj))
}

/// Leased closed-loop RF Spot-ACK item returned by `POST /api/v1/ack/claim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotAckItem {
    pub id: u64,
    pub target_call: String,
    /// Schema 7.0 3-bit reason code; gateway only accepts ACK outcomes `4..=7`
    /// (`4=SPOT_OK`, `5=SPOT_REJECTED`, `6=CHECKIN_OK`, `7=EMCOMM_ACK`).
    pub reason: u8,
    pub reason_label: String,
    pub band: String,
    pub reference: Option<String>,
    pub expires_ts: u64,
    pub lease_until_ts: u64,
}

/// Validate a directory base URL (HTTPS required for non-loopback; no userinfo/query/fragments).
pub fn validate_directory_base_url(raw: &str) -> Result<String, String> {
    normalize_base_url(raw)
}

/// Claim at most one pending closed-loop Spot-ACK from `POST <base_url>/api/v1/ack/claim`
/// for `band`, strictly authenticating with `OHF_DIRECTORY_TOKEN` and validating every
/// returned RF field before returning it to the transmitter.
pub fn claim_spot_ack(
    transport: &mut dyn HttpPostTransport,
    base_url: &str,
    callsign: &str,
    token: &str,
    band: &str,
) -> Result<Option<SpotAckItem>, String> {
    let base = normalize_base_url(base_url)?;
    let url = format!("{base}/api/v1/ack/claim");
    let body = json!({
        "callsign": callsign.trim().to_ascii_uppercase(),
        "token": token.trim(),
        "band": band.trim().to_ascii_lowercase(),
    })
    .to_string();
    let resp_str = transport.post_json_response(&url, &body)?;
    let v: Value = serde_json::from_str(&resp_str)
        .map_err(|e| format!("invalid JSON from /api/v1/ack/claim: {e}"))?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        let err = v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("claim rejected");
        return Err(err.to_owned());
    }
    let Some(ack_obj) = v.get("ack").and_then(Value::as_object) else {
        return Ok(None);
    };
    let id = ack_obj
        .get("id")
        .and_then(Value::as_u64)
        .filter(|&x| x > 0)
        .ok_or_else(|| "ack claim missing valid id".to_owned())?;
    let target_call = ack_obj
        .get("target_call")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 6
                && s != "N0CALL"
                && s.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                && s.bytes().any(|b| b.is_ascii_digit())
                && s.bytes().any(|b| b.is_ascii_uppercase())
        })
        .ok_or_else(|| "ack claim returned invalid Schema 7.0 target_call".to_owned())?;
    let reason = ack_obj
        .get("reason")
        .and_then(Value::as_u64)
        .and_then(|r| u8::try_from(r).ok())
        .filter(|&r| (4..=7).contains(&r))
        .ok_or_else(|| "ack claim returned unsupported Schema 7.0 reason (expected 4..=7)".to_owned())?;
    let ack_band = ack_obj
        .get("band")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if ack_band != band.trim().to_ascii_lowercase() {
        return Err(format!(
            "ack claim band mismatch: requested '{}', server returned '{}'",
            band, ack_band
        ));
    }
    let reason_label = ack_obj
        .get("reason_label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let reference = ack_obj
        .get("reference")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let expires_ts = ack_obj.get("expires_ts").and_then(Value::as_u64).unwrap_or(0);
    let lease_until_ts = ack_obj
        .get("lease_until_ts")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok(Some(SpotAckItem {
        id,
        target_call,
        reason,
        reason_label,
        band: ack_band,
        reference,
        expires_ts,
        lease_until_ts,
    }))
}

/// Report transmission outcome (`"sent"`, `"failed"`, or `"skipped"`) to `POST <base_url>/api/v1/ack/complete`.
pub fn complete_spot_ack(
    transport: &mut dyn HttpPostTransport,
    base_url: &str,
    callsign: &str,
    token: &str,
    ack_id: u64,
    outcome: &str,
    detail: Option<&str>,
) -> Result<(), String> {
    let base = normalize_base_url(base_url)?;
    let url = format!("{base}/api/v1/ack/complete");
    let mut obj = Map::new();
    obj.insert("callsign".into(), json!(callsign.trim().to_ascii_uppercase()));
    obj.insert("token".into(), json!(token.trim()));
    obj.insert("ack_id".into(), json!(ack_id));
    obj.insert("outcome".into(), json!(outcome));
    if let Some(d) = detail {
        let trimmed = d.trim();
        if !trimmed.is_empty() {
            let capped: String = trimmed.chars().take(160).collect();
            obj.insert("detail".into(), json!(capped));
        }
    }
    let body = Value::Object(obj).to_string();
    transport.post_json(&url, &body)
}

enum DirMsg {
    Spot(Box<OhfdDecodeEvent>),
    Shutdown,
}

/// Non-blocking background OHFD directory heartbeat & spot uploader.
pub struct OhfdDirectoryClient {
    tx: mpsc::SyncSender<DirMsg>,
    draining: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Mutex<Option<thread::JoinHandle<()>>>,
    base_url: String,
}

impl OhfdDirectoryClient {
    /// Validate config and start the background directory client using OS `curl`.
    pub fn start(cfg: DirectoryConfig) -> Result<Self, String> {
        let ua = format!("open-hf-2800/{}", env!("CARGO_PKG_VERSION"));
        let transport = Box::new(CurlHttpPostTransport::new(&ua, CURL_TIMEOUT_SEC));
        Self::start_with_transport(cfg, transport, true)
    }

    /// Start with a custom `HttpPostTransport` (for offline unit tests).
    pub fn start_with_transport(
        mut cfg: DirectoryConfig,
        mut transport: Box<dyn HttpPostTransport>,
        clamp_interval: bool,
    ) -> Result<Self, String> {
        let base_url = normalize_base_url(&cfg.base_url)?;
        if cfg.simulated_udp_block && is_public_directory_url(&base_url) {
            return Err(format!(
                "refusing live directory upload to public '{base_url}' under simulated --backend udp"
            ));
        }
        let (rx_call, rx_base) = extract_base_call(&cfg.rx_callsign)
            .filter(|(_, base)| is_valid_callsign(base))
            .ok_or_else(|| {
                format!(
                    "--directory-url requires a valid callsign (got '{}'; placeholder N0CALL is rejected)",
                    cfg.rx_callsign
                )
            })?;
        let _ = rx_base;
        let rx_grid = normalize_grid(&cfg.rx_grid);
        if rx_grid.is_empty() {
            return Err(format!(
                "--directory-url requires a valid 4- or 6-char Maidenhead grid (got '{}')",
                cfg.rx_grid
            ));
        }
        let web_url = validate_optional_web_url(&cfg.web_url)?;
        if let Some(ref tok) = cfg.token {
            if tok.len() < 8 || tok.len() > 128 {
                return Err(
                    "OHF_DIRECTORY_TOKEN must be 8..=128 characters if set".to_owned(),
                );
            }
        }
        let hb_interval = if clamp_interval {
            Duration::from_secs(
                cfg.heartbeat_interval
                    .as_secs()
                    .clamp(MIN_HEARTBEAT_SEC, MAX_HEARTBEAT_SEC),
            )
        } else {
            cfg.heartbeat_interval.max(Duration::from_millis(5))
        };

        cfg.base_url = base_url.clone();
        cfg.rx_callsign = rx_call;
        cfg.rx_grid = rx_grid;
        cfg.web_url = web_url;

        let (tx, rx) = mpsc::sync_channel::<DirMsg>(DIRECTORY_QUEUE_CAP);
        let draining = Arc::new(AtomicBool::new(false));
        let draining_bg = Arc::clone(&draining);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);

        let hb_url = format!("{base_url}/api/v1/heartbeat");
        let spot_url = format!("{base_url}/api/v1/spot");
        let enforce_canonical_spots =
            is_public_directory_url(&base_url) || cfg.dial_source.is_some();

        let handle = thread::Builder::new()
            .name("ohf-directory".into())
            .spawn(move || {
                let mut recent_spots: VecDeque<Instant> = VecDeque::new();
                // Track last *successfully* sent heartbeat `(when, dials_hz)` so QSY onto a
                // canonical Narrow OHFD frequency triggers an immediate heartbeat while Wide /
                // non-OHFD frequencies stay silent, and transient failures retry after backoff.
                let mut last_sent_hb: Option<(Instant, Vec<u64>)> = None;
                let mut retry_after: Option<Instant> = None;
                let band_change_cooldown = if clamp_interval {
                    Duration::from_secs(QSY_BAND_CHANGE_COOLDOWN_SEC).min(hb_interval)
                } else {
                    hb_interval
                };
                let retry_backoff = if clamp_interval {
                    Duration::from_secs(60).min(hb_interval)
                } else {
                    hb_interval
                };
                let poll_step = if clamp_interval {
                    Duration::from_secs(5)
                } else {
                    hb_interval.min(Duration::from_millis(25))
                };
                let mut next_poll = Instant::now();

                let prune_spots = |q: &mut VecDeque<Instant>, now: Instant| {
                    let day = Duration::from_secs(86_400);
                    while q.front().is_some_and(|t| now.duration_since(*t) > day) {
                        q.pop_front();
                    }
                };

                let resolve_call = |cfg: &DirectoryConfig| -> String {
                    if let Some(ref src) = cfg.callsign_source {
                        let live = src();
                        if let Some((full, base)) = extract_base_call(&live) {
                            if is_valid_callsign(&base) {
                                return full;
                            }
                        }
                    }
                    cfg.rx_callsign.clone()
                };

                let resolve_dials = |cfg: &DirectoryConfig| -> Vec<u64> {
                    if let Some(ref src) = cfg.dials_source {
                        let mut v = src();
                        v.sort_unstable();
                        v.dedup();
                        return v;
                    }
                    if let Some(ref src) = cfg.dial_source {
                        return match src() {
                            Some(hz) => vec![hz],
                            None => Vec::new(),
                        };
                    }
                    cfg.dials_hz.clone()
                };

                loop {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let is_draining = draining_bg.load(Ordering::Acquire);
                    let now = Instant::now();
                    let allow_hb = !is_draining || (last_sent_hb.is_none() && retry_after.is_none());
                    if allow_hb && now >= next_poll {
                        prune_spots(&mut recent_spots, now);
                        let dials = resolve_dials(&cfg);
                        let has_target = !dials.is_empty() || !cfg.bands.is_empty();
                        let backoff_ok = retry_after.is_none_or(|t| now >= t);
                        let should_send = if !has_target || !backoff_ok {
                            false
                        } else {
                            match &last_sent_hb {
                                None => true,
                                Some((last_t, last_dials)) => {
                                    let elapsed = now.saturating_duration_since(*last_t);
                                    if elapsed >= hb_interval {
                                        true
                                    } else {
                                        *last_dials != dials && elapsed >= band_change_cooldown
                                    }
                                }
                            }
                        };
                        if should_send {
                            let call = resolve_call(&cfg);
                            if let Some(payload) = format_directory_heartbeat(
                                &call,
                                &cfg.rx_grid,
                                &cfg.bands,
                                &dials,
                                &cfg.software,
                                &cfg.rig,
                                &cfg.antenna,
                                &cfg.web_url,
                                recent_spots.len(),
                                cfg.token.as_deref(),
                            ) {
                                let body = payload.to_string();
                                match transport.post_json(&hb_url, &body) {
                                    Ok(()) => {
                                        last_sent_hb = Some((Instant::now(), dials));
                                        retry_after = None;
                                    }
                                    Err(e) => {
                                        eprintln!(
                                            "[ohf-directory] heartbeat to {hb_url} failed: {e}"
                                        );
                                        retry_after = Some(Instant::now() + retry_backoff);
                                    }
                                }
                            }
                        }
                        next_poll = Instant::now() + poll_step;
                    }

                    let msg = if is_draining {
                        match rx.try_recv() {
                            Ok(m) => Ok(m),
                            Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                                break;
                            }
                        }
                    } else {
                        let wait = next_poll
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(250));
                        rx.recv_timeout(wait)
                    };

                    match msg {
                        Ok(DirMsg::Spot(ev)) => {
                            let canonical_ok = !enforce_canonical_spots
                                || (ev.rf_freq_hz.is_some_and(is_canonical_ohfd_spot_rf_freq)
                                    && (cfg.dial_source.is_none()
                                        || !resolve_dials(&cfg).is_empty()));
                            if !canonical_ok {
                                continue;
                            }
                            let call = resolve_call(&cfg);
                            let Some(payload) = format_directory_spot_with_token(
                                &ev,
                                &call,
                                &cfg.rx_grid,
                                cfg.token.as_deref(),
                            ) else {
                                continue;
                            };
                            let now_s = Instant::now();
                            prune_spots(&mut recent_spots, now_s);
                            recent_spots.push_back(now_s);
                            if cfg.report_spots {
                                let body = payload.to_string();
                                if let Err(e) = transport.post_json(&spot_url, &body) {
                                    eprintln!("[ohf-directory] spot post to {spot_url} failed: {e}");
                                }
                            }
                        }
                        Ok(DirMsg::Shutdown) => break,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }

                let (lock, cv) = &*done_bg;
                let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
                *finished = true;
                cv.notify_all();
            })
            .map_err(|e| format!("failed to spawn ohf-directory thread: {e}"))?;

        Ok(Self {
            tx,
            draining,
            stop_flag,
            done,
            handle: Mutex::new(Some(handle)),
            base_url,
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Enqueue a decoded OHFD event for directory spot reporting (never blocks audio).
    pub fn submit_spot(&self, ev: OhfdDecodeEvent) {
        if self.draining.load(Ordering::Acquire) || self.stop_flag.load(Ordering::Relaxed) {
            return;
        }
        let _ = self.tx.try_send(DirMsg::Spot(Box::new(ev)));
    }

    /// Gracefully drain queued heartbeats/spots up to `timeout`, then stop without ever deadlocking.
    pub fn drain_and_stop(&self, timeout: Duration) {
        self.draining.store(true, Ordering::Release);
        let _ = self.tx.try_send(DirMsg::Shutdown);

        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.done;
        let mut finished = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let (guard, res) = cv
                .wait_timeout(finished, rem)
                .unwrap_or_else(|e| e.into_inner());
            finished = guard;
            if res.timed_out() {
                break;
            }
        }
        let is_done = *finished;
        drop(finished);

        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if is_done {
                let _ = h.join();
            }
        }
    }
}

impl Drop for OhfdDirectoryClient {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.tx.try_send(DirMsg::Shutdown);
        if let Some(h) = self.handle.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc as std_mpsc;

    struct MockTransport {
        tx: std_mpsc::Sender<(String, Value)>,
        delay: Duration,
    }

    impl HttpPostTransport for MockTransport {
        fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            let val: Value = serde_json::from_str(body_json).map_err(|e| e.to_string())?;
            let _ = self.tx.send((url.to_owned(), val));
            Ok(())
        }
    }

    fn sample_weather_event() -> OhfdDecodeEvent {
        OhfdDecodeEvent {
            ts_utc: "2026-12-23T18:50:00.000Z".into(),
            frame_start_utc: Some("2026-12-23T18:49:32Z".into()),
            reporter_callsign: "OK1HRA".into(),
            reporter_grid: "JO70".into(),
            mode: "OHFD30".into(),
            rf_freq_hz: Some(14_087_600.0),
            carrier_hz: 2600.0,
            snr_2500_db: -18.4,
            drift_hz_per_min: 0.2,
            decoder_stage: "BP".into(),
            full_callsign: "NT7S-2".into(),
            grid: Some("CN85kc".into()),
            power_dbm: Some(-10),
            seq: 1,
            schema: 2,
            payload: json!({
                "kind": "weather",
                "voltage_v": 4.8,
                "temp_c": 19,
                "pressure_hpa": 1016,
                "humidity_pct": 52,
                "wind_kt": 4,
                "alarm_flags": 0
            }),
            raw_hex: "00112233445566778899aabbccddee".into(),
        }
    }

    #[test]
    fn public_directory_url_detection_works() {
        assert!(is_public_directory_url("https://ohfd.org"));
        assert!(is_public_directory_url("https://ohfd.org."));
        assert!(is_public_directory_url("https://www.ohfd.org/"));
        assert!(is_public_directory_url("https://api.ohfd.org"));
        assert!(is_public_directory_url("https://a@ohfd.org"));
        assert!(is_public_directory_url("https://ohfd.org#frag"));
        assert!(!is_public_directory_url("http://127.0.0.1:8787"));
        assert!(!is_public_directory_url("https://my-ohfd.example.com"));

        // normalize_base_url rejects cleartext remote http://, userinfo, query, fragment, empty host
        assert!(normalize_base_url("https://ohfd.org/").is_ok());
        assert!(normalize_base_url("http://127.0.0.1:8787").is_ok());
        assert!(normalize_base_url("http://localhost:8787").is_ok());
        assert!(normalize_base_url("http://[::1]:8787").is_ok());
        assert!(normalize_base_url("http://ohfd.org").is_err());
        assert!(normalize_base_url("https://user:pass@ohfd.org").is_err());
        assert!(normalize_base_url("https://ohfd.org?x=1").is_err());
        assert!(normalize_base_url("https://ohfd.org#frag").is_err());
        assert!(normalize_base_url("https://").is_err());

        // validate_optional_web_url requires a valid public https:// host
        assert!(validate_optional_web_url("").is_ok());
        assert!(validate_optional_web_url("https://nt7s.com/sdr").is_ok());
        assert!(validate_optional_web_url("http://nt7s.com").is_err());
        assert!(validate_optional_web_url("https://localhost").is_err());
        assert!(validate_optional_web_url("https://127.0.0.1").is_err());
        assert!(validate_optional_web_url("https://[::1]").is_err());
        assert!(validate_optional_web_url("https://rig.local").is_err());
        assert!(validate_optional_web_url("https://").is_err());
    }

    #[test]
    fn heartbeat_and_spot_formatting_match_ohfd_org_api() {
        let hb = format_directory_heartbeat(
            "NT7S",
            "CN85kc",
            &["20m".into()],
            &[14_085_000],
            "ohfd-decode 0.6.1-beta.4",
            "KiwiSDR",
            "EFHW",
            "https://nt7s.com",
            5,
            Some("secret-token-123"),
        )
        .unwrap();
        assert_eq!(hb["callsign"], "NT7S");
        assert_eq!(hb["grid"], "CN85kc");
        assert_eq!(hb["dials_hz"][0], 14_085_000);
        assert_eq!(hb["spots_24h"], 5);
        assert_eq!(hb["token"], "secret-token-123");

        let spot = format_directory_spot(&sample_weather_event(), "OK1HRA", "JO70").unwrap();
        assert_eq!(spot["tx_call"], "NT7S");
        assert_eq!(spot["tx_ssid"], 2);
        assert_eq!(spot["tx_grid"], "CN85kc");
        assert_eq!(spot["tx_pwr_dbm"], -10);
        assert_eq!(spot["tier"], "OHFD30");
        assert_eq!(spot["schema_id"], 2);
        assert_eq!(spot["telemetry"]["voltage_v"], 4.8);
        assert_eq!(spot["telemetry"]["temp_c"], 19.0);
        assert_eq!(spot["telemetry"]["pressure_hpa"], 1016);
        assert_eq!(spot["rx_call"], "OK1HRA");
        assert_eq!(spot["rx_grid"], "JO70");
        assert_eq!(spot["freq_hz"], 14_087_600);
        assert_eq!(spot["snr_db"], -18.4);

        // Verify half-degree Weather temp_c, Schema 1 gps_even_sec, Schema 5 SelfSpot,
        // Schema 6 Check-In, and Schema 7.0 PageAck are preserved cleanly for ohfd.org.
        let mut wx_half = sample_weather_event();
        wx_half.payload = json!({
            "kind": "weather",
            "voltage_v": 12.8,
            "temp_c": -12.5,
            "pressure_hpa": 1052,
            "humidity_pct": 68,
            "wind_kt": 14,
            "alarm_flags": 5
        });
        let wx_telem = format_directory_telemetry(&wx_half).unwrap();
        assert_eq!(wx_telem["temp_c"], -12.5);
        assert_eq!(wx_telem["pressure_hpa"], 1052);

        let mut spot5 = sample_weather_event();
        spot5.schema = 5;
        spot5.payload = json!({
            "kind": "self_spot",
            "freq_hz": 14_062_300,
            "band": "20m",
            "mode": "CW",
            "activity": "US-4567",
            "activity_ref": 4567
        });
        let s5 = format_directory_telemetry(&spot5).unwrap();
        assert_eq!(s5["freq_hz"], 14_062_300);
        assert_eq!(s5["mode"], "CW");
        assert_eq!(s5["activity"], "US-4567");

        let mut pos6 = sample_weather_event();
        pos6.schema = 6;
        pos6.payload = json!({
            "kind": "precision_pos",
            "course_deg": 240,
            "speed_kt": 24,
            "voltage_v": 12.5,
            "temp_c": 20,
            "check_in_status": 2,
            "check_in_status_label": "CAMPED"
        });
        let s6 = format_directory_telemetry(&pos6).unwrap();
        assert_eq!(s6["voltage_v"], 12.5);
        assert_eq!(s6["check_in_status_label"], "CAMPED");

        let mut ctrl7 = sample_weather_event();
        ctrl7.schema = 7;
        ctrl7.payload = json!({
            "kind": "page_ack",
            "sub_id": 0,
            "target_call": "K7XYZ",
            "reason": 4,
            "reason_label": "SPOT_OK"
        });
        let s7 = format_directory_telemetry(&ctrl7).unwrap();
        assert_eq!(s7["sub_id"], 0);
        assert_eq!(s7["target_call"], "K7XYZ");
        assert_eq!(s7["reason_label"], "SPOT_OK");
    }

    #[test]
    fn client_rejects_placeholder_callsign_and_udp_sim_block() {
        let (tx, _rx) = std_mpsc::channel();
        let bad_call = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "https://ohfd.org".into(),
                rx_callsign: "N0CALL".into(),
                rx_grid: "CN85kc".into(),
                dials_hz: vec![14_085_000],
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport { tx: tx.clone(), delay: Duration::ZERO }),
            false,
        );
        assert!(bad_call.is_err());

        let udp_blocked = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "https://ohfd.org".into(),
                rx_callsign: "NT7S".into(),
                rx_grid: "CN85kc".into(),
                dials_hz: vec![14_085_000],
                simulated_udp_block: true,
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport { tx, delay: Duration::ZERO }),
            false,
        );
        assert!(udp_blocked.is_err());
    }

    #[test]
    fn client_sends_heartbeat_and_spot_and_drains_cleanly() {
        let (tx, rx) = std_mpsc::channel();
        let client = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "https://ohfd.org/".into(),
                rx_callsign: "OK1HRA".into(),
                rx_grid: "JO70".into(),
                dials_hz: vec![14_085_000],
                rig: "IonoSpotter".into(),
                heartbeat_interval: Duration::from_secs(60),
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport { tx, delay: Duration::ZERO }),
            false,
        )
        .unwrap();

        client.submit_spot(sample_weather_event());
        client.drain_and_stop(Duration::from_secs(5));

        let mut posts = Vec::new();
        while let Ok(item) = rx.try_recv() {
            posts.push(item);
        }
        assert_eq!(posts.len(), 2);
        assert_eq!(posts[0].0, "https://ohfd.org/api/v1/heartbeat");
        assert_eq!(posts[0].1["callsign"], "OK1HRA");
        assert_eq!(posts[1].0, "https://ohfd.org/api/v1/spot");
        assert_eq!(posts[1].1["tx_call"], "NT7S");
        assert_eq!(posts[1].1["tx_ssid"], 2);
    }

    #[test]
    fn drain_and_stop_respects_timeout_on_blocking_transport() {
        let (tx, _rx) = std_mpsc::channel();
        let client = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "http://127.0.0.1:8787".into(),
                rx_callsign: "NT7S".into(),
                rx_grid: "CN85kc".into(),
                dials_hz: vec![14_085_000],
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport {
                tx,
                delay: Duration::from_secs(5),
            }),
            false,
        )
        .unwrap();

        let t0 = Instant::now();
        client.drain_and_stop(Duration::from_millis(120));
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "drain_and_stop must return promptly when transport blocks"
        );
    }

    #[test]
    fn canonical_ohfd_rx_freq_matches_narrow_and_rejects_wide_and_other() {
        // Every canonical Narrow calling frequency at 2600 Hz center must match
        for &(band, dial_hz) in CANONICAL_OHFD_DIALS_HZ {
            assert_eq!(
                canonical_ohfd_band_for_rx_freq(dial_hz, 2600.0),
                Some((band, dial_hz)),
                "canonical narrow dial {dial_hz} ({band}) must match"
            );
            assert!(is_canonical_ohfd_rx_freq(dial_hz, 2600.0));
        }
        // Small VFO trim (+100 Hz) or shifted IF center landing on 14.0876 MHz RF still matches
        assert!(is_canonical_ohfd_rx_freq(14_085_100, 2600.0));
        assert!(is_canonical_ohfd_rx_freq(14_086_100, 1500.0));

        // Wide calling frequencies, FT8, WSPR, SSB, and off-frequency dials must be rejected
        for wide_or_other in [
            1_845_000,  // 160m Wide
            3_581_000,  // 80m Wide
            5_357_000,  // 60m Wide/FT8
            7_058_000,  // 40m Wide (R1)
            7_088_000,  // 40m Wide (US)
            14_074_000, // 20m FT8
            14_095_600, // 20m WSPR
            14_145_000, // 20m Wide
            21_165_000, // 15m Wide
            28_110_000, // 10m Wide
            50_330_000, // 6m Wide
            14_085_500, // 500 Hz off Narrow
        ] {
            assert!(
                !is_canonical_ohfd_rx_freq(wide_or_other, 2600.0),
                "non-OHFD dial {wide_or_other} must NOT match canonical OHFD"
            );
        }
    }

    #[test]
    fn dynamic_dial_source_suppresses_heartbeats_on_wide_and_fires_on_narrow_qsy() {
        use std::sync::atomic::AtomicU64;

        let (tx, rx) = std_mpsc::channel();
        // Start tuned to 20m Wide (14.145 MHz) — not an OHFD frequency
        let live_dial = Arc::new(AtomicU64::new(14_145_000));
        let dial_reader = Arc::clone(&live_dial);

        let client = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "https://ohfd.org".into(),
                rx_callsign: "NT7S".into(),
                rx_grid: "CN85kc".into(),
                heartbeat_interval: Duration::from_millis(60),
                dial_source: Some(Arc::new(move || {
                    let hz = dial_reader.load(Ordering::Relaxed);
                    is_canonical_ohfd_rx_freq(hz, 2600.0).then_some(hz)
                })),
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport {
                tx,
                delay: Duration::ZERO,
            }),
            false,
        )
        .unwrap();

        // While on 20m Wide, zero heartbeats should be sent
        thread::sleep(Duration::from_millis(90));
        assert!(
            rx.try_recv().is_err(),
            "no heartbeat may be sent while tuned to 20m Wide (14.145 MHz)"
        );

        // QSY to 20m Narrow (14.085 MHz) -> heartbeat fires promptly
        live_dial.store(14_085_000, Ordering::Relaxed);
        let (url, body) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("expected heartbeat after QSY onto 20m Narrow");
        assert_eq!(url, "https://ohfd.org/api/v1/heartbeat");
        assert_eq!(body["dials_hz"][0], 14_085_000);

        // QSY back off to 40m Wide (7.088 MHz) -> no further heartbeats OR spots after any in-flight one
        live_dial.store(7_088_000, Ordering::Relaxed);
        thread::sleep(Duration::from_millis(40));
        while rx.try_recv().is_ok() {}

        // A Wide-frequency spot (or stale decode while tuned to Wide) must NOT be uploaded
        let mut wide_spot = sample_weather_event();
        wide_spot.rf_freq_hz = Some(14_147_600.0);
        client.submit_spot(wide_spot);
        client.submit_spot(sample_weather_event()); // even canonical rf_freq is gated while dial_source is Wide

        thread::sleep(Duration::from_millis(120));
        assert!(
            rx.try_recv().is_err(),
            "heartbeats and spots must stop after QSY off Narrow onto Wide"
        );

        client.drain_and_stop(Duration::from_secs(2));
    }

    #[test]
    fn non_finite_snr_is_rejected_and_transient_hb_failure_retries() {
        let mut bad_snr = sample_weather_event();
        bad_snr.snr_2500_db = f64::NAN;
        assert!(format_directory_spot(&bad_snr, "OK1HRA", "JO70").is_none());
        bad_snr.snr_2500_db = f64::INFINITY;
        assert!(format_directory_spot(&bad_snr, "OK1HRA", "JO70").is_none());

        struct FlakyTransport {
            attempts: Arc<std::sync::atomic::AtomicUsize>,
            tx: std_mpsc::Sender<String>,
        }
        impl HttpPostTransport for FlakyTransport {
            fn post_json(&mut self, url: &str, _body_json: &str) -> Result<(), String> {
                let n = self.attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    Err("transient DNS failure".into())
                } else {
                    let _ = self.tx.send(url.to_owned());
                    Ok(())
                }
            }
        }

        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (tx, rx) = std_mpsc::channel();
        let client = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "https://ohfd.org".into(),
                rx_callsign: "NT7S".into(),
                rx_grid: "CN85kc".into(),
                dials_hz: vec![14_085_000],
                heartbeat_interval: Duration::from_millis(30),
                ..DirectoryConfig::default()
            },
            Box::new(FlakyTransport {
                attempts: Arc::clone(&attempts),
                tx,
            }),
            false,
        )
        .unwrap();

        let ok_url = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("heartbeat must retry and succeed after transient failure");
        assert_eq!(ok_url, "https://ohfd.org/api/v1/heartbeat");
        assert!(attempts.load(Ordering::SeqCst) >= 2);
        client.drain_and_stop(Duration::from_secs(2));
    }

    #[test]
    fn drain_and_stop_exits_promptly_even_when_spot_queue_was_full() {
        let (tx, rx) = std_mpsc::channel();
        let client = OhfdDirectoryClient::start_with_transport(
            DirectoryConfig {
                base_url: "http://127.0.0.1:8787".into(),
                rx_callsign: "NT7S".into(),
                rx_grid: "CN85kc".into(),
                dials_hz: vec![14_085_000],
                heartbeat_interval: Duration::from_secs(600),
                ..DirectoryConfig::default()
            },
            Box::new(MockTransport {
                tx,
                delay: Duration::from_millis(1),
            }),
            false,
        )
        .unwrap();

        for _ in 0..160 {
            client.submit_spot(sample_weather_event());
        }
        let t0 = Instant::now();
        client.drain_and_stop(Duration::from_secs(5));
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "drain_and_stop must exit via draining flag once queued items finish, not wait out timeout"
        );
        let mut count = 0;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        assert!(count >= 1, "expected queued items to drain before stopping");
    }

    #[test]
    fn format_directory_spot_with_token_attaches_valid_token_only() {
        let ev = sample_weather_event();
        let no_tok = format_directory_spot(&ev, "NT7S", "CN85kc").unwrap();
        assert!(no_tok.get("token").is_none());

        let with_tok =
            format_directory_spot_with_token(&ev, "NT7S", "CN85kc", Some("secret-token-1234"))
                .unwrap();
        assert_eq!(with_tok["token"], json!("secret-token-1234"));

        let short_tok =
            format_directory_spot_with_token(&ev, "NT7S", "CN85kc", Some("short")).unwrap();
        assert!(short_tok.get("token").is_none());
    }

    #[test]
    fn claim_and_complete_spot_ack_validate_fields_strictly() {
        struct CannedTransport {
            response: String,
            last_url: String,
            last_body: String,
        }
        impl HttpPostTransport for CannedTransport {
            fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String> {
                self.last_url = url.to_owned();
                self.last_body = body_json.to_owned();
                Ok(())
            }
            fn post_json_response(&mut self, url: &str, body_json: &str) -> Result<String, String> {
                self.last_url = url.to_owned();
                self.last_body = body_json.to_owned();
                Ok(self.response.clone())
            }
        }

        // 1) Valid SPOT_OK claim
        let mut tr = CannedTransport {
            response: json!({
                "ok": true,
                "ack": {
                    "id": 42,
                    "target_call": "NT7S",
                    "reason": 4,
                    "reason_label": "SPOT_OK",
                    "band": "20m",
                    "reference": "US-3186",
                    "expires_ts": 2000,
                    "lease_until_ts": 1900
                }
            })
            .to_string(),
            last_url: String::new(),
            last_body: String::new(),
        };
        let item = claim_spot_ack(&mut tr, "https://ohfd.org", "K7GW", "tok-12345678", "20m")
            .unwrap()
            .expect("expected valid ack");
        assert_eq!(item.id, 42);
        assert_eq!(item.target_call, "NT7S");
        assert_eq!(item.reason, 4);
        assert_eq!(tr.last_url, "https://ohfd.org/api/v1/ack/claim");

        // 2) Reject non-ACK reason code (0=QSO_REQ)
        tr.response = json!({
            "ok": true,
            "ack": { "id": 43, "target_call": "NT7S", "reason": 0, "band": "20m" }
        })
        .to_string();
        assert!(claim_spot_ack(&mut tr, "https://ohfd.org", "K7GW", "tok-12345678", "20m").is_err());

        // 3) Reject band mismatch (40m returned when 20m requested)
        tr.response = json!({
            "ok": true,
            "ack": { "id": 44, "target_call": "NT7S", "reason": 4, "band": "40m" }
        })
        .to_string();
        assert!(claim_spot_ack(&mut tr, "https://ohfd.org", "K7GW", "tok-12345678", "20m").is_err());

        // 3b) Reject all-digits and placeholder N0CALL target_call (L2)
        for bad_target in ["123456", "N0CALL", "TOOLONG7"] {
            tr.response = json!({
                "ok": true,
                "ack": { "id": 45, "target_call": bad_target, "reason": 4, "band": "20m" }
            })
            .to_string();
            assert!(
                claim_spot_ack(&mut tr, "https://ohfd.org", "K7GW", "tok-12345678", "20m").is_err(),
                "must reject invalid target_call {bad_target}"
            );
        }

        // 4) Empty queue returns Ok(None)
        tr.response = json!({ "ok": true, "ack": null }).to_string();
        assert_eq!(
            claim_spot_ack(&mut tr, "https://ohfd.org", "K7GW", "tok-12345678", "20m").unwrap(),
            None
        );

        // 5) Complete POSTs expected payload
        complete_spot_ack(
            &mut tr,
            "https://ohfd.org",
            "K7GW",
            "tok-12345678",
            42,
            "sent",
            Some("ok"),
        )
        .unwrap();
        assert_eq!(tr.last_url, "https://ohfd.org/api/v1/ack/complete");
        let parsed: Value = serde_json::from_str(&tr.last_body).unwrap();
        assert_eq!(parsed["ack_id"], json!(42));
        assert_eq!(parsed["outcome"], json!("sent"));
    }
}
