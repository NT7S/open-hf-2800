//! Opt-in anonymized ML training telemetry scrubber, audio clip recorder, spooler, and uploader.
//!
//! Privacy & safety invariants:
//! - Strictly **OFF by default** (`--ml-telemetry` required to enable uploads).
//! - **Strict allowlist scrubber**: only known PHY/L2/ACM/BUSY/propagation event kinds and fields
//!   are emitted. Free-form text (chat, notes, bulletin bodies, filenames, error strings, paths,
//!   credentials, passcodes) is never included.
//! - **Callsigns** are pseudonymized with a separate **secret** 256-bit OS-CSPRNG salt
//!   (`ml_callsign_salt.txt`, never emitted in manifests, headers, or logs) — NOT the public
//!   `install_id`.
//! - **Maidenhead grids** are truncated to 4 characters (`CN85`, ~100x200 km region).
//! - **Short RX audio clips** (3.0 s 12 kHz mono overlap-save decimated BUSY/clear clips +
//!   downsampled failed bursts) require a second explicit opt-in (`--ml-telemetry-audio`, OFF by
//!   default) and only accept strictly generated filenames.
//! - **Non-blocking shutdown**: `stop()` cancels any in-flight `curl` child immediately and only
//!   spools pending events to disk (next startup drains the spool in the background).
//! - **Zero secrets in the client binary**: uploads via OS `curl` to a write-only HTTPS endpoint
//!   (Cloudflare Worker + R2 by default, or any user-configured URL).
//! - **Simulated UDP guard**: blocks uploads to non-loopback hosts when `--backend udp` is active.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use ohf_l2::write_wav_mono_16bit;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use sha2::{Digest, Sha256};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

/// Default write-only Cloudflare Worker + R2 ingest URL.
pub const DEFAULT_ML_TELEMETRY_URL: &str =
    "https://ohf-telemetry-ingest.nt7s.workers.dev/v1/telemetry";
/// Wire schema version sent in `X-OHF-Schema` and `manifest.json`.
pub const ML_TELEMETRY_SCHEMA_VERSION: u32 = 1;
/// Hard client-side bundle size cap for JSONL-only bundles (leaves margin under Worker's 512 KiB).
pub const MAX_JSONL_BUNDLE_BYTES: usize = 450 * 1024;
/// Hard client-side bundle size cap for JSONL + audio bundles (leaves margin under Worker's 3 MiB).
pub const MAX_AUDIO_BUNDLE_BYTES: usize = 2_600 * 1024;
/// Maximum number of spooled bundles retained on disk while offline.
pub const MAX_SPOOL_BUNDLES: usize = 20;
/// Maximum number of BUSY clip WAVs kept on disk in `ml_busy_clips/` (FIFO pruned).
const MAX_BUSY_CLIPS_ON_DISK: usize = 24;
/// Maximum persisted sent audio filenames in `ml_watermarks.json`.
const MAX_SENT_AUDIO_HISTORY: usize = 256;
/// Periodic idle upload cadence (seconds) when new telemetry events have accrued.
const IDLE_FLUSH_INTERVAL_SEC: u64 = 1800;
/// Minimum new scrubbed events required for an automatic periodic idle flush.
const MIN_IDLE_FLUSH_EVENTS: usize = 10;
/// Sample rate (Hz) of captured/downsampled ML audio clips (covers 0–5.5 kHz cleanly).
pub const ML_AUDIO_FS_HZ: u32 = 12_000;
/// Duration (seconds) of BUSY assert & clear-channel background clips.
const BUSY_CLIP_SEC: usize = 3;
const BUSY_CLIP_SAMPLES: usize = (ML_AUDIO_FS_HZ as usize) * BUSY_CLIP_SEC;
/// Maximum failed-burst clip duration (seconds) after downsampling to 12 kHz.
const MAX_FAILED_BURST_CLIP_SAMPLES: usize = (ML_AUDIO_FS_HZ as usize) * 6;
/// Rate limits for BUSY / clear-channel clip capture (reset every 24 h for 24/7 headless stations).
const BUSY_ASSERT_MIN_GAP_SEC: u64 = 45;
const CLEAR_BG_DWELL_SEC: u64 = 15;
const CLEAR_BG_MIN_GAP_SEC: u64 = 120;
const BUSY_CAP_RESET_SEC: u64 = 24 * 3600;
const MAX_BUSY_ASSERT_CLIPS_PER_DAY: usize = 8;
const MAX_CLEAR_BG_CLIPS_PER_DAY: usize = 4;
const MAX_FAILED_WAVS_PER_BUNDLE: usize = 4;
const MAX_BUSY_CLIPS_PER_BUNDLE: usize = 6;

/// 31-tap Blackman-windowed sinc LPF (`fc = 4000 / 48000`, DC-normalized) for clean,
/// aliasing-free 48 kHz -> 12 kHz overlap-save decimation (>65 dB stopband above 6 kHz).
const DECIM4_HALF: usize = 15;
const DECIM4_TAPS: usize = 2 * DECIM4_HALF + 1;

fn decim4_lpf_coeffs() -> [f64; DECIM4_TAPS] {
    let mut h = [0.0f64; DECIM4_TAPS];
    let fc = 4_000.0 / 48_000.0;
    let mid = DECIM4_HALF as f64;
    let n_m1 = (DECIM4_TAPS - 1) as f64;
    let mut sum = 0.0;
    for (i, slot) in h.iter_mut().enumerate() {
        let k = (i as f64) - mid;
        let sinc = if k.abs() < 1e-12 {
            1.0
        } else {
            let x = std::f64::consts::PI * 2.0 * fc * k;
            x.sin() / x
        };
        let phase = 2.0 * std::f64::consts::PI * (i as f64) / n_m1;
        let w = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
        let v = 2.0 * fc * sinc * w;
        *slot = v;
        sum += v;
    }
    if sum.abs() > 1e-12 {
        for v in &mut h {
            *v /= sum;
        }
    }
    h
}

/// Live CAT rig identity callback `(cat_rig_model, cat_rig_name)` queried when building manifests.
pub type CatInfoFn = Arc<dyn Fn() -> (Option<i64>, Option<String>) + Send + Sync>;

/// Configuration for [`MlTelemetryService`].
#[derive(Clone)]
pub struct MlTelemetryConfig {
    pub enabled: bool,
    pub include_audio: bool,
    pub endpoint_url: String,
    pub log_dir: PathBuf,
    pub session_log_path: Option<PathBuf>,
    pub software_version: String,
    pub local_grid: String,
    pub cat_info_fn: Option<CatInfoFn>,
    pub simulated_udp_block: bool,
}

/// Live status snapshot exposed via `LinkStatus`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MlTelemetryStatus {
    pub enabled: bool,
    pub include_audio: bool,
    pub uploaded: u64,
    pub queued: usize,
    pub last_upload_utc: Option<String>,
    pub last_error: Option<String>,
}

/// Summary returned by `ML_TELEMETRY_PREVIEW`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MlTelemetryPreviewSummary {
    pub bundle_path: String,
    pub zip_bytes: usize,
    pub event_count: usize,
    pub audio_clip_count: usize,
    pub install_id: String,
    pub rx_grid4: Option<String>,
    pub sample_events: Vec<JsonValue>,
}

/// Transport abstraction for HTTP POST ZIP uploads (mockable for offline unit tests).
pub trait HttpPostTransport: Send {
    fn post_zip(
        &mut self,
        url: &str,
        zip_path: &Path,
        headers: &[(&str, String)],
        cancel: &AtomicBool,
    ) -> Result<String, String>;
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

/// OS `curl`-backed HTTPS POST uploader (uses native OS trust store, cancels cleanly on shutdown).
pub struct CurlHttpPostTransport {
    user_agent: String,
    timeout_sec: u32,
}

impl CurlHttpPostTransport {
    pub fn new(software_ver: &str, timeout_sec: u32) -> Self {
        Self {
            user_agent: format!("open-hf-2800-{software_ver}"),
            timeout_sec: timeout_sec.clamp(5, 60),
        }
    }
}

impl HttpPostTransport for CurlHttpPostTransport {
    fn post_zip(
        &mut self,
        url: &str,
        zip_path: &Path,
        headers: &[(&str, String)],
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        if cancel.load(Ordering::Relaxed) {
            return Err("upload cancelled during shutdown".into());
        }
        let mut cmd = Command::new(find_curl_binary());
        cmd.arg("--silent")
            .arg("--show-error")
            .arg("--max-time")
            .arg(self.timeout_sec.to_string())
            .arg("--connect-timeout")
            .arg("8")
            .arg("-X")
            .arg("POST")
            .arg("-A")
            .arg(&self.user_agent)
            .arg("-H")
            .arg("Content-Type: application/zip");
        for (k, v) in headers {
            cmd.arg("-H").arg(format!("{k}: {v}"));
        }
        cmd.arg("--data-binary")
            .arg(format!("@{}", zip_path.display()))
            .arg("-w")
            .arg("\n%{http_code}")
            .arg("--")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch curl for ML telemetry upload: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(u64::from(self.timeout_sec) + 5);
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("upload cancelled during shutdown".into());
            }
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("curl upload timed out".into());
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("curl wait error: {e}"));
                }
            }
        }

        let out = child
            .wait_with_output()
            .map_err(|e| format!("failed to collect curl output: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if !out.status.success() {
            return Err(format!(
                "curl exited {:?}: {}",
                out.status.code(),
                stderr.trim()
            ));
        }
        let (body, code_str) = stdout.rsplit_once('\n').unwrap_or(("", stdout.trim()));
        let code: u16 = code_str.trim().parse().unwrap_or(0);
        if (200..300).contains(&code) {
            Ok(body.trim().to_owned())
        } else {
            Err(format!("HTTP {code}: {}", body.trim()))
        }
    }
}

/// Returns `true` iff `url` has `http://` or `https://` scheme and exact loopback host
/// (`127.0.0.1`, `localhost`, or `[::1]`) with no userinfo (`@`) or domain suffix tricks.
pub fn is_loopback_url(url: &str) -> bool {
    let trimmed = url.trim();
    let rest = if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else {
        return false;
    };
    // Authority ends at '/', '?', '#', or end of string.
    let auth_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.contains('@') {
        return false;
    }
    let host = if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return false;
        };
        let after_bracket = &after_open[close + 1..];
        if !after_bracket.is_empty() && !after_bracket.starts_with(':') {
            return false;
        }
        &authority[..=close + 1]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
}

/// Validate endpoint URL scheme (`https://` with non-empty host and no userinfo, or `http://`
/// ONLY for exact loopback hosts `127.0.0.1`, `localhost`, `[::1]`).
pub fn validate_endpoint_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("ML telemetry endpoint URL is empty".into());
    }
    if trimmed
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err("ML telemetry endpoint URL must not contain whitespace or control chars".into());
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') {
            return Err("ML telemetry https:// URL must specify a host without userinfo".into());
        }
        let host = if let Some(after_open) = authority.strip_prefix('[') {
            let Some(close) = after_open.find(']') else {
                return Err("ML telemetry https:// URL has invalid IPv6 host".into());
            };
            let after_bracket = &after_open[close + 1..];
            if !after_bracket.is_empty()
                && !after_bracket
                    .strip_prefix(':')
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            {
                return Err("ML telemetry https:// URL has invalid port".into());
            }
            &after_open[..close]
        } else {
            match authority.split_once(':') {
                Some((h, p))
                    if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) =>
                {
                    h
                }
                Some(_) => return Err("ML telemetry https:// URL has invalid port".into()),
                None => authority,
            }
        };
        if host.is_empty() || host.starts_with('.') || host.ends_with('.') {
            return Err("ML telemetry https:// URL must specify a valid host".into());
        }
        Ok(())
    } else if is_loopback_url(trimmed) {
        Ok(())
    } else {
        Err("ML telemetry endpoint URL must use https:// (http:// is allowed only for localhost)".into())
    }
}

