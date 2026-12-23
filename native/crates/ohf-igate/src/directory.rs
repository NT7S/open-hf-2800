//! Opt-in OHFD Skimmer Directory client (`ohfd.org` API v1).
//!
//! Sends lightweight periodic heartbeats (`POST <url>/api/v1/heartbeat`) and optional
//! decoded spot reports (`POST <url>/api/v1/spot`) from a non-blocking background thread
//! using OS `curl` (system TLS trust store, zero extra Rust dependencies, JSON body on stdin).
//!
//! All reporting is strictly opt-in (off by default). Optional station ownership tokens are
//! read strictly from the environment (`OHF_DIRECTORY_TOKEN`) and never logged.

use std::collections::VecDeque;
use std::io::Write;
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

/// Optional dynamic dial-frequency provider (Hz) for daemons like `ohf-modemd` whose dial can QSY live.
pub type DialFreqSourceFn = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// Optional dynamic callsign provider (e.g. `ohf-modemd` live `MYCALL`).
pub type DirectoryCallsignSourceFn = Arc<dyn Fn() -> String + Send + Sync>;

/// Returns `true` for the public `ohfd.org` directory (blocked under simulated `--backend udp`).
pub fn is_public_directory_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let host = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower)
        .split(['/', ':', '?'])
        .next()
        .unwrap_or("");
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
            callsign_source: None,
        }
    }
}

/// Transport abstraction for HTTP/HTTPS POST JSON requests (enables deterministic offline tests).
pub trait HttpPostTransport: Send {
    fn post_json(&mut self, url: &str, body_json: &str) -> Result<(), String>;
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
                "-f",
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
                "--",
                url,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to run {}: {e}", curl.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // Ignore BrokenPipe so wait_with_output() always reaps curl and surfaces stderr.
            let _ = stdin.write_all(body_json.as_bytes());
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("curl wait failed: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            Err(if err.is_empty() {
                format!("curl exited with {}", out.status)
            } else {
                err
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
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("https://") && !lower.starts_with("http://") {
        return Err(format!(
            "invalid --directory-url '{raw}' (must start with https:// or http://)"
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
    if !trimmed.to_ascii_lowercase().starts_with("https://") {
        return Err("--directory-web-url must use https://".to_owned());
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
                let volts = (mv / 100.0).round() / 10.0;
                out.insert("voltage_v".into(), json!(volts));
            }
            if let Some(v) = src.get("speed_kt").and_then(Value::as_i64) {
                out.insert("speed_kt".into(), json!(v));
            }
            if let Some(v) = src.get("gps_live").and_then(Value::as_bool) {
                out.insert("gps_live".into(), json!(v));
            }
        }
        2 => {
            if let Some(v) = src.get("voltage_v").and_then(Value::as_f64) {
                out.insert("voltage_v".into(), json!((v * 10.0).round() / 10.0));
            }
            if let Some(v) = src.get("temp_c").and_then(Value::as_i64) {
                out.insert("temp_c".into(), json!(v));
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
        6 => {
            if let Some(v) = src.get("speed_kt").and_then(Value::as_i64) {
                out.insert("speed_kt".into(), json!(v));
            }
            if let Some(mv) = src.get("voltage_mv").and_then(Value::as_f64) {
                let volts = (mv / 100.0).round() / 10.0;
                out.insert("voltage_v".into(), json!(volts));
            }
            if let Some(v) = src.get("temp_c").and_then(Value::as_i64) {
                out.insert("temp_c".into(), json!(v));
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
    let freq_hz = ev
        .rf_freq_hz
        .filter(|f| f.is_finite() && (1_800_000.0..=71_000_000.0).contains(f))?
        .round() as u64;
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
    Some(Value::Object(obj))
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
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        let done_bg = Arc::clone(&done);

        let hb_url = format!("{base_url}/api/v1/heartbeat");
        let spot_url = format!("{base_url}/api/v1/spot");

        let handle = thread::Builder::new()
            .name("ohf-directory".into())
            .spawn(move || {
                let mut recent_spots: VecDeque<Instant> = VecDeque::new();
                let mut next_hb = Instant::now(); // send initial heartbeat immediately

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
                    if let Some(ref src) = cfg.dial_source {
                        if let Some(hz) = src() {
                            return vec![hz];
                        }
                    }
                    cfg.dials_hz.clone()
                };

                loop {
                    if stop_bg.load(Ordering::Relaxed) {
                        break;
                    }
                    let now = Instant::now();
                    if now >= next_hb {
                        prune_spots(&mut recent_spots, now);
                        let call = resolve_call(&cfg);
                        let dials = resolve_dials(&cfg);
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
                            if let Err(e) = transport.post_json(&hb_url, &body) {
                                eprintln!("[ohf-directory] heartbeat to {hb_url} failed: {e}");
                            }
                        }
                        next_hb = Instant::now() + hb_interval;
                    }

                    let wait = next_hb
                        .saturating_duration_since(Instant::now())
                        .min(Duration::from_millis(250));
                    match rx.recv_timeout(wait) {
                        Ok(DirMsg::Spot(ev)) => {
                            let now_s = Instant::now();
                            prune_spots(&mut recent_spots, now_s);
                            recent_spots.push_back(now_s);
                            if cfg.report_spots {
                                let call = resolve_call(&cfg);
                                if let Some(payload) =
                                    format_directory_spot(&ev, &call, &cfg.rx_grid)
                                {
                                    let body = payload.to_string();
                                    if let Err(e) = transport.post_json(&spot_url, &body) {
                                        eprintln!("[ohf-directory] spot post to {spot_url} failed: {e}");
                                    }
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
        assert!(is_public_directory_url("https://www.ohfd.org/"));
        assert!(is_public_directory_url("https://api.ohfd.org"));
        assert!(!is_public_directory_url("http://127.0.0.1:8787"));
        assert!(!is_public_directory_url("https://my-ohfd.example.com"));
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
        assert_eq!(spot["telemetry"]["temp_c"], 19);
        assert_eq!(spot["telemetry"]["pressure_hpa"], 1016);
        assert_eq!(spot["rx_call"], "OK1HRA");
        assert_eq!(spot["rx_grid"], "JO70");
        assert_eq!(spot["freq_hz"], 14_087_600);
        assert_eq!(spot["snr_db"], -18.4);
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
}