/// Fill `buf` with OS CSPRNG bytes on both Unix (`/dev/urandom`) and Windows (`BCryptGenRandom`).
fn fill_os_random(buf: &mut [u8]) {
    let mut got_os = false;
    #[cfg(unix)]
    {
        if let Ok(mut f) = File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                got_os = true;
            }
        }
    }
    #[cfg(windows)]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut std::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        // SAFETY: passing null handle with BCRYPT_USE_SYSTEM_PREFERRED_RNG fills `buf` safely.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            got_os = true;
        }
    }
    // Always mix in process/time entropy as belt-and-suspenders fallback.
    let mut h = Sha256::new();
    h.update(&*buf);
    h.update([u8::from(got_os)]);
    h.update(std::process::id().to_le_bytes());
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.update(now_ns.to_le_bytes());
    let addr = (buf.as_ptr() as usize).to_le_bytes();
    h.update(addr);
    let digest = h.finalize();
    for (i, b) in buf.iter_mut().enumerate() {
        *b ^= digest[i % digest.len()];
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Load or create a persistent random UUID v4 install identifier inside `log_dir`.
pub fn load_or_create_install_id(log_dir: &Path) -> String {
    let path = log_dir.join("ml_install_id.txt");
    if let Ok(raw) = fs::read_to_string(&path) {
        let s = raw.trim().to_ascii_lowercase();
        if is_valid_uuid(&s) {
            return s;
        }
    }
    let id = generate_uuid_v4();
    let _ = fs::create_dir_all(log_dir);
    let _ = write_private_file(&path, format!("{id}\n").as_bytes());
    id
}

/// Load or create a **secret** 256-bit local salt used ONLY to pseudonymize callsigns.
/// This salt is NEVER emitted in `manifest.json`, HTTP headers, or logs.
pub fn load_or_create_callsign_salt(log_dir: &Path) -> String {
    let path = log_dir.join("ml_callsign_salt.txt");
    if let Ok(raw) = fs::read_to_string(&path) {
        let s = raw.trim().to_ascii_lowercase();
        if s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            return s;
        }
    }
    let mut secret = [0u8; 32];
    fill_os_random(&mut secret);
    let hex = hex_encode(&secret);
    let _ = fs::create_dir_all(log_dir);
    let _ = write_private_file(&path, format!("{hex}\n").as_bytes());
    hex
}

fn write_private_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)
    }
    #[cfg(not(unix))]
    {
        fs::write(path, data)
    }
}

fn is_valid_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, &ch) in b.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn generate_uuid_v4() -> String {
    let mut b = [0u8; 16];
    fill_os_random(&mut b);
    b[6] = (b[6] & 0x0F) | 0x40; // UUID v4
    b[8] = (b[8] & 0x3F) | 0x80; // RFC 4122 variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Pseudonymize a callsign using the local **secret** 256-bit `callsign_salt` (`anon_<12 hex>`).
pub fn hash_callsign(callsign_salt: &str, callsign: &str) -> String {
    let clean = callsign.trim().to_ascii_uppercase();
    if clean.is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    h.update(callsign_salt.as_bytes());
    h.update(b":");
    h.update(clean.as_bytes());
    let d = h.finalize();
    format!(
        "anon_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5]
    )
}

/// Truncate a Maidenhead locator to its 4-character field+square (e.g. `CN85kc` -> `CN85`).
pub fn truncate_grid4(grid: &str) -> Option<String> {
    let g = grid.trim().to_ascii_uppercase();
    let b = g.as_bytes();
    if b.len() < 4 {
        return None;
    }
    let valid = (b'A'..=b'R').contains(&b[0])
        && (b'A'..=b'R').contains(&b[1])
        && b[2].is_ascii_digit()
        && b[3].is_ascii_digit();
    if valid {
        Some(g[..4].to_owned())
    } else {
        None
    }
}

/// Validate a compact UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS(.sss)Z`).
fn copy_iso_ts(src: &JsonMap<String, JsonValue>, dst: &mut JsonMap<String, JsonValue>, key: &str) {
    if let Some(ts) = src.get(key).and_then(JsonValue::as_str) {
        let t = ts.trim();
        let b = t.as_bytes();
        let valid = (20..=27).contains(&b.len())
            && b[4] == b'-'
            && b[7] == b'-'
            && b[10] == b'T'
            && b[13] == b':'
            && b[16] == b':'
            && b[b.len() - 1] == b'Z'
            && b.iter()
                .all(|&c| c.is_ascii_digit() || matches!(c, b'-' | b'T' | b':' | b'.' | b'Z'));
        if valid {
            dst.insert(key.to_owned(), JsonValue::String(t.to_owned()));
        }
    }
}

fn copy_num(src: &JsonMap<String, JsonValue>, dst: &mut JsonMap<String, JsonValue>, key: &str) {
    if let Some(v) = src.get(key) {
        if v.is_number() {
            dst.insert(key.to_owned(), v.clone());
        }
    }
}

fn copy_bool(src: &JsonMap<String, JsonValue>, dst: &mut JsonMap<String, JsonValue>, key: &str) {
    if let Some(v) = src.get(key) {
        if v.is_boolean() {
            dst.insert(key.to_owned(), v.clone());
        }
    }
}

fn copy_safe_token(
    src: &JsonMap<String, JsonValue>,
    dst: &mut JsonMap<String, JsonValue>,
    key: &str,
    max_len: usize,
) {
    if let Some(s) = src.get(key).and_then(JsonValue::as_str) {
        let t = s.trim();
        if !t.is_empty()
            && t.len() <= max_len
            && t.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/' | b' ' | b'+'))
        {
            dst.insert(key.to_owned(), JsonValue::String(t.to_owned()));
        }
    }
}

fn sanitize_rig_name(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() || t.len() > 64 {
        return None;
    }
    // Reject paths or host:port strings (CI-V/Kenwood fallback names can contain `/dev/tty` or `COM3`)
    if t.contains('/') || t.contains('\\') || t.contains(':') {
        return None;
    }
    if t.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b' ' | b'-' | b'_' | b'.' | b'+' | b'(' | b')'))
    {
        Some(t.to_owned())
    } else {
        None
    }
}

fn copy_num_array(
    src: &JsonMap<String, JsonValue>,
    dst: &mut JsonMap<String, JsonValue>,
    key: &str,
    max_items: usize,
) {
    if let Some(arr) = src.get(key).and_then(JsonValue::as_array) {
        if arr.len() <= max_items && arr.iter().all(JsonValue::is_number) {
            dst.insert(key.to_owned(), JsonValue::Array(arr.clone()));
        }
    }
}

fn copy_hashed_call(
    src: &JsonMap<String, JsonValue>,
    dst: &mut JsonMap<String, JsonValue>,
    src_key: &str,
    dst_key: &str,
    callsign_salt: &str,
) {
    if let Some(s) = src.get(src_key).and_then(JsonValue::as_str) {
        let h = hash_callsign(callsign_salt, s);
        if !h.is_empty() {
            dst.insert(dst_key.to_owned(), JsonValue::String(h));
        }
    }
}

fn copy_grid4(
    src: &JsonMap<String, JsonValue>,
    dst: &mut JsonMap<String, JsonValue>,
    src_key: &str,
    dst_key: &str,
) {
    if let Some(s) = src.get(src_key).and_then(JsonValue::as_str) {
        if let Some(g4) = truncate_grid4(s) {
            dst.insert(dst_key.to_owned(), JsonValue::String(g4));
        }
    }
}

fn is_valid_busy_branch(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.split('+').all(|part| {
            matches!(
                part,
                "startup_tonal"
                    | "wideband"
                    | "tonal"
                    | "peak"
                    | "slow"
                    | "slow_contrast"
                    | "evidence"
                    | "clear"
                    | "hold"
                    | "none"
                    | "static"
                    | "ml"
            )
        })
}

fn is_valid_busy_votes(s: &str) -> bool {
    let Some((a, b)) = s.split_once('/') else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && a.len() <= 3
        && b.len() <= 3
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
}

fn is_valid_busy_band(s: &str) -> bool {
    let (band, mode) = match s.split_once('|') {
        Some((b, m)) => (b, Some(m)),
        None => (s, None),
    };
    let band_ok = matches!(
        band,
        "160m" | "80m" | "60m" | "40m" | "30m" | "20m" | "17m" | "15m" | "12m" | "10m" | "6m" | "4m" | "?"
    );
    let mode_ok = mode.is_none_or(|m| matches!(m, "narrow" | "wide"));
    band_ok && mode_ok
}

const BUSY_TOP_NUMERIC_KEYS: &[&str] = &[
    "dial_freq_hz",
    "in_band_dbfs",
    "floor_dbfs",
    "tonal_db",
    "peak_db",
    "wideband_thresh_db",
    "tonal_thresh_db",
    "startup_tonal_thresh_db",
    "peak_thresh_db",
    "votes_needed",
    "peak_stat_db",
    "tonal_learned_db",
    "tonal_noise_p50_db",
    "peak_learned_db",
    "peak_noise_p50_db",
    "tonal_noise_p99_db",
    "peak_noise_p99_db",
    "busy_hold_sec",
    "tonal_base_db",
    "peak_base_db",
    "learned_hops",
    "learned_slots",
    "signal_evidence",
    "slow_contrast_db",
    "slow_thresh_db",
    "crest_db",
    "ml_busy_prob",
];

const BUSY_TOP_BOOL_KEYS: &[&str] = &[
    "channel_busy",
    "ignore_busy",
    "narrow_only",
    "adaptive",
    "adapt_ready",
    "adapt_held",
    "band_restored",
    "impulsive_static",
    "ml_busy_pred",
];

const BUSY_BRANCH_MARGIN_KEYS: &[&str] = &[
    "startup_tonal",
    "wideband",
    "tonal",
    "peak",
    "evidence",
    "slow",
    "ml",
];

const BUSY_INPUT_NUMERIC_KEYS: &[&str] = &[
    "tonal_margin_db",
    "peak_margin_db",
    "wideband_margin_db",
    "slow_margin_db",
    "slow_confirm_db",
    "crest_db",
];

const BUSY_INPUT_BOOL_KEYS: &[&str] = &["impulsive_static", "evidence_hit", "frame_busy"];

const BUSY_PERIOD_NUMERIC_KEYS: &[&str] = &["period_sec", "busy_share", "flips"];

const BUSY_HOT_BRANCH_KEYS: &[&str] = &[
    "startup_tonal",
    "wideband",
    "tonal",
    "peak",
    "evidence",
    "slow",
    "ml",
    "?",
];

fn scrub_busy_branch_margins(map: &JsonMap<String, JsonValue>) -> JsonMap<String, JsonValue> {
    let mut out = JsonMap::new();
    for &k in BUSY_BRANCH_MARGIN_KEYS {
        copy_num(map, &mut out, k);
    }
    out
}

fn scrub_busy_inputs(map: &JsonMap<String, JsonValue>) -> JsonMap<String, JsonValue> {
    let mut out = JsonMap::new();
    for &k in BUSY_INPUT_NUMERIC_KEYS {
        copy_num(map, &mut out, k);
    }
    for &k in BUSY_INPUT_BOOL_KEYS {
        copy_bool(map, &mut out, k);
    }
    if let Some(s) = map.get("branch").and_then(JsonValue::as_str) {
        let t = s.trim();
        if is_valid_busy_branch(t) {
            out.insert("branch".into(), JsonValue::String(t.to_owned()));
        }
    }
    out
}

fn scrub_busy_period(map: &JsonMap<String, JsonValue>) -> JsonMap<String, JsonValue> {
    let mut out = JsonMap::new();
    for &k in BUSY_PERIOD_NUMERIC_KEYS {
        copy_num(map, &mut out, k);
    }
    if let Some(hot) = map.get("hot_share_by_branch").and_then(JsonValue::as_object) {
        let mut sub = JsonMap::new();
        for &k in BUSY_HOT_BRANCH_KEYS {
            copy_num(hot, &mut sub, k);
        }
        if !sub.is_empty() {
            out.insert("hot_share_by_branch".into(), JsonValue::Object(sub));
        }
    }
    out
}

/// Strictly scrub a BUSY snapshot / `busy_levels` map using an explicit per-key allowlist so no
/// unreviewed future field (numeric, bool, or string) can pass through into uploaded bundles.
fn scrub_busy_map(map: &JsonMap<String, JsonValue>, _depth: usize) -> JsonMap<String, JsonValue> {
    let mut out = JsonMap::new();
    for &k in BUSY_TOP_NUMERIC_KEYS {
        copy_num(map, &mut out, k);
    }
    for &k in BUSY_TOP_BOOL_KEYS {
        copy_bool(map, &mut out, k);
    }
    if let Some(s) = map.get("branch").and_then(JsonValue::as_str) {
        let t = s.trim();
        if is_valid_busy_branch(t) {
            out.insert("branch".into(), JsonValue::String(t.to_owned()));
        }
    }
    if let Some(s) = map.get("votes").and_then(JsonValue::as_str) {
        let t = s.trim();
        if is_valid_busy_votes(t) {
            out.insert("votes".into(), JsonValue::String(t.to_owned()));
        }
    }
    if let Some(s) = map.get("band").and_then(JsonValue::as_str) {
        let t = s.trim();
        if is_valid_busy_band(t) {
            out.insert("band".into(), JsonValue::String(t.to_owned()));
        }
    }
    if let Some(s) = map.get("reason").and_then(JsonValue::as_str) {
        let t = s.trim();
        if matches!(t, "busy_change" | "periodic") {
            out.insert("reason".into(), JsonValue::String(t.to_owned()));
        }
    }
    for k in ["busy_ml_mode", "ml_busy_model_ver"] {
        copy_safe_token(map, &mut out, k, 32);
    }
    if let Some(bm) = map.get("branch_margins_db").and_then(JsonValue::as_object) {
        let cleaned = scrub_busy_branch_margins(bm);
        if !cleaned.is_empty() {
            out.insert("branch_margins_db".into(), JsonValue::Object(cleaned));
        }
    }
    for k in ["inputs", "assert_inputs", "release_inputs"] {
        if let Some(sub) = map.get(k).and_then(JsonValue::as_object) {
            let cleaned = scrub_busy_inputs(sub);
            if !cleaned.is_empty() {
                out.insert(k.into(), JsonValue::Object(cleaned));
            }
        }
    }
    if let Some(period) = map.get("period").and_then(JsonValue::as_object) {
        let cleaned = scrub_busy_period(period);
        if !cleaned.is_empty() {
            out.insert("period".into(), JsonValue::Object(cleaned));
        }
    }
    out
}

/// Accept ONLY WAV basenames matching our own generated naming conventions (never arbitrary user files).
pub fn is_safe_generated_wav_name(base: &str) -> bool {
    if base.len() < 12 || base.len() > 80 || !base.ends_with(".wav") {
        return false;
    }
    if !base
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return false;
    }
    if base.starts_with("busy_assert_") || base.starts_with("clear_bg_") {
        return true;
    }
    // Failed bursts: `YYYYMMDD_HHMMSSZ_NN_<gear>_seq<N>_<reason>.wav`
    let b = base.as_bytes();
    b.len() >= 18
        && b[0..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'_'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
        && b[16] == b'_'
}

/// Strictly scrub a single `ohf_session_*.jsonl` line using an explicit allowlist.
///
/// Returns `None` for excluded/unknown event kinds (e.g. `file_rx_complete`, `pskreporter`, `igate`).
/// `included_audio_basenames` lists WAV basenames actually included in the bundle; `saved_wav` /
/// `clip_file` references are emitted ONLY when present in that set (never raw host paths).
pub fn scrub_session_event(
    raw_line: &str,
    callsign_salt: &str,
    included_audio_basenames: &HashSet<String>,
) -> Option<JsonValue> {
    let val: JsonValue = serde_json::from_str(raw_line).ok()?;
    let src = val.as_object()?;
    let kind = src.get("kind").and_then(JsonValue::as_str)?;

    let mut out = JsonMap::new();
    copy_iso_ts(src, &mut out, "ts_utc");
    out.insert("kind".into(), JsonValue::String(kind.to_owned()));

    match kind {
        "startup" => {
            for k in [
                "version",
                "app_version",
                "daemon_core",
                "os",
                "core",
                "backend",
                "ptt",
                "initial_gear",
                "min_gear",
                "max_gear",
                "profile_id",
                "profile_revision",
                "busy_sensitivity",
                "acm_mode",
                "busy_ml_mode",
            ] {
                copy_safe_token(src, &mut out, k, 64);
            }
            for k in [
                "tx_gain",
                "pwr_dbm",
                "busy_threshold_offset_db",
                "tx_expire_sec",
                "ack_timeout",
                "tx_timeout",
                "max_failed_wavs",
                "ohfd_center_hz",
            ] {
                copy_num(src, &mut out, k);
            }
            for k in [
                "narrow_only",
                "narrow_slots",
                "unattended",
                "enforce_bandplan",
                "save_failed_wavs",
                "ohfd_enabled",
            ] {
                copy_bool(src, &mut out, k);
            }
            copy_grid4(src, &mut out, "grid", "rx_grid4");
        }
        "shutdown" => {
            copy_safe_token(src, &mut out, "profile_id", 48);
            if let Some(rn) = src.get("cat_rig_name").and_then(JsonValue::as_str).and_then(sanitize_rig_name) {
                out.insert("cat_rig_name".into(), JsonValue::String(rn));
            }
            for k in [
                "cat_rig_model",
                "dial_freq_hz",
                "frames_tx",
                "frames_rx",
                "harq_repairs_tx",
                "harq_repairs_rx",
                "bytes_tx_app",
                "bytes_rx_app",
                "bytes_tx_wire",
            ] {
                copy_num(src, &mut out, k);
            }
            for k in ["narrow_only", "enforce_bandplan"] {
                copy_bool(src, &mut out, k);
            }
        }
        "rx" => {
            for k in ["detected", "hdr_ok", "pay_ok", "cw_notched"] {
                copy_bool(src, &mut out, k);
            }
            for k in ["ftype", "gear", "rec_gear"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "stream_id",
                "carrier_hz",
                "dial_freq_hz",
                "seq",
                "rv",
                "harq_rvs",
                "next_rv",
                "payload_bytes",
                "snr_db",
                "evm_db",
                "delay_spread_ms",
                "coherence",
                "doppler_hz",
                "blanked_frac",
                "cw_notched_bins",
                "noise_var",
                "cfo_hz",
                "sro_ppm",
                "hum_hz",
                "hum_gain_db",
                "rx_peak",
                "rx_rms",
                "z",
                "salvaged",
                "sub_count",
                "ack_bitmap",
                "pwr_dbm",
                "caps",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_num_array(src, &mut out, "h_profile_db", 32);
            copy_hashed_call(src, &mut out, "src", "src_hash", callsign_salt);
            copy_hashed_call(src, &mut out, "dst", "dst_hash", callsign_salt);
            copy_grid4(src, &mut out, "grid", "tx_grid4");
            if let Some(wav_path) = src.get("saved_wav").and_then(JsonValue::as_str) {
                if let Some(base) = Path::new(wav_path).file_name().and_then(|s| s.to_str()) {
                    if included_audio_basenames.contains(base) {
                        out.insert("audio_clip".into(), JsonValue::String(format!("audio/{base}")));
                    }
                }
            }
        }
        "tx" => {
            for k in ["ftype", "gear"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            copy_bool(src, &mut out, "narrow_only");
            for k in [
                "seq",
                "rv",
                "carrier_hz",
                "dial_freq_hz",
                "wire_bytes",
                "dur_sec",
                "tx_gain",
                "pwr_dbm",
                "caps",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "dst", "dst_hash", callsign_salt);
            copy_grid4(src, &mut out, "grid", "tx_grid4");
        }
        "acm_step" => {
            for k in [
                "trigger",
                "prev_gear",
                "next_gear",
                "peer_rec_gear",
                "tx_gear",
                "min_gear",
                "max_gear",
                "acm_mode",
                "ml_model_ver",
                "ml_rec_gear",
            ] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in ["acked", "narrow_only"] {
                copy_bool(src, &mut out, k);
            }
            for k in [
                "rv_used",
                "rx_snr_db",
                "rx_evm_db",
                "snr_ewma_db",
                "evm_ewma_db",
                "consecutive_rv0",
                "consecutive_fail",
                "seq",
                "dial_freq_hz",
                "ml_p_rv0",
                "ml_p_rv01",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "peer", "peer_hash", callsign_salt);
        }
        "spot_rx" => {
            for k in ["ftype", "gear", "mode", "rec_wide_gear", "rec_narrow_gear"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "stream_id",
                "rf_freq_hz",
                "dial_freq_hz",
                "carrier_hz",
                "cfo_hz",
                "snr_db",
                "evm_db",
                "delay_spread_ms",
                "coherence",
                "tx_pwr_dbm",
                "caps",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "src", "src_hash", callsign_salt);
            copy_grid4(src, &mut out, "tx_grid", "tx_grid4");
        }
        "ohfd_rx" => {
            for k in ["tier", "mode", "decoder_stage"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "carrier_hz",
                "rf_freq_hz",
                "snr_2500_db",
                "drift_hz_per_min",
                "power_dbm",
                "seq",
                "schema",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "src", "src_hash", callsign_salt);
            copy_hashed_call(src, &mut out, "full_callsign", "src_hash", callsign_salt);
            copy_grid4(src, &mut out, "grid", "tx_grid4");
        }
        "busy_snapshot" => {
            let cleaned = scrub_busy_map(src, 0);
            for (k, v) in cleaned {
                if k != "ts_utc" && k != "kind" {
                    out.insert(k, v);
                }
            }
        }
        "busy_clip" => {
            if let Some(lbl) = src.get("label").and_then(JsonValue::as_str) {
                if matches!(lbl, "busy_assert" | "clear_bg") {
                    out.insert("label".into(), JsonValue::String(lbl.to_owned()));
                }
            }
            copy_bool(src, &mut out, "narrow_only");
            for k in ["fs_hz", "dur_sec", "dial_freq_hz"] {
                copy_num(src, &mut out, k);
            }
            if let Some(lv) = src.get("busy_levels").and_then(JsonValue::as_object) {
                let cleaned = scrub_busy_map(lv, 0);
                if !cleaned.is_empty() {
                    out.insert("busy_levels".into(), JsonValue::Object(cleaned));
                }
            }
            if let Some(clip) = src.get("clip_file").and_then(JsonValue::as_str) {
                if let Some(base) = Path::new(clip).file_name().and_then(|s| s.to_str()) {
                    if included_audio_basenames.contains(base) {
                        out.insert("audio_clip".into(), JsonValue::String(format!("audio/{base}")));
                    }
                }
            }
        }
        "tx_busy_hold" | "dead_peer_timeout" | "dead_peer_busy_timeout" => {
            for k in ["gear", "last_gear", "state", "what"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "held_sec",
                "silent_sec",
                "cycles",
                "queued",
                "expire_sec",
                "dial_freq_hz",
            ] {
                copy_num(src, &mut out, k);
            }
            for k in ["active", "ignore_busy", "eot_id_skipped"] {
                copy_bool(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "peer", "peer_hash", callsign_salt);
            if let Some(lv) = src.get("busy_levels").and_then(JsonValue::as_object) {
                let cleaned = scrub_busy_map(lv, 0);
                if !cleaned.is_empty() {
                    out.insert("busy_levels".into(), JsonValue::Object(cleaned));
                }
            }
        }
        "tx_check_report" | "tx_check_confirmed" => {
            for k in ["gear", "best_gear", "state"] {
                copy_safe_token(src, &mut out, k, 48);
            }
            if let Some(rn) = src.get("cat_rig_name").and_then(JsonValue::as_str).and_then(sanitize_rig_name) {
                out.insert("cat_rig_name".into(), JsonValue::String(rn));
            }
            for k in [
                "cat_rig_model",
                "evm_db",
                "snr_db",
                "best_evm_db",
                "reports",
                "strong_reports",
                "dial_freq_hz",
            ] {
                copy_num(src, &mut out, k);
            }
            copy_hashed_call(src, &mut out, "peer", "peer_hash", callsign_salt);
            copy_hashed_call(src, &mut out, "best_peer", "peer_hash", callsign_salt);
        }
        "dial_changed" | "qsy" | "qsy_coord" => {
            for k in ["stage", "phase", "band", "old_band", "new_band", "source"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "freq_hz",
                "old_freq_hz",
                "new_freq_hz",
                "from_hz",
                "to_hz",
                "dial_freq_hz",
                "fallback_sec",
            ] {
                copy_num(src, &mut out, k);
            }
            for k in ["narrow", "ok", "is_cross_band"] {
                copy_bool(src, &mut out, k);
            }
        }
        "rx_audio_check" | "rx_audio_stall" | "rx_audio_silent" | "tx_audio_error" => {
            for k in ["status", "stage", "rail_check"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in [
                "callbacks",
                "samples",
                "peak",
                "rms",
                "rail_samples",
                "near_rail_samples",
                "rail_ratio",
                "rms_dbfs",
                "peak_dbfs",
                "stalled_ms",
                "silent_ms",
                "stalls",
                "reopen_count",
                "count",
                "clip_frac",
                "rail_dbfs",
            ] {
                copy_num(src, &mut out, k);
            }
            for k in ["rail_clipped", "recovered"] {
                copy_bool(src, &mut out, k);
            }
        }
        "busy_settings_changed" | "profile_changed" | "tx_calibrate" => {
            for k in ["sensitivity", "profile_id", "mode", "gear"] {
                copy_safe_token(src, &mut out, k, 32);
            }
            for k in ["offset_db", "duration_sec", "elapsed_sec", "gain", "tx_gain"] {
                copy_num(src, &mut out, k);
            }
            for k in ["enforce_bandplan", "timed_out", "keyed", "changed"] {
                copy_bool(src, &mut out, k);
            }
            for sub_k in ["old", "new"] {
                if let Some(sub) = src.get(sub_k).and_then(JsonValue::as_object) {
                    let cleaned = scrub_busy_map(sub, 0);
                    if !cleaned.is_empty() {
                        out.insert(sub_k.into(), JsonValue::Object(cleaned));
                    }
                }
            }
        }
        _ => return None,
    }

    Some(JsonValue::Object(out))
}

/// Decimate mono 48 kHz audio by 4x to 12 kHz using a 31-tap Blackman-windowed sinc LPF.
/// For streaming blocks without edge clicks, use [`BusyClipRecorder::push_audio_48k`] (overlap-save).
pub fn decimate_48k_to_12k(samples: &[f64]) -> Vec<f64> {
    if samples.len() < DECIM4_TAPS {
        return Vec::new();
    }
    let coeffs = decim4_lpf_coeffs();
    let n_out = (samples.len() - DECIM4_TAPS) / 4 + 1;
    let mut out = Vec::with_capacity(n_out);
    for k in 0..n_out {
        let start = k * 4;
        let mut acc = 0.0f64;
        for (j, &coef) in coeffs.iter().enumerate() {
            acc += coef * samples[start + j];
        }
        out.push(acc.clamp(-1.0, 1.0));
    }
    out
}

/// Read a 16-bit PCM mono WAV file and downsample to 12 kHz (if 48 kHz) + trim to `max_samples`.
fn load_and_prepare_wav_for_bundle(path: &Path, max_samples: usize) -> Option<Vec<u8>> {
    let raw = fs::read(path).ok()?;
    if raw.len() < 44 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return None;
    }
    let channels = u16::from_le_bytes([raw[22], raw[23]]);
    let fs_hz = u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]);
    let bits = u16::from_le_bytes([raw[34], raw[35]]);
    if channels != 1 || bits != 16 {
        return None;
    }
    let mut pos = 12usize;
    let mut data_slice: Option<&[u8]> = None;
    while pos + 8 <= raw.len() {
        let cid = &raw[pos..pos + 4];
        let clen =
            u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]]) as usize;
        pos += 8;
        if cid == b"data" {
            let end = pos.saturating_add(clen).min(raw.len());
            data_slice = Some(&raw[pos..end]);
            break;
        }
        pos = pos.saturating_add(clen);
    }
    let data = data_slice?;
    let mut samples: Vec<f64> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| f64::from(i16::from_le_bytes(c)) / 32768.0)
        .collect();
    let out_fs = if fs_hz == 48_000 {
        samples = decimate_48k_to_12k(&samples);
        ML_AUDIO_FS_HZ
    } else {
        fs_hz
    };
    if samples.len() > max_samples {
        samples.truncate(max_samples);
    }
    if samples.is_empty() {
        return None;
    }
    Some(encode_wav_mono_16bit_bytes(&samples, out_fs))
}

fn encode_wav_mono_16bit_bytes(samples: &[f64], fs_hz: u32) -> Vec<u8> {
    let num_samples = samples.len() as u32;
    let data_bytes = num_samples.saturating_mul(2);
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = fs_hz.saturating_mul(2);

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&fs_hz.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let pcm = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    out
}

/// Rolling 3-second 12 kHz mono audio ring buffer (using exact overlap-save 31-tap Blackman
/// decimation with zero block-boundary clicks) that snapshots short clips on BUSY assert and
/// periodic clear-channel background intervals for ML Channel-Busy training.
pub struct BusyClipRecorder {
    clip_dir: PathBuf,
    coeffs: [f64; DECIM4_TAPS],
    ring: VecDeque<f64>,
    decim_buf: Vec<f64>,
    last_busy: Option<bool>,
    clear_since: Option<Instant>,
    last_busy_clip_at: Option<Instant>,
    last_clear_clip_at: Option<Instant>,
    day_window_start: Instant,
    busy_clips_today: usize,
    clear_clips_today: usize,
    seq: u64,
}

impl BusyClipRecorder {
    pub fn new(log_dir: &Path) -> Self {
        let clip_dir = log_dir.join("ml_busy_clips");
        let _ = fs::create_dir_all(&clip_dir);
        prune_wav_dir(&clip_dir, MAX_BUSY_CLIPS_ON_DISK);
        Self {
            clip_dir,
            coeffs: decim4_lpf_coeffs(),
            ring: VecDeque::with_capacity(BUSY_CLIP_SAMPLES + 1024),
            decim_buf: Vec::with_capacity(DECIM4_TAPS + 4096),
            last_busy: None,
            clear_since: None,
            last_busy_clip_at: None,
            last_clear_clip_at: None,
            day_window_start: Instant::now(),
            busy_clips_today: 0,
            clear_clips_today: 0,
            seq: 0,
        }
    }

    /// Push a 48 kHz mono audio block using true overlap-save decimation (zero edge clamping).
    /// Clears the ring buffer on TX so our own transmitted audio never contaminates RX clips.
    pub fn push_audio_48k(&mut self, samples: &[f64], is_tx: bool) {
        if is_tx {
            self.ring.clear();
            self.decim_buf.clear();
            self.clear_since = None;
            return;
        }
        if samples.is_empty() {
            return;
        }
        self.decim_buf.extend_from_slice(samples);
        if self.decim_buf.len() < DECIM4_TAPS {
            return;
        }
        // Every output sample k uses self.decim_buf[4*k .. 4*k + DECIM4_TAPS] strictly in-bounds.
        // Consuming 4 * n_out samples leaves exactly DECIM4_TAPS - 1 (plus 0..3 remainder) samples
        // for seamless overlap into the next block.
        let n_out = (self.decim_buf.len() - DECIM4_TAPS) / 4 + 1;
        for k in 0..n_out {
            let start = k * 4;
            let mut acc = 0.0f64;
            for (j, &coef) in self.coeffs.iter().enumerate() {
                acc += coef * self.decim_buf[start + j];
            }
            if self.ring.len() >= BUSY_CLIP_SAMPLES {
                self.ring.pop_front();
            }
            self.ring.push_back(acc.clamp(-1.0, 1.0));
        }
        self.decim_buf.drain(..n_out * 4);
    }

    /// Inspect the current BUSY state and optionally save a labeled 12 kHz WAV clip.
    /// Returns `Some((label, saved_path, actual_dur_sec))` when a clip was written.
    pub fn maybe_capture(
        &mut self,
        busy: bool,
        now: Instant,
    ) -> Option<(&'static str, PathBuf, f64)> {
        if now.saturating_duration_since(self.day_window_start)
            >= Duration::from_secs(BUSY_CAP_RESET_SEC)
        {
            self.day_window_start = now;
            self.busy_clips_today = 0;
            self.clear_clips_today = 0;
        }

        let prev = self.last_busy;
        self.last_busy = Some(busy);

        if busy {
            self.clear_since = None;
            let transitioned = prev == Some(false);
            let rate_ok = self.last_busy_clip_at.is_none_or(|t| {
                now.saturating_duration_since(t) >= Duration::from_secs(BUSY_ASSERT_MIN_GAP_SEC)
            });
            if transitioned
                && rate_ok
                && self.busy_clips_today < MAX_BUSY_ASSERT_CLIPS_PER_DAY
                && self.ring.len() >= BUSY_CLIP_SAMPLES / 2
            {
                let (path, dur_sec) = self.write_ring_clip("busy_assert")?;
                self.last_busy_clip_at = Some(now);
                self.busy_clips_today += 1;
                return Some(("busy_assert", path, dur_sec));
            }
        } else {
            let since = *self.clear_since.get_or_insert(now);
            let dwelt =
                now.saturating_duration_since(since) >= Duration::from_secs(CLEAR_BG_DWELL_SEC);
            let rate_ok = self.last_clear_clip_at.is_none_or(|t| {
                now.saturating_duration_since(t) >= Duration::from_secs(CLEAR_BG_MIN_GAP_SEC)
            });
            if dwelt
                && rate_ok
                && self.clear_clips_today < MAX_CLEAR_BG_CLIPS_PER_DAY
                && self.ring.len() >= BUSY_CLIP_SAMPLES
            {
                let (path, dur_sec) = self.write_ring_clip("clear_bg")?;
                self.last_clear_clip_at = Some(now);
                self.clear_clips_today += 1;
                return Some(("clear_bg", path, dur_sec));
            }
        }
        None
    }

    fn write_ring_clip(&mut self, label: &str) -> Option<(PathBuf, f64)> {
        self.seq += 1;
        let stamp = Utc::now().format("%Y%m%d_%H%M%SZ");
        let fname = format!("{label}_{stamp}_{:03}.wav", self.seq);
        let path = self.clip_dir.join(fname);
        let samples: Vec<f64> = self.ring.iter().copied().collect();
        let dur_sec = (samples.len() as f64 / f64::from(ML_AUDIO_FS_HZ) * 100.0).round() / 100.0;
        write_wav_mono_16bit(&path, &samples, ML_AUDIO_FS_HZ).ok()?;
        prune_wav_dir(&self.clip_dir, MAX_BUSY_CLIPS_ON_DISK);
        Some((path, dur_sec))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedWatermarks {
    sent_audio_files: Vec<String>,
}

fn load_persisted_sent_audio(log_dir: &Path) -> VecDeque<String> {
    let path = log_dir.join("ml_watermarks.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return VecDeque::new();
    };
    let Ok(p) = serde_json::from_str::<PersistedWatermarks>(&raw) else {
        return VecDeque::new();
    };
    let mut q: VecDeque<String> = p.sent_audio_files.into_iter().collect();
    while q.len() > MAX_SENT_AUDIO_HISTORY {
        q.pop_front();
    }
    q
}

fn save_persisted_sent_audio(log_dir: &Path, sent: &VecDeque<String>) {
    let path = log_dir.join("ml_watermarks.json");
    let data = PersistedWatermarks {
        sent_audio_files: sent.iter().cloned().collect(),
    };
    if let Ok(text) = serde_json::to_string_pretty(&data) {
        let _ = fs::write(path, text);
    }
}

#[derive(Clone)]
struct Watermarks {
    session_offset: u64,
    sent_audio_order: VecDeque<String>,
    sent_audio_set: HashSet<String>,
}

impl Watermarks {
    fn from_disk(log_dir: &Path) -> Self {
        let order = load_persisted_sent_audio(log_dir);
        let set: HashSet<String> = order.iter().cloned().collect();
        Self {
            session_offset: 0,
            sent_audio_order: order,
            sent_audio_set: set,
        }
    }

    fn record_sent_audio(&mut self, name: String) {
        if self.sent_audio_set.insert(name.clone()) {
            self.sent_audio_order.push_back(name);
            while self.sent_audio_order.len() > MAX_SENT_AUDIO_HISTORY {
                if let Some(old) = self.sent_audio_order.pop_front() {
                    self.sent_audio_set.remove(&old);
                }
            }
        }
    }
}

struct IdentitySecrets {
    install_id: String,
    callsign_salt: String,
}

struct SharedState {
    status: MlTelemetryStatus,
    watermarks: Watermarks,
    pending_flush: bool,
    force_flush: bool,
    stop: bool,
}

/// Background opt-in ML training telemetry bundler, spooler, and uploader.
pub struct MlTelemetryService {
    cfg: MlTelemetryConfig,
    identity: Mutex<Option<IdentitySecrets>>,
    spool_dir: PathBuf,
    busy_recorder: Option<Mutex<BusyClipRecorder>>,
    shared: Arc<(Mutex<SharedState>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
    stopped: Arc<AtomicBool>,
}

impl MlTelemetryService {
    /// Start the service. When `cfg.enabled == false`, creates NO files on disk until the user
    /// explicitly opts in or clicks **Preview Bundle** in Setup.
    pub fn start(
        cfg: MlTelemetryConfig,
        transport: Option<Box<dyn HttpPostTransport>>,
    ) -> Arc<Self> {
        let spool_dir = cfg.log_dir.join("ml_telemetry_spool");
        let identity = if cfg.enabled {
            let _ = fs::create_dir_all(&spool_dir);
            sweep_stale_tmp_files(&spool_dir);
            Some(IdentitySecrets {
                install_id: load_or_create_install_id(&cfg.log_dir),
                callsign_salt: load_or_create_callsign_salt(&cfg.log_dir),
            })
        } else {
            None
        };
        let initial_queued = list_spool_zips(&spool_dir).len();
        let busy_recorder = if cfg.enabled && cfg.include_audio {
            Some(Mutex::new(BusyClipRecorder::new(&cfg.log_dir)))
        } else {
            None
        };
        let wm = if cfg.enabled {
            Watermarks::from_disk(&cfg.log_dir)
        } else {
            Watermarks {
                session_offset: 0,
                sent_audio_order: VecDeque::new(),
                sent_audio_set: HashSet::new(),
            }
        };
        let shared = Arc::new((
            Mutex::new(SharedState {
                status: MlTelemetryStatus {
                    enabled: cfg.enabled,
                    include_audio: cfg.enabled && cfg.include_audio,
                    uploaded: 0,
                    queued: initial_queued,
                    last_upload_utc: None,
                    last_error: None,
                },
                watermarks: wm,
                pending_flush: false,
                force_flush: false,
                stop: false,
            }),
            Condvar::new(),
        ));

        let stopped = Arc::new(AtomicBool::new(false));
        let svc = Arc::new(Self {
            cfg: cfg.clone(),
            identity: Mutex::new(identity),
            spool_dir,
            busy_recorder,
            shared: Arc::clone(&shared),
            worker: Mutex::new(None),
            stopped,
        });

        if cfg.enabled {
            let svc_w = Arc::clone(&svc);
            let mut tx: Box<dyn HttpPostTransport> = transport
                .unwrap_or_else(|| Box::new(CurlHttpPostTransport::new(&cfg.software_version, 25)));
            let handle = thread::Builder::new()
                .name("ohf-ml-telem".into())
                .spawn(move || svc_w.worker_loop(&mut *tx))
                .ok();
            *svc.worker.lock().unwrap() = handle;
        }
        svc
    }

    fn ensure_identity(&self) -> (String, String) {
        let mut guard = self.identity.lock().unwrap();
        if guard.is_none() {
            *guard = Some(IdentitySecrets {
                install_id: load_or_create_install_id(&self.cfg.log_dir),
                callsign_salt: load_or_create_callsign_salt(&self.cfg.log_dir),
            });
        }
        let id = guard.as_ref().unwrap();
        (id.install_id.clone(), id.callsign_salt.clone())
    }

    pub fn status(&self) -> MlTelemetryStatus {
        self.shared.0.lock().unwrap().status.clone()
    }

    /// Feed RX audio blocks from `ohf-rig`'s audio tap worker (no-op unless audio opt-in is enabled).
    pub fn push_audio(&self, samples: &[f64], is_tx: bool) {
        if let Some(ref rec) = self.busy_recorder {
            if let Ok(mut g) = rec.lock() {
                g.push_audio_48k(samples, is_tx);
            }
        }
    }

    /// Called from the BUSY watcher when BUSY state changes or ticks; returns `(label, path, dur_sec)` if captured.
    pub fn maybe_capture_busy_clip(&self, busy: bool) -> Option<(&'static str, PathBuf, f64)> {
        let rec = self.busy_recorder.as_ref()?;
        let mut g = rec.lock().ok()?;
        g.maybe_capture(busy, Instant::now())
    }

    /// Signal the background worker to bundle & upload after a QSO finishes.
    pub fn notify_qso_ended(&self) {
        if !self.cfg.enabled {
            return;
        }
        let (lock, cv) = &*self.shared;
        let mut st = lock.lock().unwrap();
        st.pending_flush = true;
        cv.notify_one();
    }

    /// Request an immediate bundle flush & upload (returns current status after signalling).
    pub fn trigger_upload_now(&self) -> Result<MlTelemetryStatus, String> {
        if !self.cfg.enabled {
            return Err("ML training telemetry upload is disabled (enable it in Setup first)".into());
        }
        let (lock, cv) = &*self.shared;
        {
            let mut st = lock.lock().unwrap();
            st.pending_flush = true;
            st.force_flush = true;
            cv.notify_one();
        }
        Ok(self.status())
    }

    /// Build a scrubbed preview `.zip` in `<log_dir>/ml_telemetry_preview.zip` without uploading
    /// or advancing upload watermarks, so the operator can inspect the exact output before opting in.
    pub fn build_preview(&self) -> Result<MlTelemetryPreviewSummary, String> {
        let (install_id, _) = self.ensure_identity();
        let preview_path = self.cfg.log_dir.join("ml_telemetry_preview.zip");
        let empty_wm = Watermarks {
            session_offset: 0,
            sent_audio_order: VecDeque::new(),
            sent_audio_set: HashSet::new(),
        };
        let built =
            self.build_bundle_to_path(&preview_path, &empty_wm, self.cfg.include_audio, None)?;
        Ok(MlTelemetryPreviewSummary {
            bundle_path: preview_path.to_string_lossy().into_owned(),
            zip_bytes: built.zip_bytes,
            event_count: built.event_count,
            audio_clip_count: built.audio_clip_count,
            install_id,
            rx_grid4: truncate_grid4(&self.cfg.local_grid),
            sample_events: built.sample_events,
        })
    }

    /// Spool any remaining session telemetry to disk and stop immediately (cancels in-flight `curl`).
    /// Never blocks shutdown on network I/O; spooled bundles drain on the next startup.
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        let (lock, cv) = &*self.shared;
        {
            let mut st = lock.lock().unwrap();
            st.pending_flush = true;
            st.stop = true;
            cv.notify_one();
        }
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    fn worker_loop(&self, transport: &mut dyn HttpPostTransport) {
        let mut last_idle_check = Instant::now();
        let mut retry_backoff_sec = 30u64;
        let mut next_retry_at = Instant::now();

        loop {
            let (do_flush, force, stopping) = {
                let (lock, cv) = &*self.shared;
                let mut st = lock.lock().unwrap();
                if !st.pending_flush && !st.stop {
                    let wait_for = Duration::from_secs(15);
                    let (guard, _) = cv.wait_timeout(st, wait_for).unwrap();
                    st = guard;
                }
                let periodic =
                    last_idle_check.elapsed() >= Duration::from_secs(IDLE_FLUSH_INTERVAL_SEC);
                let do_flush = st.pending_flush || periodic || st.stop;
                let force = st.force_flush || st.stop;
                let stopping = st.stop;
                st.pending_flush = false;
                st.force_flush = false;
                (do_flush, force, stopping)
            };

            if do_flush {
                last_idle_check = Instant::now();
                let min_events = if force { 1 } else { MIN_IDLE_FLUSH_EVENTS };
                if let Err(err) = self.spool_incremental_bundle(min_events) {
                    let mut st = self.shared.0.lock().unwrap();
                    st.status.last_error = Some(err);
                }
            }

            // Never start network uploads during shutdown: GUI/systemd has a 4-15s stop budget,
            // and spooled bundles will drain cleanly on the next startup.
            if stopping {
                break;
            }

            let spooled = list_spool_zips(&self.spool_dir);
            if !spooled.is_empty() && (force || Instant::now() >= next_retry_at) {
                match self.drain_spool(transport) {
                    Ok(()) => {
                        retry_backoff_sec = 30;
                        next_retry_at = Instant::now();
                    }
                    Err(err) => {
                        if self.stopped.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut st = self.shared.0.lock().unwrap();
                        st.status.last_error = Some(err);
                        st.status.queued = list_spool_zips(&self.spool_dir).len();
                        retry_backoff_sec = (retry_backoff_sec * 2).min(900);
                        next_retry_at = Instant::now() + Duration::from_secs(retry_backoff_sec);
                    }
                }
            } else {
                let mut st = self.shared.0.lock().unwrap();
                st.status.queued = spooled.len();
            }
        }
    }

    fn spool_incremental_bundle(&self, min_events: usize) -> Result<bool, String> {
        let wm_snapshot = {
            let st = self.shared.0.lock().unwrap();
            st.watermarks.clone()
        };
        let _ = fs::create_dir_all(&self.spool_dir);
        let stamp = Utc::now().format("%Y%m%d_%H%M%S_%3fZ");
        let tmp_path = self.spool_dir.join(format!("bundle_{stamp}.zip.tmp"));
        let final_path = self.spool_dir.join(format!("bundle_{stamp}.zip"));

        // Build with graceful fallback if a very noisy/incompressible batch ever approaches the cap.
        let built = match self.build_bundle_to_path(
            &tmp_path,
            &wm_snapshot,
            self.cfg.include_audio,
            None,
        ) {
            Ok(b) => b,
            Err(_) => {
                // Retry with JSONL-only smaller raw budget so spooling can never permanently wedge.
                self.build_bundle_to_path(&tmp_path, &wm_snapshot, false, Some(MAX_JSONL_BUNDLE_BYTES))?
            }
        };

        if built.event_count < min_events && built.audio_clip_count == 0 {
            let _ = fs::remove_file(&tmp_path);
            return Ok(false);
        }
        fs::rename(&tmp_path, &final_path)
            .map_err(|e| format!("failed to finalize spooled telemetry bundle: {e}"))?;

        // Clean up bundled ml_busy_clips on disk so headless Pis don't accumulate old clips.
        for clip_path in &built.bundled_busy_clip_paths {
            let _ = fs::remove_file(clip_path);
        }

        // Advance watermarks, persist sent audio history, and enforce bounded spool size.
        {
            let mut st = self.shared.0.lock().unwrap();
            st.watermarks = built.new_watermarks;
            save_persisted_sent_audio(&self.cfg.log_dir, &st.watermarks.sent_audio_order);
            enforce_spool_cap(&self.spool_dir, MAX_SPOOL_BUNDLES);
            st.status.queued = list_spool_zips(&self.spool_dir).len();
        }
        Ok(true)
    }

    fn drain_spool(&self, transport: &mut dyn HttpPostTransport) -> Result<(), String> {
        let url = self.cfg.endpoint_url.trim();
        validate_endpoint_url(url)?;
        if self.cfg.simulated_udp_block && !is_loopback_url(url) {
            return Err("ML telemetry upload blocked under simulated --backend udp".into());
        }
        let (install_id, _) = self.ensure_identity();
        let zips = list_spool_zips(&self.spool_dir);
        for path in zips {
            if self.stopped.load(Ordering::Relaxed) {
                break;
            }
            let has_audio = bundle_has_audio(&path);
            let headers = [
                ("X-OHF-Schema", ML_TELEMETRY_SCHEMA_VERSION.to_string()),
                ("X-OHF-Version", self.cfg.software_version.clone()),
                ("X-OHF-Install-Id", install_id.clone()),
                (
                    "X-OHF-Has-Audio",
                    if has_audio { "1" } else { "0" }.to_owned(),
                ),
            ];
            transport.post_zip(url, &path, &headers, &self.stopped)?;
            let _ = fs::remove_file(&path);
            let now_utc = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
            let mut st = self.shared.0.lock().unwrap();
            st.status.uploaded += 1;
            st.status.last_upload_utc = Some(now_utc);
            st.status.last_error = None;
            st.status.queued = list_spool_zips(&self.spool_dir).len();
        }
        Ok(())
    }

    fn build_bundle_to_path(
        &self,
        out_path: &Path,
        wm: &Watermarks,
        include_audio: bool,
        max_raw_jsonl_override: Option<usize>,
    ) -> Result<BuiltBundle, String> {
        let (install_id, callsign_salt) = self.ensure_identity();
        let mut new_wm = wm.clone();

        // 1. Collect candidate audio clips (only when operator explicitly opted into audio
        //    AND strictly matching our generated filename patterns).
        let mut audio_entries: Vec<(String, Vec<u8>)> = Vec::new();
        let mut bundled_busy_clip_paths: Vec<PathBuf> = Vec::new();
        let mut included_audio_basenames: HashSet<String> = HashSet::new();
        // Reserve 512 KiB for JSONL + manifest + zip framing under the 2.6 MiB client audio cap.
        let mut audio_budget = MAX_AUDIO_BUNDLE_BYTES.saturating_sub(512 * 1024);

        if include_audio {
            let busy_dir = self.cfg.log_dir.join("ml_busy_clips");
            for path in newest_generated_wavs(&busy_dir, MAX_BUSY_CLIPS_PER_BUNDLE) {
                let Some(base) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                    continue;
                };
                if new_wm.sent_audio_set.contains(&base) {
                    continue;
                }
                if let Some(wav_bytes) = load_and_prepare_wav_for_bundle(&path, BUSY_CLIP_SAMPLES) {
                    if wav_bytes.len() <= audio_budget {
                        audio_budget -= wav_bytes.len();
                        included_audio_basenames.insert(base.clone());
                        new_wm.record_sent_audio(base.clone());
                        bundled_busy_clip_paths.push(path);
                        audio_entries.push((base, wav_bytes));
                    }
                }
            }
            let failed_dir = self.cfg.log_dir.join("failed_bursts");
            for path in newest_generated_wavs(&failed_dir, MAX_FAILED_WAVS_PER_BUNDLE) {
                let Some(base) = path.file_name().and_then(|s| s.to_str()).map(str::to_owned) else {
                    continue;
                };
                if new_wm.sent_audio_set.contains(&base) {
                    continue;
                }
                if let Some(wav_bytes) =
                    load_and_prepare_wav_for_bundle(&path, MAX_FAILED_BURST_CLIP_SAMPLES)
                {
                    if wav_bytes.len() <= audio_budget {
                        audio_budget -= wav_bytes.len();
                        included_audio_basenames.insert(base.clone());
                        new_wm.record_sent_audio(base.clone());
                        audio_entries.push((base, wav_bytes));
                    }
                }
            }
        }

        // 2. Scrub new session JSONL events with exact per-line byte offset tracking so stopping
        //    at `max_jsonl_raw` NEVER skips unread lines on the next flush.
        let mut scrubbed_lines: Vec<String> = Vec::new();
        let mut sample_events: Vec<JsonValue> = Vec::new();
        let mut kind_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut jsonl_bytes = 0usize;
        let max_jsonl_raw = max_raw_jsonl_override.unwrap_or(MAX_JSONL_BUNDLE_BYTES * 3);

        if let Some(ref session_path) = self.cfg.session_log_path {
            if let Ok(lines_with_offsets) = read_new_lines_with_offsets(session_path, wm.session_offset)
            {
                for (line, end_offset) in lines_with_offsets {
                    if jsonl_bytes >= max_jsonl_raw {
                        break;
                    }
                    new_wm.session_offset = end_offset;
                    if let Some(ev) =
                        scrub_session_event(&line, &callsign_salt, &included_audio_basenames)
                    {
                        if let Some(k) = ev.get("kind").and_then(JsonValue::as_str) {
                            *kind_counts.entry(k.to_owned()).or_insert(0) += 1;
                        }
                        if sample_events.len() < 5 {
                            sample_events.push(ev.clone());
                        }
                        if let Ok(mut s) = serde_json::to_string(&ev) {
                            s.push('\n');
                            jsonl_bytes += s.len();
                            scrubbed_lines.push(s);
                        }
                    }
                }
            }
        }

        let event_count = scrubbed_lines.len();
        let audio_clip_count = audio_entries.len();
        let has_audio = audio_clip_count > 0;
        let (cat_rig_model, cat_rig_name) = self
            .cfg
            .cat_info_fn
            .as_ref()
            .map(|f| {
                let (m, n) = f();
                (m, n.and_then(|s| sanitize_rig_name(&s)))
            })
            .unwrap_or((None, None));

        let manifest = json!({
            "schema_version": ML_TELEMETRY_SCHEMA_VERSION,
            "created_utc": Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "software_version": self.cfg.software_version,
            "os": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "install_id": install_id,
            "rx_grid4": truncate_grid4(&self.cfg.local_grid),
            "cat_rig_model": cat_rig_model,
            "cat_rig_name": cat_rig_name,
            "has_audio": has_audio,
            "event_count": event_count,
            "audio_clip_count": audio_clip_count,
            "event_kinds": kind_counts,
            "audio_clips": audio_entries.iter().map(|(name, _)| format!("audio/{name}")).collect::<Vec<_>>(),
            "privacy_policy": "allowlist-only; callsigns pseudonymized with local secret 256-bit salt (never transmitted); grids truncated to 4-char Maidenhead; no chat/files/filenames/passcodes/paths",
        });

        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let file = File::create(out_path)
            .map_err(|e| format!("failed to create telemetry bundle {}: {e}", out_path.display()))?;
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file("manifest.json", opts)
            .map_err(|e| format!("zip manifest error: {e}"))?;
        let manifest_str = serde_json::to_string_pretty(&manifest).unwrap_or_default();
        zip.write_all(manifest_str.as_bytes())
            .map_err(|e| format!("zip manifest write error: {e}"))?;

        zip.start_file("telemetry.jsonl", opts)
            .map_err(|e| format!("zip jsonl error: {e}"))?;
        for line in &scrubbed_lines {
            zip.write_all(line.as_bytes())
                .map_err(|e| format!("zip jsonl write error: {e}"))?;
        }

        for (base, bytes) in &audio_entries {
            zip.start_file(format!("audio/{base}"), opts)
                .map_err(|e| format!("zip audio entry error: {e}"))?;
            zip.write_all(bytes)
                .map_err(|e| format!("zip audio write error: {e}"))?;
        }

        zip.finish().map_err(|e| format!("zip finish error: {e}"))?;

        let zip_bytes = fs::metadata(out_path)
            .map(|m| m.len() as usize)
            .unwrap_or(0);
        let cap = if has_audio {
            MAX_AUDIO_BUNDLE_BYTES
        } else {
            MAX_JSONL_BUNDLE_BYTES
        };
        if zip_bytes > cap {
            let _ = fs::remove_file(out_path);
            return Err(format!(
                "telemetry bundle exceeded size cap ({zip_bytes} > {cap} bytes)"
            ));
        }

        Ok(BuiltBundle {
            zip_bytes,
            event_count,
            audio_clip_count,
            sample_events,
            bundled_busy_clip_paths,
            new_watermarks: new_wm,
        })
    }
}

struct BuiltBundle {
    zip_bytes: usize,
    event_count: usize,
    audio_clip_count: usize,
    sample_events: Vec<JsonValue>,
    bundled_busy_clip_paths: Vec<PathBuf>,
    new_watermarks: Watermarks,
}

/// Read complete `\n`-terminated lines starting at `start_offset`, returning `(line, end_offset)`
/// for every line so incremental watermarks advance accurately even when capped mid-file.
fn read_new_lines_with_offsets(
    path: &Path,
    start_offset: u64,
) -> std::io::Result<Vec<(String, u64)>> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    let eff_start = if start_offset > len { 0 } else { start_offset };
    f.seek(SeekFrom::Start(eff_start))?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_nl) = buf[cursor..].iter().position(|&b| b == b'\n') {
        let end = cursor + rel_nl + 1;
        let line = String::from_utf8_lossy(&buf[cursor..cursor + rel_nl])
            .trim()
            .to_owned();
        let abs_end = eff_start + (end as u64);
        if !line.is_empty() {
            out.push((line, abs_end));
        }
        cursor = end;
    }
    Ok(out)
}

fn newest_generated_wavs(dir: &Path, max_count: usize) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ok_name = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(is_safe_generated_wav_name);
        if !ok_name {
            continue;
        }
        let mt = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        items.push((mt, p));
    }
    items.sort_by_key(|a| std::cmp::Reverse(a.0));
    items.into_iter().take(max_count).map(|(_, p)| p).collect()
}

fn prune_wav_dir(dir: &Path, max_keep: usize) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
        {
            let mt = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            items.push((mt, p));
        }
    }
    if items.len() <= max_keep {
        return;
    }
    items.sort_by_key(|a| a.0);
    for (_, old) in &items[..items.len() - max_keep] {
        let _ = fs::remove_file(old);
    }
}

fn sweep_stale_tmp_files(spool_dir: &Path) {
    let Ok(rd) = fs::read_dir(spool_dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_file()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(".zip.tmp"))
        {
            let _ = fs::remove_file(p);
        }
    }
}

fn list_spool_zips(spool_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(spool_dir) else {
        return Vec::new();
    };
    let mut items: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"))
        })
        .collect();
    items.sort();
    items
}

fn enforce_spool_cap(spool_dir: &Path, max_bundles: usize) {
    let zips = list_spool_zips(spool_dir);
    if zips.len() > max_bundles {
        for old in &zips[..zips.len() - max_bundles] {
            let _ = fs::remove_file(old);
        }
    }
}

fn bundle_has_audio(zip_path: &Path) -> bool {
    let Ok(file) = File::open(zip_path) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    let Ok(mut mf) = archive.by_name("manifest.json") else {
        return false;
    };
    let mut text = String::new();
    if mf.read_to_string(&mut text).is_err() {
        return false;
    }
    serde_json::from_str::<JsonValue>(&text)
        .ok()
        .and_then(|v| v.get("has_audio").and_then(JsonValue::as_bool))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(1);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ohf_ml_telem_{label}_{}_{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    type RecordedUpload = (String, Vec<u8>, Vec<(String, String)>);

    struct MockPostTransport {
        uploads: Arc<Mutex<Vec<RecordedUpload>>>,
        fail_remaining: Arc<Mutex<usize>>,
    }

    impl HttpPostTransport for MockPostTransport {
        fn post_zip(
            &mut self,
            url: &str,
            zip_path: &Path,
            headers: &[(&str, String)],
            cancel: &AtomicBool,
        ) -> Result<String, String> {
            if cancel.load(Ordering::Relaxed) {
                return Err("cancelled".into());
            }
            let mut rem = self.fail_remaining.lock().unwrap();
            if *rem > 0 {
                *rem -= 1;
                return Err("simulated network outage".into());
            }
            drop(rem);
            let bytes = fs::read(zip_path).map_err(|e| e.to_string())?;
            let hdrs = headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect();
            self.uploads
                .lock()
                .unwrap()
                .push((url.to_owned(), bytes, hdrs));
            Ok(r#"{"ok":true,"id":"mock"}"#.into())
        }
    }

    #[test]
    fn scrubber_uses_secret_salt_strips_all_pii_and_preserves_busy_branches_and_rig() {
        let dir = temp_dir("privacy");
        let log_path = dir.join("ohf_session_NT7S_test.jsonl");
        let lines = [
            json!({
                "ts_utc": "2026-12-20T12:00:00Z",
                "kind": "startup",
                "callsign": "NT7S-7",
                "grid": "CN85kc",
                "version": "0.6.1",
                "profile_id": "us-fcc",
                "min_gear": "G0",
                "log_dir": "/home/jason/secret_folder",
                "rx_dir": "C:\\Users\\jason\\Documents",
                "aprs_passcode": "99999"
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:05Z",
                "kind": "rx",
                "detected": true,
                "hdr_ok": true,
                "pay_ok": true,
                "ftype": "DATA",
                "src": "K7XYZ-1",
                "dst": "NT7S-7",
                "gear": "G4",
                "snr_db": 18.2,
                "evm_db": -21.5,
                "cw_notched": true,
                "cw_notched_bins": 3,
                "h_profile_db": [-1.2, 0.0, 0.4],
                "saved_wav": "/home/jason/.local/share/failed_bursts/burst1.wav",
                "chat_text": "SECRET PRIVATE MESSAGE DO NOT UPLOAD"
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:06Z",
                "kind": "acm_step",
                "trigger": "sack_ack",
                "peer": "K7XYZ-1",
                "prev_gear": "G3",
                "next_gear": "G4",
                "peer_rec_gear": "G5",
                "min_gear": "G0",
                "max_gear": "G7",
                "acked": true,
                "rv_used": 0,
                "rx_snr_db": 18.5,
                "snr_ewma_db": 17.8,
                "dial_freq_hz": 14105000
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:07Z",
                "kind": "busy_snapshot",
                "reason": "busy_change",
                "channel_busy": true,
                "branch": "tonal+peak",
                "votes": "3/5",
                "band": "40m|narrow",
                "in_band_dbfs": -32.1,
                "secret_leak": "NT7S_LEAK_TOKEN"
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:08Z",
                "kind": "ohfd_rx",
                "tier": "OHFD30",
                "src": "VK2FABC",
                "grid": "QF56od",
                "snr_2500_db": -22.5,
                "raw_hex": "deadbeef"
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:09Z",
                "kind": "shutdown",
                "cat_rig_model": 3073,
                "cat_rig_name": "Icom IC-7300",
                "frames_tx": 12
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:10Z",
                "kind": "file_rx_complete",
                "name": "my_tax_return_2026.pdf",
                "path": "/home/jason/inbox/my_tax_return_2026.pdf"
            }),
            json!({
                "ts_utc": "2026-12-20T12:00:12Z",
                "kind": "igate",
                "status": "OHF_APRS_PASSCODE=12345"
            }),
        ];
        let content: String = lines
            .iter()
            .map(|v| format!("{}\n", serde_json::to_string(v).unwrap()))
            .collect();
        fs::write(&log_path, content).unwrap();

        let svc = MlTelemetryService::start(
            MlTelemetryConfig {
                enabled: false,
                include_audio: false,
                endpoint_url: DEFAULT_ML_TELEMETRY_URL.into(),
                log_dir: dir.clone(),
                session_log_path: Some(log_path),
                software_version: "0.6.1".into(),
                local_grid: "CN85kc".into(),
                cat_info_fn: Some(Arc::new(|| (Some(3073), Some("Icom IC-7300".into())))),
                simulated_udp_block: false,
            },
            None,
        );

        // Disabled service must NOT create install_id or salt files on disk until preview/opt-in!
        assert!(!dir.join("ml_install_id.txt").exists());
        assert!(!dir.join("ml_callsign_salt.txt").exists());

        let preview = svc.build_preview().unwrap();
        assert_eq!(preview.event_count, 6);
        assert_eq!(preview.audio_clip_count, 0);
        assert_eq!(preview.rx_grid4.as_deref(), Some("CN85"));

        let secret_salt = fs::read_to_string(dir.join("ml_callsign_salt.txt"))
            .unwrap()
            .trim()
            .to_owned();
        assert_eq!(secret_salt.len(), 64);

        let f = File::open(&preview.bundle_path).unwrap();
        let mut archive = zip::ZipArchive::new(f).unwrap();
        let mut all_text = String::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let mut s = String::new();
            entry.read_to_string(&mut s).unwrap();
            all_text.push_str(&s);
        }
        // Verify public install_id hash != secret-salted callsign hash (cannot brute-force from install_id!)
        let naive_hash = hash_callsign(&preview.install_id, "NT7S-7");
        assert!(!all_text.contains(&naive_hash));
        assert!(!all_text.contains(&secret_salt));
        for forbidden in [
            "NT7S",
            "K7XYZ",
            "VK2FABC",
            "CN85kc",
            "QF56od",
            "secret_folder",
            "Users\\jason",
            "99999",
            "12345",
            "SECRET PRIVATE MESSAGE",
            "my_tax_return_2026.pdf",
            "file_rx_complete",
            "OHF_APRS_PASSCODE",
            "burst1.wav",
            "NT7S_LEAK_TOKEN",
            "deadbeef",
        ] {
            assert!(
                !all_text.contains(forbidden),
                "scrubbed bundle leaked forbidden string '{forbidden}'!\n{all_text}"
            );
        }
        assert!(all_text.contains("\"branch\":\"tonal+peak\""));
        assert!(all_text.contains("\"votes\":\"3/5\""));
        assert!(all_text.contains("\"band\":\"40m|narrow\""));
        assert!(all_text.contains("\"cat_rig_model\":3073"));
        assert!(all_text.contains("\"cat_rig_name\":\"Icom IC-7300\""));
        assert!(all_text.contains("\"profile_id\":\"us-fcc\""));
        assert!(all_text.contains("\"min_gear\":\"G0\""));
        assert!(all_text.contains("\"QF56\""));

        svc.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_url_rejects_domain_suffix_and_userinfo_bypasses() {
        assert!(is_loopback_url("http://127.0.0.1:8787/v1/telemetry"));
        assert!(is_loopback_url("http://localhost:8787/v1/telemetry"));
        assert!(is_loopback_url("http://[::1]:8787/v1/telemetry"));
        assert!(is_loopback_url("https://[::1]/v1/telemetry"));
        assert!(!is_loopback_url("http://localhost.attacker.com/v1/telemetry"));
        assert!(!is_loopback_url("http://127.0.0.1.nip.io/v1/telemetry"));
        assert!(!is_loopback_url("http://localhost@attacker.com/v1/telemetry"));
        assert!(!is_loopback_url("http://evil.example/v1/telemetry"));
        assert!(validate_endpoint_url(DEFAULT_ML_TELEMETRY_URL).is_ok());
        assert!(validate_endpoint_url("https://").is_err());
        assert!(validate_endpoint_url("https:///v1/telemetry").is_err());
        assert!(validate_endpoint_url("https://user:pass@example.com/v1/telemetry").is_err());
        assert!(validate_endpoint_url("https://example.com:bad/v1/telemetry").is_err());
        assert!(validate_endpoint_url("http://localhost.attacker.com/v1/telemetry").is_err());
    }

    #[test]
    fn install_id_and_salt_files_use_0600_mode_on_unix() {
        let dir = temp_dir("priv_perms");
        let id = load_or_create_install_id(&dir);
        let salt = load_or_create_callsign_salt(&dir);
        assert!(is_valid_uuid(&id));
        assert_eq!(salt.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let id_mode = fs::metadata(dir.join("ml_install_id.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            let salt_mode = fs::metadata(dir.join("ml_callsign_salt.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(id_mode, 0o600, "ml_install_id.txt must be 0600");
            assert_eq!(salt_mode, 0o600, "ml_callsign_salt.txt must be 0600");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrub_busy_snapshot_accepts_live_detector_and_drops_unknown_keys() {
        let mut det = ohf_rig::ChannelBusyDetector::new(ohf_rig::BusyDetectorConfig::default());
        det.request_band_context(Some("40m|narrow"), true);
        // Deterministic pseudo-white noise so the detector learns a real sub-band floor, then a
        // strong 1 kHz tone so wideband+tonal+peak branches trip.
        let mut lcg: u64 = 0x1234_5678_9abc_def0;
        let mut next_noise = || -> f64 {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let u = ((lcg >> 33) as f64) / ((1u64 << 31) as f64) - 0.5;
            u * 0.002
        };
        // First exercise startup_tonal before floor history settles, then warm up and trip wideband+tonal+peak.
        let loud: Vec<f64> = (0..4800)
            .map(|i| 0.35 * (2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 48_000.0).sin())
            .collect();
        det.push(&loud);
        let startup_snap = det.busy_levels_snapshot();
        let mut raw_startup = JsonMap::new();
        raw_startup.insert("ts_utc".into(), json!("2026-12-20T12:00:00Z"));
        raw_startup.insert("kind".into(), json!("busy_snapshot"));
        for (k, v) in startup_snap.fields {
            raw_startup.insert(k, v);
        }
        let scrubbed_startup =
            scrub_session_event(&JsonValue::Object(raw_startup).to_string(), "salt", &HashSet::new())
                .expect("startup busy_snapshot");
        assert_eq!(
            scrubbed_startup.get("branch").and_then(JsonValue::as_str),
            Some("startup_tonal")
        );

        let mut det2 = ohf_rig::ChannelBusyDetector::new(ohf_rig::BusyDetectorConfig::default());
        det2.request_band_context(Some("40m|narrow"), true);
        for _ in 0..35 {
            let quiet: Vec<f64> = (0..4800).map(|_| next_noise()).collect();
            det2.push(&quiet);
        }
        for _ in 0..6 {
            det2.push(&loud);
        }
        let snap = det2.busy_levels_snapshot();
        let period = det2.take_period_stats();
        let mut raw = JsonMap::new();
        raw.insert("ts_utc".into(), json!("2026-12-20T12:00:00Z"));
        raw.insert("kind".into(), json!("busy_snapshot"));
        raw.insert("reason".into(), json!("periodic"));
        raw.insert("channel_busy".into(), json!(true));
        raw.insert("ignore_busy".into(), json!(false));
        raw.insert("narrow_only".into(), json!(true));
        raw.insert("dial_freq_hz".into(), json!(7_104_000));
        for (k, v) in snap.fields {
            raw.insert(k, v);
        }
        raw.insert("period".into(), period);
        // Inject unreviewed numeric, boolean, and string keys: all MUST be dropped by the allowlist.
        raw.insert("unreviewed_numeric".into(), json!(12345));
        raw.insert("unreviewed_bool".into(), json!(true));
        raw.insert("secret_leak".into(), json!("TOP_SECRET"));

        let line = JsonValue::Object(raw).to_string();
        let scrubbed = scrub_session_event(&line, "salt", &HashSet::new()).expect("busy_snapshot");
        let obj = scrubbed.as_object().unwrap();
        assert_eq!(obj.get("reason").and_then(JsonValue::as_str), Some("periodic"));
        assert_eq!(obj.get("band").and_then(JsonValue::as_str), Some("40m|narrow"));
        assert!(obj.get("in_band_dbfs").is_some());
        assert!(obj.get("votes").and_then(JsonValue::as_str).is_some());
        assert!(obj.get("branch").and_then(JsonValue::as_str).is_some_and(|b| b.contains("tonal")));
        assert!(obj.get("branch_margins_db").and_then(JsonValue::as_object).is_some());
        assert!(obj.get("inputs").and_then(JsonValue::as_object).is_some());
        assert!(obj.get("period").and_then(JsonValue::as_object).is_some());
        assert!(!obj.contains_key("unreviewed_numeric"));
        assert!(!obj.contains_key("unreviewed_bool"));
        assert!(!obj.contains_key("secret_leak"));
    }

    #[test]
    fn curl_transport_posts_retries_and_cancels_promptly_on_stop() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let dir = temp_dir("curl_loopback");
        let zip_path = dir.join("bundle.zip");
        fs::write(&zip_path, b"PK\x03\x04test-zip-payload").unwrap();
        let mut transport = CurlHttpPostTransport::new("0.6.1", 25);
        let headers = [
            ("X-OHF-Schema", "1".to_owned()),
            ("X-OHF-Install-Id", "11111111-2222-4333-8444-555555555555".to_owned()),
            ("X-OHF-Has-Audio", "0".to_owned()),
        ];

        // 1) Happy-path 202 Accepted: verify real curl POST headers + body bytes.
        let listener_ok = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_ok = listener_ok.local_addr().unwrap().port();
        let req_capture = Arc::new(Mutex::new(Vec::<u8>::new()));
        let cap_clone = Arc::clone(&req_capture);
        let srv_ok = thread::spawn(move || {
            let (mut stream, _) = listener_ok.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let mut buf = [0u8; 4096];
            let mut all = Vec::new();
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n]);
                if all.windows(16).any(|w| w == b"test-zip-payload") {
                    break;
                }
            }
            *cap_clone.lock().unwrap() = all;
            let body = r#"{"ok":true,"id":"test"}"#;
            let resp = format!(
                "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let cancel_ok = AtomicBool::new(false);
        let res_ok = transport.post_zip(
            &format!("http://127.0.0.1:{port_ok}/v1/telemetry"),
            &zip_path,
            &headers,
            &cancel_ok,
        );
        let _ = srv_ok.join();
        assert!(res_ok.is_ok(), "real curl POST should succeed: {res_ok:?}");
        let raw_req = String::from_utf8_lossy(&req_capture.lock().unwrap()).to_string();
        assert!(raw_req.starts_with("POST /v1/telemetry "), "{raw_req}");
        assert!(raw_req.to_ascii_lowercase().contains("x-ohf-schema: 1"));
        assert!(raw_req.contains("test-zip-payload"));

        // 2) Non-2xx (500) returns Err so the worker keeps the bundle queued for retry.
        let listener_err = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_err = listener_err.local_addr().unwrap().port();
        let srv_err = thread::spawn(move || {
            let (mut stream, _) = listener_err.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom",
            );
        });
        let res_err = transport.post_zip(
            &format!("http://127.0.0.1:{port_err}/v1/telemetry"),
            &zip_path,
            &headers,
            &cancel_ok,
        );
        let _ = srv_err.join();
        assert!(
            res_err.as_ref().is_err_and(|e| e.contains("HTTP 500")),
            "expected HTTP 500 err, got: {res_err:?}"
        );

        // 3) Stalled server: flipping cancel kills in-flight curl promptly (well below --max-time).
        let listener_stall = TcpListener::bind("127.0.0.1:0").unwrap();
        let port_stall = listener_stall.local_addr().unwrap().port();
        let release_stall = Arc::new(AtomicBool::new(false));
        let rel_clone = Arc::clone(&release_stall);
        let srv_stall = thread::spawn(move || {
            if let Ok((_stream, _)) = listener_stall.accept() {
                while !rel_clone.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        });
        let cancel_stall = Arc::new(AtomicBool::new(false));
        let cancel_trigger = Arc::clone(&cancel_stall);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_trigger.store(true, Ordering::Relaxed);
        });
        let t0 = Instant::now();
        let res_cancel = transport.post_zip(
            &format!("http://127.0.0.1:{port_stall}/v1/telemetry"),
            &zip_path,
            &headers,
            &cancel_stall,
        );
        let elapsed = t0.elapsed();
        release_stall.store(true, Ordering::Relaxed);
        let _ = trigger.join();
        let _ = srv_stall.join();
        assert!(
            res_cancel
                .as_ref()
                .is_err_and(|e| e.contains("cancelled")),
            "expected cancel error, got: {res_cancel:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "stop() cancel took too long ({elapsed:?})"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overlap_save_streaming_decimation_matches_single_shot_without_clicks() {
        let dir = temp_dir("decim_continuity");
        let mut rec = BusyClipRecorder::new(&dir);
        let n_total = 4800 * 4;
        let full: Vec<f64> = (0..n_total)
            .map(|i| {
                let t = (i as f64) / 48_000.0;
                0.35 * (2.0 * std::f64::consts::PI * 1100.0 * t).sin()
                    + 0.20 * (2.0 * std::f64::consts::PI * 2300.0 * t).cos()
            })
            .collect();
        let single_shot = decimate_48k_to_12k(&full);
        // Feed in irregular callback chunk sizes (512, 480, 960, 733...)
        let mut pos = 0;
        let chunks = [512usize, 480, 960, 733, 1024, 317];
        let mut ci = 0;
        while pos < full.len() {
            let step = chunks[ci % chunks.len()].min(full.len() - pos);
            rec.push_audio_48k(&full[pos..pos + step], false);
            pos += step;
            ci += 1;
        }
        let streamed: Vec<f64> = rec.ring.iter().copied().collect();
        assert_eq!(streamed.len(), single_shot.len());
        let max_err = streamed
            .iter()
            .zip(single_shot.iter())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        assert!(
            max_err < 1e-12,
            "overlap-save decimation diverged from single-shot by {max_err:e}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uploader_spools_retries_and_tracks_incremental_watermarks() {
        let dir = temp_dir("upload");
        let log_path = dir.join("ohf_session_test.jsonl");
        fs::write(
            &log_path,
            format!(
                "{}\n",
                json!({"ts_utc":"2026-12-20T12:00:00Z","kind":"acm_step","trigger":"sack_ack","prev_gear":"G2","next_gear":"G3","acked":true,"rv_used":0})
            ),
        )
        .unwrap();

        let uploads = Arc::new(Mutex::new(Vec::new()));
        let fail_rem = Arc::new(Mutex::new(1usize));
        let mock = Box::new(MockPostTransport {
            uploads: Arc::clone(&uploads),
            fail_remaining: Arc::clone(&fail_rem),
        });

        let svc = MlTelemetryService::start(
            MlTelemetryConfig {
                enabled: true,
                include_audio: false,
                endpoint_url: DEFAULT_ML_TELEMETRY_URL.into(),
                log_dir: dir.clone(),
                session_log_path: Some(log_path.clone()),
                software_version: "0.6.1".into(),
                local_grid: "CN85".into(),
                cat_info_fn: None,
                simulated_udp_block: false,
            },
            Some(mock),
        );

        svc.trigger_upload_now().unwrap();
        let t0 = Instant::now();
        while svc.status().last_error.is_none() && t0.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(svc.status().queued, 1);
        assert_eq!(svc.status().uploaded, 0);

        svc.trigger_upload_now().unwrap();
        let t1 = Instant::now();
        while svc.status().uploaded == 0 && t1.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(svc.status().uploaded, 1);
        assert_eq!(svc.status().queued, 0);
        assert_eq!(uploads.lock().unwrap().len(), 1);

        // No new events -> no duplicate bundle
        svc.trigger_upload_now().unwrap();
        thread::sleep(Duration::from_millis(120));
        assert_eq!(uploads.lock().unwrap().len(), 1);

        svc.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn simulated_udp_blocks_public_endpoint_and_arbitrary_wav_names_rejected() {
        assert!(is_safe_generated_wav_name("busy_assert_20261220_120000Z_001.wav"));
        assert!(is_safe_generated_wav_name("clear_bg_20261220_120000Z_002.wav"));
        assert!(is_safe_generated_wav_name("20261220_120000Z_01_G4_seq12_crcfail.wav"));
        assert!(!is_safe_generated_wav_name("NT7S_my_private_qso.wav"));
        assert!(!is_safe_generated_wav_name("../evil.wav"));

        let dir = temp_dir("udp_guard");
        let log_path = dir.join("ohf_session_udp.jsonl");
        fs::write(
            &log_path,
            format!(
                "{}\n",
                json!({"ts_utc":"2026-12-20T12:00:00Z","kind":"tx","ftype":"DATA","gear":"G2","rv":0})
            ),
        )
        .unwrap();

        let uploads = Arc::new(Mutex::new(Vec::new()));
        let mock = Box::new(MockPostTransport {
            uploads: Arc::clone(&uploads),
            fail_remaining: Arc::new(Mutex::new(0)),
        });

        let svc = MlTelemetryService::start(
            MlTelemetryConfig {
                enabled: true,
                include_audio: false,
                endpoint_url: DEFAULT_ML_TELEMETRY_URL.into(),
                log_dir: dir.clone(),
                session_log_path: Some(log_path),
                software_version: "0.6.1".into(),
                local_grid: "CN85".into(),
                cat_info_fn: None,
                simulated_udp_block: true,
            },
            Some(mock),
        );
        svc.trigger_upload_now().unwrap();
        let t0 = Instant::now();
        while svc.status().last_error.is_none() && t0.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(svc
            .status()
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("simulated --backend udp"));
        assert_eq!(uploads.lock().unwrap().len(), 0);
        svc.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn busy_clip_recorder_captures_assert_and_clear_clips_at_12khz() {
        let dir = temp_dir("busy_clips");
        let mut rec = BusyClipRecorder::new(&dir);
        let t0 = Instant::now();
        let block: Vec<f64> = (0..4800)
            .map(|i| 0.25 * (2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 48_000.0).sin())
            .collect();
        for _ in 0..32 {
            rec.push_audio_48k(&block, false);
        }
        assert!(rec.maybe_capture(false, t0).is_none());
        let (lbl, p1, dur1) = rec
            .maybe_capture(true, t0 + Duration::from_secs(1))
            .expect("clear->busy should capture clip");
        assert_eq!(lbl, "busy_assert");
        assert!((2.9..=3.01).contains(&dur1));
        assert!(p1.is_file());
        assert!(rec.maybe_capture(false, t0 + Duration::from_secs(2)).is_none());
        assert!(rec.maybe_capture(true, t0 + Duration::from_secs(3)).is_none());
        assert!(rec.maybe_capture(false, t0 + Duration::from_secs(4)).is_none());
        let (lbl2, p2, dur2) = rec
            .maybe_capture(false, t0 + Duration::from_secs(20))
            .expect("sustained clear should capture clear_bg clip");
        assert_eq!(lbl2, "clear_bg");
        assert!((2.9..=3.01).contains(&dur2));
        assert!(p2.is_file());

        let wav_bytes = load_and_prepare_wav_for_bundle(&p1, BUSY_CLIP_SAMPLES).unwrap();
        assert_eq!(&wav_bytes[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes([wav_bytes[24], wav_bytes[25], wav_bytes[26], wav_bytes[27]]),
            12_000
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scrub_session_event_preserves_ml_acm_fields_and_hashes_peer() {
        let empty = HashSet::new();
        let startup = r#"{"ts_utc":"2026-12-20T21:00:00Z","kind":"startup","version":"0.6.1","acm_mode":"shadow","callsign":"NT7S","grid":"CN85kb"}"#;
        let scrubbed_start = scrub_session_event(startup, "salt-test", &empty).unwrap();
        assert_eq!(scrubbed_start["acm_mode"], "shadow");
        assert!(scrubbed_start.get("callsign").is_none());
        assert_eq!(scrubbed_start["rx_grid4"], "CN85");

        let acm_step = r#"{"ts_utc":"2026-12-20T21:00:05Z","kind":"acm_step","trigger":"rx_ml_shadow","acm_mode":"shadow","ml_model_ver":"gbdt-v1","ml_rec_gear":"G5","ml_p_rv0":0.912,"ml_p_rv01":0.988,"peer_rec_gear":"G4","peer":"W7AW","seq":7,"rx_snr_db":19.4,"rx_evm_db":-18.1,"narrow_only":false,"acked":true,"rv_used":0,"dial_freq_hz":14105000}"#;
        let scrubbed = scrub_session_event(acm_step, "salt-test", &empty).unwrap();
        assert_eq!(scrubbed["trigger"], "rx_ml_shadow");
        assert_eq!(scrubbed["acm_mode"], "shadow");
        assert_eq!(scrubbed["ml_model_ver"], "gbdt-v1");
        assert_eq!(scrubbed["ml_rec_gear"], "G5");
        assert_eq!(scrubbed["ml_p_rv0"], 0.912);
        assert_eq!(scrubbed["ml_p_rv01"], 0.988);
        assert_eq!(scrubbed["peer_rec_gear"], "G4");
        assert_eq!(scrubbed["seq"], 7);
        assert!(scrubbed.get("peer").is_none(), "raw peer callsign must never survive scrubbing");
        let ph = scrubbed["peer_hash"].as_str().unwrap_or("");
        assert!(
            ph.starts_with("anon_") && ph.len() == 17,
            "peer must be hashed into anon_<12-hex> peer_hash, got {ph:?}"
        );
        assert!(!scrubbed.to_string().contains("W7AW"));
    }

    #[test]
    fn scrub_session_event_preserves_ml_busy_fields_and_ml_branch() {
        let empty = HashSet::new();
        let startup = r#"{"ts_utc":"2026-12-20T21:00:00Z","kind":"startup","version":"0.6.1","acm_mode":"classic","busy_ml_mode":"ml","callsign":"NT7S","grid":"CN85kb"}"#;
        let scrubbed_start = scrub_session_event(startup, "salt-test", &empty).unwrap();
        assert_eq!(scrubbed_start["busy_ml_mode"], "ml");
        assert!(scrubbed_start.get("callsign").is_none());

        let busy_ev = r#"{"ts_utc":"2026-12-20T21:00:10Z","kind":"busy_snapshot","busy_ml_mode":"ml","ml_busy_model_ver":"busy-gbdt-v1","ml_busy_prob":0.9123,"ml_busy_pred":true,"branch":"ml","branch_margins_db":{"ml":2.4,"tonal":-1.1,"bogus":9.9},"period":{"hot_share_by_branch":{"ml":0.25,"tonal":0.05,"bogus":0.9}},"secret_note":"NT7S"}"#;
        let scrubbed = scrub_session_event(busy_ev, "salt-test", &empty).unwrap();
        assert_eq!(scrubbed["busy_ml_mode"], "ml");
        assert_eq!(scrubbed["ml_busy_model_ver"], "busy-gbdt-v1");
        assert_eq!(scrubbed["ml_busy_prob"], 0.9123);
        assert_eq!(scrubbed["ml_busy_pred"], true);
        assert_eq!(scrubbed["branch"], "ml");
        assert_eq!(scrubbed["branch_margins_db"]["ml"], 2.4);
        assert!(scrubbed["branch_margins_db"].get("bogus").is_none());
        assert_eq!(scrubbed["period"]["hot_share_by_branch"]["ml"], 0.25);
        assert!(scrubbed["period"]["hot_share_by_branch"].get("bogus").is_none());
        assert!(scrubbed.get("secret_note").is_none());
        assert!(!scrubbed.to_string().contains("NT7S"));
    }
}
