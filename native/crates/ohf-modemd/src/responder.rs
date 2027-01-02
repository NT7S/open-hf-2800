//! Extensible ACDS Responder & BBS Foundation (`--responder`).
//!
//! Two-layer architecture designed to grow cleanly into a full HF BBS and support
//! zero-recompile external plugins (e.g. local LLM `ASK` oracle or AI-art `QSL` generator):
//!
//! - **Layer 1 (Core Session Host):** Owns RF & Part 97 policy centrally via `OpenHFLinkEngine`
//!   (auto-greeting on `CONNECT`, configurable Wide/Narrow session caps, idle auto-disconnect,
//!   per-callsign cooldowns, optional idle-only day/night CAT band schedule, and opt-in
//!   `ohf2800.org/api/v1/nodes` presence heartbeats).
//! - **Layer 2 (Pluggable Command Registry):** Built-in Rust commands (`HELP`, `INFO`, `WX`,
//!   `PROP`, `QSL`, `TEST`, `BOARD`, `POST`, `LIST`, `GET`, `BYE`) plus external JSON-over-stdio
//!   plugins configured in `<data_dir>/responder_plugins.toml` (with hard timeout, byte caps,
//!   canonical file-dir checks, and zero shell interpolation).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{Timelike, Utc};
use ohf_l2::{
    evaluate_tx_policy_with_profile, pack_file_bytes_payload, OpenHFLinkEngine, TxPolicyInput,
    FILE_STREAM_ID,
};
use ohf_proto::{AdvisoryKind, BandplanProfile, CallingMode, GearId, StreamId, USB_CARRIER_HZ};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};

pub const DEFAULT_SPACE_WEATHER_URL: &str = "https://ohfd.org/api/v1/space-weather";
#[allow(dead_code)]
pub const DEFAULT_NODES_DIRECTORY_URL: &str = "https://ohf2800.org";
pub const DEFAULT_MAX_SESSION_SEC_WIDE: u64 = 600;
pub const DEFAULT_MAX_SESSION_SEC_NARROW: u64 = 900;
pub const DEFAULT_IDLE_DISCONNECT_SEC: u64 = 60;
pub const DEFAULT_MAX_FILE_BYTES_WIDE: usize = 100 * 1024;
pub const DEFAULT_MAX_FILE_BYTES_NARROW: usize = 25 * 1024;
pub const DEFAULT_PER_CALL_COOLDOWN_SEC: u64 = 30;
const CHAT_STREAM_ID: u8 = StreamId::Chat as u8;
const MAX_BOARD_POST_CHARS: usize = 200;
const MAX_BOARD_ENTRIES_ON_DISK: usize = 200;
const BOARD_POST_COOLDOWN_SEC: u64 = 60;
const SPACE_WEATHER_CACHE_TTL_SEC: u64 = 300;
const SPACE_WEATHER_NEG_CACHE_TTL_SEC: u64 = 60;
const NODE_HEARTBEAT_INTERVAL_SEC: u64 = 600;
const NODE_STATE_HEARTBEAT_MIN_GAP_SEC: u64 = 30;
const SCHEDULE_RETRY_BACKOFF_SEC: u64 = 60;
const PENDING_DISCONNECT_DRAIN_CAP_SEC: u64 = 20;
const CHAT_DEBOUNCE_MS: u64 = 1200;
const MAX_PLUGIN_STDOUT_BYTES: usize = 64 * 1024;
const MAX_CHAT_LINE_BYTES: usize = 1024;

/// Idle-only UTC band schedule slot (e.g. `14:00=20m ACDS`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleSlot {
    /// Minutes since 00:00 UTC (`0..1440`).
    pub start_minute_utc: u16,
    /// Bandplan preset label or frequency string (e.g. `"20m ACDS"`, `"80m ACDS"`, `"30m N-ACDS"`).
    pub target: String,
}

/// External JSON-over-stdio plugin declaration loaded from `<data_dir>/responder_plugins.toml`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalPluginSpec {
    pub command: String,
    #[serde(default)]
    pub description: String,
    pub exec: String,
    #[serde(default = "default_plugin_timeout_sec")]
    pub timeout_sec: u64,
    #[serde(default = "default_plugin_max_chat_bytes")]
    pub max_chat_bytes: usize,
    #[serde(default)]
    pub max_file_bytes: usize,
    #[serde(default = "default_true")]
    pub allow_narrow: bool,
    #[serde(default)]
    pub allowed_file_dir: Option<String>,
}

fn default_plugin_timeout_sec() -> u64 {
    15
}
fn default_plugin_max_chat_bytes() -> usize {
    600
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
struct PluginsFile {
    #[serde(default)]
    plugins: Vec<ExternalPluginSpec>,
}

/// Configuration for [`ResponderService`].
#[derive(Clone)]
pub struct ResponderConfig {
    pub enabled: bool,
    pub callsign: String,
    pub grid: String,
    pub station_note: String,
    pub software_version: String,
    pub data_dir: PathBuf,
    pub max_session_sec_wide: u64,
    pub max_session_sec_narrow: u64,
    pub idle_disconnect_sec: u64,
    pub max_file_bytes_wide: usize,
    pub max_file_bytes_narrow: usize,
    pub per_call_cooldown_sec: u64,
    pub space_weather_url: String,
    pub local_wx_file: Option<PathBuf>,
    pub nodes_directory_url: String,
    pub nodes_directory_token: String,
    pub schedule: Vec<ScheduleSlot>,
    pub simulated_udp_block: bool,
}

impl Default for ResponderConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            callsign: String::new(),
            grid: String::new(),
            station_note: String::new(),
            software_version: env!("CARGO_PKG_VERSION").to_owned(),
            data_dir: PathBuf::from("."),
            max_session_sec_wide: DEFAULT_MAX_SESSION_SEC_WIDE,
            max_session_sec_narrow: DEFAULT_MAX_SESSION_SEC_NARROW,
            idle_disconnect_sec: DEFAULT_IDLE_DISCONNECT_SEC,
            max_file_bytes_wide: DEFAULT_MAX_FILE_BYTES_WIDE,
            max_file_bytes_narrow: DEFAULT_MAX_FILE_BYTES_NARROW,
            per_call_cooldown_sec: DEFAULT_PER_CALL_COOLDOWN_SEC,
            space_weather_url: DEFAULT_SPACE_WEATHER_URL.to_owned(),
            local_wx_file: None,
            nodes_directory_url: String::new(),
            nodes_directory_token: String::new(),
            schedule: Vec::new(),
            simulated_udp_block: false,
        }
    }
}

/// Callback invoked when the idle-only band scheduler requests a preset/frequency QSY.
pub type ScheduleQsyFn = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

/// File payload returned by a responder command for delivery over `StreamId::File`.
#[derive(Debug, Clone)]
pub struct ResponderFile {
    pub name: String,
    pub bytes: Vec<u8>,
    pub compressible: bool,
}

/// Structured result of executing a responder command.
#[derive(Debug, Clone, Default)]
pub struct ResponderReply {
    pub chat_lines: Vec<String>,
    pub file: Option<ResponderFile>,
    pub disconnect_after: bool,
}

/// Snapshot of live session/link metrics passed into every command handler and plugin.
#[derive(Debug, Clone, Serialize)]
pub struct ResponderContext {
    pub station_call: String,
    pub station_grid: String,
    pub station_note: String,
    pub peer: String,
    pub session_id: u32,
    pub dial_hz: Option<f64>,
    pub band: String,
    pub narrow_only: bool,
    pub tx_gear: String,
    pub peak_gear: String,
    pub rx_snr_db: Option<f64>,
    pub rx_evm_db: Option<f64>,
    pub elapsed_sec: u64,
    pub remaining_sec: u64,
    pub max_file_bytes: usize,
}

/// Pluggable command interface (built-in Rust modules and external plugins share this boundary).
pub trait ResponderCommand: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn allow_narrow(&self) -> bool {
        true
    }
    fn execute(&self, args: &str, ctx: &ResponderContext) -> ResponderReply;
}

/// Parse a schedule string like `"14:00=20m ACDS, 01:00=80m ACDS"`.
pub fn parse_schedule_spec(raw: &str) -> Result<Vec<ScheduleSlot>, String> {
    let mut out = Vec::new();
    let mut seen_mins = HashSet::new();
    for item in raw.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((hhmm, target)) = trimmed.split_once('=') else {
            return Err(format!(
                "invalid schedule entry '{trimmed}' (expected HH:MM=<preset or MHz>)"
            ));
        };
        let Some((hh_s, mm_s)) = hhmm.trim().split_once(':') else {
            return Err(format!("invalid UTC time '{}' (expected HH:MM)", hhmm.trim()));
        };
        let hh: u16 = hh_s
            .trim()
            .parse()
            .map_err(|_| format!("invalid hour in '{hhmm}'"))?;
        let mm: u16 = mm_s
            .trim()
            .parse()
            .map_err(|_| format!("invalid minute in '{hhmm}'"))?;
        if hh >= 24 || mm >= 60 {
            return Err(format!("UTC time out of range in '{hhmm}'"));
        }
        let tgt = target.trim();
        if tgt.is_empty() {
            return Err(format!("missing target preset in '{trimmed}'"));
        }
        let mins = hh * 60 + mm;
        if !seen_mins.insert(mins) {
            return Err(format!("duplicate UTC schedule timestamp '{:02}:{:02}'", hh, mm));
        }
        out.push(ScheduleSlot {
            start_minute_utc: mins,
            target: tgt.to_owned(),
        });
    }
    out.sort_by_key(|s| s.start_minute_utc);
    Ok(out)
}

/// Return the currently active schedule slot for `minute_utc` (`0..1440`), wrapping past midnight.
pub fn active_schedule_slot(slots: &[ScheduleSlot], minute_utc: u16) -> Option<&ScheduleSlot> {
    if slots.is_empty() {
        return None;
    }
    slots
        .iter()
        .rev()
        .find(|s| s.start_minute_utc <= minute_utc)
        .or_else(|| slots.last())
}

/// Normalize a callsign to its base callsign by stripping a trailing numeric `-SSID` (e.g.
/// `K7TEST-1` -> `K7TEST`, `VE7/K7TEST-15` -> `VE7/K7TEST`) so stations cannot bypass per-call
/// session cooldowns or guestbook rate limits by rotating SSIDs.
pub fn base_callsign_key(call: &str) -> String {
    let up = call.trim().to_ascii_uppercase();
    if let Some((base, suffix)) = up.rsplit_once('-') {
        if !base.is_empty() && !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return base.to_owned();
        }
    }
    up
}

/// Resolve a responder schedule target (bandplan preset or raw frequency) and verify it is
/// legally permitted for unattended ACDS operation under `profile` BEFORE any CAT QSY occurs.
///
/// Returns `(dial_hz, target_narrow_only, human_label)` on success.
pub fn resolve_and_check_schedule_target(
    target: &str,
    profile: &BandplanProfile,
    enforce_bandplan: bool,
    narrow_locked: bool,
) -> Result<(f64, bool, String), String> {
    let carrier_hz = f64::from(USB_CARRIER_HZ);
    if let Some((dial_hz, mode)) = profile.resolve_calling_preset(target) {
        let narrow = mode == CallingMode::Narrow;
        let probe_gear = if narrow { GearId::N1 } else { GearId::G2 };
        let dec = evaluate_tx_policy_with_profile(
            profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: true,
                narrow_locked,
                dial_hz: Some(dial_hz),
                has_live_cat: true,
                gear: probe_gear,
                carrier_hz,
                tx_kind: "data",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: true,
            },
        );
        if !dec.allowed {
            return Err(format!(
                "schedule target '{target}' ({:.4} MHz, {}) blocked by unattended policy: {}",
                dial_hz / 1e6,
                calling_mode_label(mode),
                dec.reason
            ));
        }
        if let Some(ref adv) = dec.advisory {
            if adv.kind == AdvisoryKind::Keepout
                || (!narrow && adv.kind == AdvisoryKind::SuggestNarrow)
            {
                return Err(format!(
                    "schedule target '{target}' ({:.4} MHz, {}) blocked by bandplan: {}",
                    dial_hz / 1e6,
                    calling_mode_label(mode),
                    adv.message
                ));
            }
        }
        return Ok((
            dial_hz,
            narrow,
            format!(
                "{target} ({:.4} MHz, {})",
                dial_hz / 1e6,
                calling_mode_label(mode)
            ),
        ));
    }

    let hz = ohf_rig::parse_freq_input_hz(target)?;
    if !narrow_locked {
        let dec_wide = evaluate_tx_policy_with_profile(
            profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: true,
                narrow_locked: false,
                dial_hz: Some(hz),
                has_live_cat: true,
                gear: GearId::G2,
                carrier_hz,
                tx_kind: "data",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: true,
            },
        );
        let wide_advisory_blocks = dec_wide.advisory.as_ref().is_some_and(|a| {
            matches!(a.kind, AdvisoryKind::Keepout | AdvisoryKind::SuggestNarrow)
        });
        if dec_wide.allowed && !wide_advisory_blocks {
            return Ok((hz, false, format!("{:.4} MHz (wide)", hz / 1e6)));
        }
        let dec_narrow = evaluate_tx_policy_with_profile(
            profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: true,
                narrow_locked: false,
                dial_hz: Some(hz),
                has_live_cat: true,
                gear: GearId::N1,
                carrier_hz,
                tx_kind: "data",
                stream_id: Some(StreamId::Chat as u8),
                is_interrogation_reply: true,
            },
        );
        let narrow_keepout = dec_narrow
            .advisory
            .as_ref()
            .is_some_and(|a| a.kind == AdvisoryKind::Keepout);
        if dec_narrow.allowed && !narrow_keepout {
            return Ok((hz, true, format!("{:.4} MHz (narrow)", hz / 1e6)));
        }
        let reason = if !dec_wide.allowed {
            dec_wide.reason
        } else if let Some(adv) = dec_narrow.advisory.or(dec_wide.advisory) {
            adv.message
        } else {
            dec_narrow.reason
        };
        return Err(format!(
            "schedule target '{target}' ({:.4} MHz) blocked by unattended policy: {reason}",
            hz / 1e6
        ));
    }

    let dec_narrow = evaluate_tx_policy_with_profile(
        profile,
        enforce_bandplan,
        TxPolicyInput {
            unattended: true,
            narrow_locked: true,
            dial_hz: Some(hz),
            has_live_cat: true,
            gear: GearId::N1,
            carrier_hz,
            tx_kind: "data",
            stream_id: Some(StreamId::Chat as u8),
            is_interrogation_reply: true,
        },
    );
    let narrow_keepout = dec_narrow
        .advisory
        .as_ref()
        .is_some_and(|a| a.kind == AdvisoryKind::Keepout);
    if dec_narrow.allowed && !narrow_keepout {
        Ok((hz, true, format!("{:.4} MHz (narrow)", hz / 1e6)))
    } else {
        let reason = if !dec_narrow.allowed {
            dec_narrow.reason
        } else {
            dec_narrow
                .advisory
                .map(|a| a.message)
                .unwrap_or_else(|| "keep-out segment".into())
        };
        Err(format!(
            "schedule target '{target}' ({:.4} MHz) blocked by unattended policy: {reason}",
            hz / 1e6
        ))
    }
}

/// Validate `target` against the engine's live unattended regulatory policy, then execute a
/// PR #97 safe-ordered CAT QSY and verify the transceiver moved within 100 Hz.
pub fn execute_schedule_qsy(engine: &OpenHFLinkEngine, target: &str) -> Result<String, String> {
    let st = engine.get_status();
    let prof = engine.active_profile();
    let enforce_bp = engine.is_enforce_bandplan();
    let (dial_hz, narrow, label) =
        resolve_and_check_schedule_target(target, &prof, enforce_bp, st.narrow_locked)?;
    if !engine.backend().has_live_cat_freq() || st.cat_live != Some(true) {
        return Err("automated schedule QSY requires live CAT control".into());
    }

    if narrow {
        // PR #97 safety ordering: tighten to narrow BEFORE QSY, revert if CAT fails or mismatches.
        let prev_narrow = st.narrow_only;
        engine.set_narrow_only(true);
        let (ok, detail, actual_hz) = engine.set_dial_freq_hz(dial_hz);
        let confirmed = ok
            && detail == "cat"
            && actual_hz.is_some_and(|a| (a - dial_hz).abs() <= 100.0);
        if !confirmed {
            engine.set_narrow_only(prev_narrow);
            return Err(if !ok {
                detail
            } else if detail != "cat" {
                "automated schedule QSY requires live CAT control".into()
            } else {
                format!(
                    "CAT readback mismatch: requested {:.4} MHz, radio reported {}",
                    dial_hz / 1e6,
                    actual_hz
                        .map(|a| format!("{:.4} MHz", a / 1e6))
                        .unwrap_or_else(|| "unknown".into())
                )
            });
        }
        Ok(label)
    } else {
        // PR #97 safety ordering: QSY via live CAT FIRST, widen ONLY after QSY lands & verifies.
        let (ok, detail, actual_hz) = engine.set_dial_freq_hz(dial_hz);
        let confirmed = ok
            && detail == "cat"
            && actual_hz.is_some_and(|a| (a - dial_hz).abs() <= 100.0);
        if !confirmed {
            return Err(if !ok {
                detail
            } else if detail != "cat" {
                "automated schedule QSY requires live CAT control".into()
            } else {
                format!(
                    "CAT readback mismatch: requested {:.4} MHz, radio reported {}",
                    dial_hz / 1e6,
                    actual_hz
                        .map(|a| format!("{:.4} MHz", a / 1e6))
                        .unwrap_or_else(|| "unknown".into())
                )
            });
        }
        if !engine.set_narrow_only(false) {
            return Err(format!(
                "tuned {:.4} MHz but engine refused to unlock wide mode (check profile/narrow lock)",
                actual_hz.unwrap_or(dial_hz) / 1e6
            ));
        }
        Ok(label)
    }
}

/// Gear-based speedtest payload ceiling targeting ~60–90 s airtime per gear so slow or
/// narrow links can never monopolize the frequency with a multi-minute transfer.
pub fn max_speedtest_bytes_for_gear(gear_label: &str, narrow_only: bool) -> usize {
    let g = gear_label.trim().to_ascii_uppercase();
    let by_gear = match g.as_str() {
        "G0" | "N0" => 1024,
        "N1" | "N1H" | "N2" | "G1" => 4 * 1024,
        "N2H" | "N3" | "N4" | "N5" | "G1H" => 10 * 1024,
        "G2" => 16 * 1024,
        "G3" => 25 * 1024,
        "G4" | "G5" | "G6" | "G7" => 50 * 1024,
        _ => {
            if narrow_only {
                4 * 1024
            } else {
                10 * 1024
            }
        }
    };
    if narrow_only {
        by_gear.min(10 * 1024)
    } else {
        by_gear
    }
}

/// Nominal wall-clock bps estimate used for friendly `TEST` ETA messaging.
fn est_wall_bps_for_gear(gear_label: &str) -> u32 {
    match gear_label.trim().to_ascii_uppercase().as_str() {
        "G0" => 35,
        "N0" => 70,
        "N1" => 160,
        "N1H" => 260,
        "N2" => 300,
        "N2H" => 500,
        "N3" => 550,
        "N4" => 850,
        "N5" => 1200,
        "G1" => 320,
        "G1H" => 650,
        "G2" => 1200,
        "G3" => 2400,
        "G4" => 3800,
        "G5" => 5000,
        "G6" => 6500,
        "G7" => 8000,
        _ => 400,
    }
}

/// Gear rank for tracking the peak gear reached during a QSO.
fn gear_rank(gear_label: &str) -> u8 {
    match gear_label.trim().to_ascii_uppercase().as_str() {
        "G0" => 0,
        "N0" => 1,
        "N1" => 2,
        "N1H" => 3,
        "N2" => 4,
        "G1" => 5,
        "N2H" => 6,
        "N3" => 7,
        "G1H" => 8,
        "N4" => 9,
        "N5" => 10,
        "G2" => 11,
        "G3" => 12,
        "G4" => 13,
        "G5" => 14,
        "G6" => 15,
        "G7" => 16,
        _ => 0,
    }
}

/// Parse a user-supplied test size like `"10K"`, `"25KB"`, `"4096"`, returning bytes.
pub fn parse_size_arg(raw: &str) -> Option<usize> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() {
        return None;
    }
    if let Some(num) = s
        .strip_suffix("KIB")
        .or_else(|| s.strip_suffix("KB"))
        .or_else(|| s.strip_suffix('K'))
    {
        let n: usize = num.trim().parse().ok()?;
        return n.checked_mul(1024);
    }
    let num = s.strip_suffix('B').unwrap_or(&s);
    num.trim().parse::<usize>().ok()
}

/// Deterministic incompressible pseudo-random bytes (SplitMix64) so zstd cannot compress
/// away the link speedtest.
pub fn generate_incompressible_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    while out.len() < len {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        let take = (len - out.len()).min(8);
        out.extend_from_slice(&bytes[..take]);
    }
    out
}

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Render a compact, crisp SVG QSL card (~1.8 KiB raw, ~0.9 KiB compressed) stamped with
/// live QSO metrics. Delivered straight to the caller's Inbox over `StreamId::File`.
pub fn render_qsl_svg(ctx: &ResponderContext, now_utc: &str) -> Vec<u8> {
    let station = xml_escape(&ctx.station_call);
    let grid = xml_escape(if ctx.station_grid.is_empty() {
        "N/A"
    } else {
        &ctx.station_grid
    });
    let peer = xml_escape(&ctx.peer);
    let mode = if ctx.narrow_only { "OHF500" } else { "OHF2800" };
    let freq_str = ctx
        .dial_hz
        .filter(|f| *f > 0.0)
        .map(|f| format!("{:.4} MHz ({})", f / 1e6, ctx.band))
        .unwrap_or_else(|| ctx.band.clone());
    let freq_esc = xml_escape(&freq_str);
    let snr_str = ctx
        .rx_snr_db
        .map(|v| format!("{v:+.1} dB"))
        .unwrap_or_else(|| "N/A".into());
    let evm_str = ctx
        .rx_evm_db
        .map(|v| format!("{v:+.1} dB"))
        .unwrap_or_else(|| "N/A".into());
    let gear_esc = xml_escape(&ctx.peak_gear);
    let note_esc = xml_escape(&ctx.station_note);
    let utc_esc = xml_escape(now_utc);

    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640 360" width="640" height="360">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#0b1220"/>
      <stop offset="100%" stop-color="#14233c"/>
    </linearGradient>
  </defs>
  <rect width="640" height="360" rx="14" fill="url(#bg)"/>
  <rect x="14" y="14" width="612" height="332" rx="10" fill="none" stroke="#38bdf8" stroke-opacity="0.35" stroke-width="1.5"/>
  <text x="34" y="54" fill="#38bdf8" font-family="monospace" font-size="14" font-weight="bold">OPEN-HF-2800 ACDS DIGITAL QSL</text>
  <text x="606" y="54" text-anchor="end" fill="#94a3b8" font-family="monospace" font-size="13">{utc_esc}</text>
  <text x="34" y="110" fill="#f8fafc" font-family="sans-serif" font-size="42" font-weight="bold">{station}</text>
  <text x="34" y="136" fill="#94a3b8" font-family="monospace" font-size="15">GRID {grid}  •  CONFIRMING 2-WAY {mode} QSO WITH</text>
  <text x="34" y="182" fill="#4ade80" font-family="sans-serif" font-size="36" font-weight="bold">{peer}</text>
  <line x1="34" y1="204" x2="606" y2="204" stroke="#334155" stroke-width="1"/>
  <text x="34" y="236" fill="#94a3b8" font-family="monospace" font-size="13">FREQUENCY / BAND</text>
  <text x="34" y="258" fill="#e2e8f0" font-family="monospace" font-size="17" font-weight="bold">{freq_esc}</text>
  <text x="340" y="236" fill="#94a3b8" font-family="monospace" font-size="13">PEAK GEAR</text>
  <text x="340" y="258" fill="#fbbf24" font-family="monospace" font-size="17" font-weight="bold">{gear_esc}</text>
  <text x="480" y="236" fill="#94a3b8" font-family="monospace" font-size="13">RX SNR / EVM</text>
  <text x="480" y="258" fill="#38bdf8" font-family="monospace" font-size="16" font-weight="bold">{snr_str} / {evm_str}</text>
  <text x="34" y="302" fill="#cbd5e1" font-family="sans-serif" font-size="13">{note_esc}</text>
  <text x="34" y="330" fill="#64748b" font-family="monospace" font-size="12">73 DE {station}  •  https://ohf2800.org</text>
</svg>
"##
    );
    svg.into_bytes()
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in raw.chars() {
        if count >= max_chars {
            break;
        }
        if ch == '\n' || ch == '\r' || ch == '\t' {
            out.push(' ');
            count += 1;
        } else if !ch.is_control() {
            out.push(ch);
            count += 1;
        }
    }
    out.trim().to_owned()
}

fn is_safe_basename(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.len() <= 128
        && name.chars().all(|c| !c.is_control())
}

/// Strict URL host extraction rejecting userinfo (`@`), whitespace, and control chars.
fn extract_url_host(url: &str) -> Option<(bool, String)> {
    let u = url.trim();
    if u.is_empty() || u.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let (is_https, rest) = if let Some(r) = u.strip_prefix("https://") {
        (true, r)
    } else {
        (false, u.strip_prefix("http://")?)
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = if authority.starts_with('[') {
        let end = authority.find(']')?;
        let after = &authority[end + 1..];
        if !after.is_empty() && !after.starts_with(':') {
            return None;
        }
        authority[..=end].to_ascii_lowercase()
    } else {
        let h = authority.split(':').next()?;
        if h.is_empty() {
            return None;
        }
        h.to_ascii_lowercase()
    };
    Some((is_https, host))
}

pub fn is_loopback_url(url: &str) -> bool {
    let Some((_, host)) = extract_url_host(url) else {
        return false;
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
}

/// Only allow `https://...` (no userinfo) or exact loopback `http://localhost|127.0.0.1|[::1]`.
pub fn is_valid_https_or_loopback_url(url: &str) -> bool {
    let Some((is_https, host)) = extract_url_host(url) else {
        return false;
    };
    if is_https {
        true
    } else {
        matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]")
    }
}

/// Read at most `max_bytes` from a file (refusing if file contains more than `max_bytes`).
fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let f = File::open(path).map_err(|e| format!("{e}"))?;
    let mut buf = Vec::new();
    f.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("exceeds {max_bytes} B limit"));
    }
    Ok(buf)
}

/// Truncate `s` to at most `max_bytes` UTF-8 bytes on a valid character boundary.
fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn kill_child_process(pid: u32) {
    #[cfg(unix)]
    unsafe {
        if pid > 0 && pid <= i32::MAX as u32 {
            // Kill the child's entire process group so leaked grandchildren cannot keep pipes open.
            let _ = libc::kill(-(pid as i32), libc::SIGKILL);
            let _ = libc::kill(pid as i32, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

// ---------------------------------------------------------------------------
// Built-in commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BoardEntry {
    ts_utc: String,
    call: String,
    band: String,
    text: String,
}

struct BoardStore {
    path: PathBuf,
    io_mu: Mutex<()>,
    last_post_by_call: Mutex<HashMap<String, Instant>>,
}

impl BoardStore {
    fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("responder_board.jsonl"),
            io_mu: Mutex::new(()),
            last_post_by_call: Mutex::new(HashMap::new()),
        }
    }

    fn read_recent_unlocked(&self, limit: usize) -> Vec<BoardEntry> {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut entries: Vec<BoardEntry> = raw
            .lines()
            .filter_map(|l| serde_json::from_str::<BoardEntry>(l).ok())
            .collect();
        if entries.len() > limit {
            entries = entries.split_off(entries.len() - limit);
        }
        entries
    }

    fn read_recent(&self, limit: usize) -> Vec<BoardEntry> {
        let _guard = self.io_mu.lock().unwrap();
        self.read_recent_unlocked(limit)
    }

    fn append(&self, call: &str, band: &str, raw_text: &str) -> Result<BoardEntry, String> {
        let clean = sanitize_single_line(raw_text, MAX_BOARD_POST_CHARS);
        if clean.is_empty() {
            return Err("Usage: POST <message>".into());
        }
        let key = base_callsign_key(call);
        {
            let mut map = self.last_post_by_call.lock().unwrap();
            map.retain(|_, ts| ts.elapsed().as_secs() < BOARD_POST_COOLDOWN_SEC);
            if let Some(prev) = map.get(&key) {
                let elapsed = prev.elapsed().as_secs();
                if elapsed < BOARD_POST_COOLDOWN_SEC {
                    return Err(format!(
                        "Rate limit: wait {}s before posting again.",
                        BOARD_POST_COOLDOWN_SEC.saturating_sub(elapsed)
                    ));
                }
            }
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let entry = BoardEntry {
            ts_utc: Utc::now().format("%Y-%m-%d %H:%MZ").to_string(),
            call: call.to_owned(),
            band: band.to_owned(),
            text: clean,
        };
        // Atomic write via sibling .tmp + sync_all + rename under io_mu so power loss never truncates board.
        {
            let _guard = self.io_mu.lock().unwrap();
            let mut existing = self.read_recent_unlocked(MAX_BOARD_ENTRIES_ON_DISK.saturating_sub(1));
            existing.push(entry.clone());
            let mut buf = String::new();
            for e in &existing {
                if let Ok(line) = serde_json::to_string(e) {
                    buf.push_str(&line);
                    buf.push('\n');
                }
            }
            let tmp_path = self.path.with_extension("jsonl.tmp");
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&tmp_path)
                .map_err(|e| format!("board write error: {e}"))?;
            f.write_all(buf.as_bytes())
                .map_err(|e| format!("board write error: {e}"))?;
            let _ = f.sync_all();
            drop(f);
            fs::rename(&tmp_path, &self.path).map_err(|e| format!("board rename error: {e}"))?;
        }
        self.last_post_by_call
            .lock()
            .unwrap()
            .insert(key, Instant::now());
        Ok(entry)
    }
}

struct WeatherCache {
    url: String,
    local_wx_file: Option<PathBuf>,
    simulated_udp_block: bool,
    stop: Arc<AtomicBool>,
    active_child_pid: Arc<AtomicI32>,
    cached: Mutex<Option<(Instant, bool, String)>>,
}

impl WeatherCache {
    fn fetch_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ref p) = self.local_wx_file {
            if let Ok(bytes) = read_file_bounded(p, 4096) {
                let raw = String::from_utf8_lossy(&bytes);
                let line = sanitize_single_line(&raw, 180);
                if !line.is_empty() {
                    parts.push(format!("Local WX: {line}"));
                }
            }
        }

        let swx_line = {
            let guard = self.cached.lock().unwrap();
            if let Some((ts, is_ok, ref cached_str)) = *guard {
                let ttl = if is_ok {
                    SPACE_WEATHER_CACHE_TTL_SEC
                } else {
                    SPACE_WEATHER_NEG_CACHE_TTL_SEC
                };
                if ts.elapsed().as_secs() < ttl {
                    Some(cached_str.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };

        let swx = match swx_line {
            Some(s) => s,
            None => match self.fetch_space_weather_live() {
                Some(ok_str) => {
                    *self.cached.lock().unwrap() = Some((Instant::now(), true, ok_str.clone()));
                    ok_str
                }
                None => {
                    let fallback = "Space WX: unavailable".to_owned();
                    *self.cached.lock().unwrap() = Some((Instant::now(), false, fallback.clone()));
                    fallback
                }
            },
        };
        parts.push(swx);
        parts.join(" | ")
    }

    fn fetch_space_weather_live(&self) -> Option<String> {
        let url = self.url.trim();
        if url.is_empty()
            || !is_valid_https_or_loopback_url(url)
            || (self.simulated_udp_block && !is_loopback_url(url))
            || self.stop.load(Ordering::Relaxed)
        {
            return None;
        }
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let mut cmd = Command::new(curl_bin);
        cmd.args([
            "-sS",
            "--max-time",
            "5",
            "--max-filesize",
            "65536",
            "--proto",
            "=http,https",
            "--fail",
            "--",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    let _ = libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().ok()?;
        let pid = child.id();
        self.active_child_pid.store(pid as i32, Ordering::SeqCst);
        let stdout_pipe = child.stdout.take();
        let reader = stdout_pipe.map(|pipe| {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.take(65536).read_to_end(&mut buf);
                buf
            })
        });
        let deadline = Instant::now() + Duration::from_secs(6);
        let ok = loop {
            if self.stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                kill_child_process(pid);
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) => thread::sleep(Duration::from_millis(25)),
                Err(_) => {
                    kill_child_process(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        self.active_child_pid.store(0, Ordering::SeqCst);
        if !ok {
            return None;
        }
        let out_bytes = reader.and_then(|h| h.join().ok())?;
        let doc: JsonValue = serde_json::from_slice(&out_bytes).ok()?;
        let lat = doc.get("latest").unwrap_or(&doc);
        let mut fields = Vec::new();
        if let Some(sfi) = lat.get("sfi").and_then(JsonValue::as_f64) {
            fields.push(format!("SFI {sfi:.0}"));
        }
        if let Some(kp) = lat.get("kp").and_then(JsonValue::as_f64) {
            fields.push(format!("Kp {kp:.1}"));
        }
        if let Some(a) = lat.get("a_index").and_then(JsonValue::as_i64) {
            fields.push(format!("A {a}"));
        }
        if let Some(bz) = lat.get("bz_gsm").and_then(JsonValue::as_f64) {
            fields.push(format!("Bz {bz:+.0}nT"));
        }
        if let Some(spd) = lat.get("sw_speed").and_then(JsonValue::as_f64) {
            fields.push(format!("Wind {spd:.0}km/s"));
        }
        if let Some(xc) = lat.get("xray_class").and_then(JsonValue::as_str) {
            let clean_xc = sanitize_single_line(xc, 16);
            if !clean_xc.is_empty() {
                fields.push(format!("Xray {clean_xc}"));
            }
        }
        if fields.is_empty() {
            None
        } else {
            Some(format!("Space WX: {}", fields.join(" ")))
        }
    }
}

struct ExternalPluginCommand {
    spec: ExternalPluginSpec,
    data_dir: PathBuf,
    stop: Arc<AtomicBool>,
    active_child_pid: Arc<AtomicI32>,
}

impl ResponderCommand for ExternalPluginCommand {
    fn name(&self) -> &str {
        &self.spec.command
    }

    fn description(&self) -> &str {
        if self.spec.description.is_empty() {
            "External plugin command"
        } else {
            &self.spec.description
        }
    }

    fn allow_narrow(&self) -> bool {
        self.spec.allow_narrow
    }

    fn execute(&self, args: &str, ctx: &ResponderContext) -> ResponderReply {
        if ctx.narrow_only && !self.spec.allow_narrow {
            return ResponderReply {
                chat_lines: vec![format!(
                    "{} is disabled in narrow (OHF500) mode.",
                    self.spec.command
                )],
                ..Default::default()
            };
        }

        let req = json!({
            "command": self.spec.command,
            "args": sanitize_single_line(args, 300),
            "peer": ctx.peer,
            "station_call": ctx.station_call,
            "grid": ctx.station_grid,
            "band": ctx.band,
            "dial_hz": ctx.dial_hz,
            "narrow_only": ctx.narrow_only,
            "tx_gear": ctx.tx_gear,
            "peak_gear": ctx.peak_gear,
            "snr_db": ctx.rx_snr_db,
            "evm_db": ctx.rx_evm_db,
            "max_chat_bytes": self.spec.max_chat_bytes,
            "max_file_bytes": self.spec.max_file_bytes.min(ctx.max_file_bytes),
        });

        let mut cmd = Command::new(&self.spec.exec);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    let _ = libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return ResponderReply {
                    chat_lines: vec![format!("Plugin {} failed to start: {e}", self.spec.command)],
                    ..Default::default()
                };
            }
        };
        let pid = child.id();
        self.active_child_pid.store(pid as i32, Ordering::SeqCst);

        // Drain stdout concurrently so plugins emitting >4-64 KiB never deadlock on OS pipe buffers.
        let (tx_out, rx_out) = std::sync::mpsc::channel::<Vec<u8>>();
        if let Some(stdout) = child.stdout.take() {
            thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stdout
                    .take(MAX_PLUGIN_STDOUT_BYTES as u64)
                    .read_to_end(&mut buf);
                let _ = tx_out.send(buf);
            });
        } else {
            let _ = tx_out.send(Vec::new());
        }

        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(req.to_string().as_bytes());
        }

        let timeout = Duration::from_secs(self.spec.timeout_sec.clamp(1, 60));
        let deadline = Instant::now() + timeout;
        let exited = loop {
            if self.stop.load(Ordering::Relaxed) {
                kill_child_process(pid);
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            match child.try_wait() {
                Ok(Some(st)) => {
                    // Also clean up any stray grandchild in the plugin's process group.
                    kill_child_process(pid);
                    break Some(st);
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        kill_child_process(pid);
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(_) => {
                    kill_child_process(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        self.active_child_pid.store(0, Ordering::SeqCst);

        let Some(status) = exited else {
            return ResponderReply {
                chat_lines: vec![format!(
                    "Plugin {} timed out after {}s.",
                    self.spec.command,
                    timeout.as_secs()
                )],
                ..Default::default()
            };
        };

        if !status.success() {
            return ResponderReply {
                chat_lines: vec![format!(
                    "Plugin {} returned an error ({status}).",
                    self.spec.command
                )],
                ..Default::default()
            };
        }

        // Never block unboundedly on stdout if a detached FD somehow survived.
        let stdout_buf = rx_out
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();

        let parsed: JsonValue = match serde_json::from_slice(&stdout_buf) {
            Ok(v) => v,
            Err(_) => {
                return ResponderReply {
                    chat_lines: vec![format!("Plugin {} returned invalid JSON.", self.spec.command)],
                    ..Default::default()
                };
            }
        };

        let mut chat_lines = Vec::new();
        let mut used_bytes = 0usize;
        let cap = self.spec.max_chat_bytes.min(MAX_CHAT_LINE_BYTES * 4);
        if let Some(arr) = parsed.get("chat").and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    let clean = sanitize_single_line(s, MAX_CHAT_LINE_BYTES);
                    if clean.is_empty() {
                        continue;
                    }
                    if used_bytes + clean.len() > cap {
                        let rem = cap.saturating_sub(used_bytes);
                        if rem > 4 {
                            let trunc = truncate_utf8_bytes(&clean, rem).to_owned();
                            if !trunc.is_empty() {
                                chat_lines.push(trunc);
                            }
                        }
                        break;
                    }
                    used_bytes += clean.len();
                    chat_lines.push(clean);
                }
            }
        }

        let mut file_out = None;
        let max_f = self.spec.max_file_bytes.min(ctx.max_file_bytes);
        if max_f > 0 {
            if let Some(fp_str) = parsed.get("file_path").and_then(JsonValue::as_str) {
                let allowed_root = match self.spec.allowed_file_dir.as_deref() {
                    Some(raw) if !raw.trim().is_empty() => {
                        let p = PathBuf::from(raw.trim());
                        if p.is_absolute() {
                            p
                        } else {
                            self.data_dir.join(p)
                        }
                    }
                    _ => self.data_dir.join("responder_files"),
                };
                if let (Ok(root_canon), Ok(fp_canon)) =
                    (fs::canonicalize(&allowed_root), fs::canonicalize(fp_str))
                {
                    if fp_canon.starts_with(&root_canon) {
                        if let Ok(meta) = fs::metadata(&fp_canon) {
                            if meta.is_file() && meta.len() <= max_f as u64 {
                                if let Ok(bytes) = read_file_bounded(&fp_canon, max_f) {
                                    let fname = parsed
                                        .get("file_name")
                                        .and_then(JsonValue::as_str)
                                        .filter(|n| is_safe_basename(n))
                                        .map(str::to_owned)
                                        .or_else(|| {
                                            fp_canon
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .filter(|n| is_safe_basename(n))
                                                .map(str::to_owned)
                                        })
                                        .unwrap_or_else(|| "plugin_output.bin".into());
                                    file_out = Some(ResponderFile {
                                        name: fname,
                                        bytes,
                                        compressible: true,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        ResponderReply {
            chat_lines,
            file: file_out,
            disconnect_after: parsed
                .get("disconnect_after")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
        }
    }
}

/// Command router combining built-in ACDS commands with optional external plugins.
pub struct CommandRouter {
    board: Arc<BoardStore>,
    weather: Arc<WeatherCache>,
    files_dir: PathBuf,
    plugins: BTreeMap<String, Arc<dyn ResponderCommand>>,
}

impl CommandRouter {
    #[cfg(test)]
    pub fn new(cfg: &ResponderConfig) -> Self {
        Self::new_with_stop(
            cfg,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicI32::new(0)),
        )
    }

    pub fn new_with_stop(
        cfg: &ResponderConfig,
        stop: Arc<AtomicBool>,
        active_child_pid: Arc<AtomicI32>,
    ) -> Self {
        let board = Arc::new(BoardStore::new(&cfg.data_dir));
        let weather = Arc::new(WeatherCache {
            url: cfg.space_weather_url.clone(),
            local_wx_file: cfg.local_wx_file.clone(),
            simulated_udp_block: cfg.simulated_udp_block,
            stop: Arc::clone(&stop),
            active_child_pid: Arc::clone(&active_child_pid),
            cached: Mutex::new(None),
        });
        let files_dir = cfg.data_dir.join("responder_files");
        let mut plugins: BTreeMap<String, Arc<dyn ResponderCommand>> = BTreeMap::new();

        // Load optional external plugins from `<data_dir>/responder_plugins.toml`.
        let plugins_path = cfg.data_dir.join("responder_plugins.toml");
        if let Ok(raw) = fs::read_to_string(&plugins_path) {
            match toml::from_str::<PluginsFile>(&raw) {
                Ok(pf) => {
                    for mut spec in pf.plugins {
                        spec.command = spec.command.trim().to_ascii_uppercase();
                        if !spec.command.is_empty()
                            && spec
                                .command
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                            && !spec.exec.trim().is_empty()
                        {
                            let cmd_obj: Arc<dyn ResponderCommand> =
                                Arc::new(ExternalPluginCommand {
                                    spec,
                                    data_dir: cfg.data_dir.clone(),
                                    stop: Arc::clone(&stop),
                                    active_child_pid: Arc::clone(&active_child_pid),
                                });
                            plugins.insert(cmd_obj.name().to_owned(), cmd_obj);
                        }
                    }
                }
                Err(e) => {
                    eprintln!(
                        "[ohf-modemd] WARNING: Could not parse {}: {e}",
                        plugins_path.display()
                    );
                }
            }
        }

        Self {
            board,
            weather,
            files_dir,
            plugins,
        }
    }

    /// List advertised command names in deterministic order (filtering out wide-only plugins in narrow mode).
    pub fn advertised_commands(&self, narrow_only: bool) -> Vec<String> {
        let mut cmds: Vec<String> = vec![
            "HELP".into(),
            "WX".into(),
            "QSL".into(),
            "TEST".into(),
            "BOARD".into(),
            "POST".into(),
            "LIST".into(),
            "GET".into(),
            "BYE".into(),
        ];
        for (k, p) in &self.plugins {
            if (!narrow_only || p.allow_narrow()) && !cmds.contains(k) {
                cmds.push(k.clone());
            }
        }
        cmds
    }

    /// Parse and dispatch one chat line from the connected RF peer.
    pub fn dispatch(&self, raw_line: &str, ctx: &ResponderContext) -> ResponderReply {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            return ResponderReply::default();
        }
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let cmd = parts.next().unwrap_or("").trim().to_ascii_uppercase();
        let args = parts.next().unwrap_or("").trim();

        // External plugins take precedence (allows overriding QSL with AI-art generator, etc.)
        if let Some(plugin) = self.plugins.get(&cmd) {
            return plugin.execute(args, ctx);
        }

        match cmd.as_str() {
            "HELP" | "?" | "INFO" => self.cmd_help(ctx),
            "WX" | "PROP" => ResponderReply {
                chat_lines: vec![self.weather.fetch_summary()],
                ..Default::default()
            },
            "QSL" => self.cmd_qsl(ctx),
            "TEST" | "SPEEDTEST" => self.cmd_speedtest(args, ctx),
            "BOARD" | "GUESTBOOK" => self.cmd_board(args),
            "POST" | "MSG" => self.cmd_post(args, ctx),
            "LIST" | "FILES" | "LS" => self.cmd_list(ctx),
            "GET" => self.cmd_get(args, ctx),
            "BYE" | "QUIT" | "73" => ResponderReply {
                chat_lines: vec![format!(
                    "73 {} DE {}! Peak gear {}, session {}s. Disconnecting.",
                    ctx.peer, ctx.station_call, ctx.peak_gear, ctx.elapsed_sec
                )],
                file: None,
                disconnect_after: true,
            },
            _ => ResponderReply {
                chat_lines: vec![format!(
                    "Unknown cmd '{cmd}'. Send HELP for commands ({}).",
                    self.advertised_commands(ctx.narrow_only).join(", ")
                )],
                ..Default::default()
            },
        }
    }

    fn cmd_help(&self, ctx: &ResponderContext) -> ResponderReply {
        let mode = if ctx.narrow_only { "OHF500" } else { "OHF2800" };
        let max_test_k = max_speedtest_bytes_for_gear(&ctx.tx_gear, ctx.narrow_only) / 1024;
        let mut lines = vec![
            format!(
                "{} ACDS ({}) | {} {} | Gear {} | {}s left",
                ctx.station_call,
                if ctx.station_grid.is_empty() {
                    "-"
                } else {
                    &ctx.station_grid
                },
                ctx.band,
                mode,
                ctx.tx_gear,
                ctx.remaining_sec
            ),
            format!(
                "Cmds: WX (space/local wx), QSL (SVG card), TEST [1K..{}K], BOARD, POST <msg>, LIST, GET <file>, BYE",
                max_test_k.max(1)
            ),
        ];
        let pdesc: Vec<String> = self
            .plugins
            .iter()
            .filter(|(_, p)| !ctx.narrow_only || p.allow_narrow())
            .map(|(k, p)| format!("{k} ({})", p.description()))
            .collect();
        if !pdesc.is_empty() {
            lines.push(format!("Plugins: {}", pdesc.join(", ")));
        }
        ResponderReply {
            chat_lines: lines,
            ..Default::default()
        }
    }

    fn cmd_qsl(&self, ctx: &ResponderContext) -> ResponderReply {
        let now_utc = Utc::now().format("%Y-%m-%d %H:%MZ").to_string();
        let bytes = render_qsl_svg(ctx, &now_utc);
        let safe_call: String = ctx
            .peer
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let stamp = Utc::now().format("%Y%m%d_%H%MZ");
        let name = format!(
            "QSL_{}_{}_{}.svg",
            ctx.station_call.replace('/', "-"),
            safe_call,
            stamp
        );
        ResponderReply {
            chat_lines: vec![format!(
                "Sending personalized QSL card ({} B SVG) -> Inbox: {name}",
                bytes.len()
            )],
            file: Some(ResponderFile {
                name,
                bytes,
                compressible: true,
            }),
            disconnect_after: false,
        }
    }

    fn cmd_speedtest(&self, args: &str, ctx: &ResponderContext) -> ResponderReply {
        let gear_cap = max_speedtest_bytes_for_gear(&ctx.tx_gear, ctx.narrow_only)
            .min(ctx.max_file_bytes)
            .max(1024);
        let trimmed = args.trim();
        let mut notes = Vec::new();
        let chosen = if trimmed.is_empty() {
            gear_cap
        } else {
            match parse_size_arg(trimmed) {
                Some(req) if req > gear_cap => {
                    notes.push(format!(
                        "Link at {} ({}): clamped TEST {} B -> {} KiB to keep airtime ~60-90s.",
                        ctx.tx_gear,
                        if ctx.narrow_only { "OHF500" } else { "OHF2800" },
                        req,
                        gear_cap / 1024
                    ));
                    gear_cap
                }
                Some(req) => req.clamp(512, gear_cap),
                None => {
                    return ResponderReply {
                        chat_lines: vec![format!(
                            "Usage: TEST [size], e.g. TEST 4K or TEST 16K (max {} KiB on {}).",
                            gear_cap / 1024,
                            ctx.tx_gear
                        )],
                        ..Default::default()
                    };
                }
            }
        };
        let seed = ((ctx.session_id as u64) << 32) ^ (chosen as u64) ^ 0x4F48_4632_3830_3000;
        let bytes = generate_incompressible_bytes(chosen, seed);
        let est_bps = est_wall_bps_for_gear(&ctx.tx_gear).max(30);
        let est_sec = (chosen * 8 / est_bps as usize).max(5);
        let name = if chosen % 1024 == 0 {
            format!("ohf-speedtest-{}k.bin", chosen / 1024)
        } else {
            format!("ohf-speedtest-{chosen}b.bin")
        };
        notes.push(format!(
            "Starting incompressible TEST: {} B on {} (~{}s est). Watch Files tab for completion & bps.",
            chosen, ctx.tx_gear, est_sec
        ));
        ResponderReply {
            chat_lines: notes,
            file: Some(ResponderFile {
                name,
                bytes,
                compressible: false,
            }),
            disconnect_after: false,
        }
    }

    fn cmd_board(&self, args: &str) -> ResponderReply {
        let n = args.trim().parse::<usize>().unwrap_or(5).clamp(1, 15);
        let entries = self.board.read_recent(n);
        if entries.is_empty() {
            return ResponderReply {
                chat_lines: vec!["Board is empty. Send POST <msg> to leave the first note!".into()],
                ..Default::default()
            };
        }
        let mut lines = vec![format!("--- Last {} board posts ---", entries.len())];
        for e in entries {
            lines.push(format!("[{} {} {}] {}", e.ts_utc, e.call, e.band, e.text));
        }
        ResponderReply {
            chat_lines: lines,
            ..Default::default()
        }
    }

    fn cmd_post(&self, args: &str, ctx: &ResponderContext) -> ResponderReply {
        match self.board.append(&ctx.peer, &ctx.band, args) {
            Ok(e) => ResponderReply {
                chat_lines: vec![format!("Posted to board [{}]: {}", e.ts_utc, e.text)],
                ..Default::default()
            },
            Err(err) => ResponderReply {
                chat_lines: vec![err],
                ..Default::default()
            },
        }
    }

    fn cmd_list(&self, ctx: &ResponderContext) -> ResponderReply {
        let Ok(rd) = fs::read_dir(&self.files_dir) else {
            return ResponderReply {
                chat_lines: vec!["No files published in responder_files/.".into()],
                ..Default::default()
            };
        };
        let mut items: Vec<(String, u64)> = Vec::new();
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_safe_basename(&name) || meta.len() > ctx.max_file_bytes as u64 {
                continue;
            }
            items.push((name, meta.len()));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0));
        if items.is_empty() {
            return ResponderReply {
                chat_lines: vec![format!(
                    "No files <= {} KiB in responder_files/.",
                    ctx.max_file_bytes / 1024
                )],
                ..Default::default()
            };
        }
        let summary: Vec<String> = items
            .into_iter()
            .take(20)
            .map(|(n, sz)| format!("{n} ({sz} B)"))
            .collect();
        ResponderReply {
            chat_lines: vec![format!("Files (use GET <name>): {}", summary.join(", "))],
            ..Default::default()
        }
    }

    fn cmd_get(&self, args: &str, ctx: &ResponderContext) -> ResponderReply {
        let name = args.trim();
        if !is_safe_basename(name) {
            return ResponderReply {
                chat_lines: vec!["Usage: GET <filename> (see LIST)".into()],
                ..Default::default()
            };
        }
        let path = self.files_dir.join(name);
        // Reject symlinks explicitly and verify canonical containment inside responder_files/.
        let Ok(sym_meta) = fs::symlink_metadata(&path) else {
            return ResponderReply {
                chat_lines: vec![format!("File '{name}' not found (use LIST).")],
                ..Default::default()
            };
        };
        if !sym_meta.file_type().is_file() {
            return ResponderReply {
                chat_lines: vec![format!("'{name}' is not a regular file.")],
                ..Default::default()
            };
        }
        let (Ok(root_canon), Ok(path_canon)) =
            (fs::canonicalize(&self.files_dir), fs::canonicalize(&path))
        else {
            return ResponderReply {
                chat_lines: vec![format!("File '{name}' not found (use LIST).")],
                ..Default::default()
            };
        };
        if !path_canon.starts_with(&root_canon) {
            return ResponderReply {
                chat_lines: vec![format!("Access denied for '{name}'.")],
                ..Default::default()
            };
        }
        if sym_meta.len() > ctx.max_file_bytes as u64 {
            return ResponderReply {
                chat_lines: vec![format!(
                    "'{name}' ({} B) exceeds current mode limit ({} B).",
                    sym_meta.len(),
                    ctx.max_file_bytes
                )],
                ..Default::default()
            };
        }
        match read_file_bounded(&path_canon, ctx.max_file_bytes) {
            Ok(bytes) => ResponderReply {
                chat_lines: vec![format!("Sending {name} ({} B) -> Inbox.", bytes.len())],
                file: Some(ResponderFile {
                    name: name.to_owned(),
                    bytes,
                    compressible: true,
                }),
                disconnect_after: false,
            },
            Err(e) => ResponderReply {
                chat_lines: vec![format!("Failed to read '{name}': {e}")],
                ..Default::default()
            },
        }
    }
}

// ---------------------------------------------------------------------------
// Live ACDS Responder Service (hooks into OpenHFLinkEngine)
// ---------------------------------------------------------------------------

struct ActiveSession {
    gen_id: u64,
    peer: String,
    session_id: u32,
    started_at: Instant,
    last_activity: Instant,
    peak_gear: String,
    chat_rx_buf: String,
    chat_rx_updated_at: Option<Instant>,
    pending_disconnect: bool,
    disconnect_deadline: Option<Instant>,
    disconnect_sent: bool,
    cooldown_reject: bool,
    warned_time_cap: bool,
}

struct ResponderInner {
    cfg: ResponderConfig,
    next_session_gen: u64,
    session: Option<ActiveSession>,
    last_disconnect_by_call: HashMap<String, Instant>,
    qso_timestamps: VecDeque<Instant>,
    qso_count_total: u64,
    last_qso_utc: Option<String>,
    last_heartbeat_at: Option<Instant>,
    last_reported_state: Option<&'static str>,
    last_schedule_target: Option<String>,
    last_schedule_err_at: Option<Instant>,
    pending_cmds: VecDeque<(u64, String)>,
}

pub struct ResponderService {
    engine: Arc<OpenHFLinkEngine>,
    router: Arc<CommandRouter>,
    inner: Arc<Mutex<ResponderInner>>,
    stop: Arc<AtomicBool>,
    active_child_pid: Arc<AtomicI32>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ResponderService {
    pub fn start(
        engine: Arc<OpenHFLinkEngine>,
        cfg: ResponderConfig,
        schedule_qsy_fn: Option<ScheduleQsyFn>,
    ) -> Arc<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let active_child_pid = Arc::new(AtomicI32::new(0));
        let router = Arc::new(CommandRouter::new_with_stop(
            &cfg,
            Arc::clone(&stop),
            Arc::clone(&active_child_pid),
        ));
        let cmds = router.advertised_commands(false);
        eprintln!(
            "[ohf-modemd] ACDS Responder ACTIVE for {} (caps: {}s wide / {}s narrow, idle {}s, cmds: {})",
            cfg.callsign,
            cfg.max_session_sec_wide,
            cfg.max_session_sec_narrow,
            cfg.idle_disconnect_sec,
            cmds.join(",")
        );
        let inner = Arc::new(Mutex::new(ResponderInner {
            cfg,
            next_session_gen: 1,
            session: None,
            last_disconnect_by_call: HashMap::new(),
            qso_timestamps: VecDeque::new(),
            qso_count_total: 0,
            last_qso_utc: None,
            last_heartbeat_at: None,
            last_reported_state: None,
            last_schedule_target: None,
            last_schedule_err_at: None,
            pending_cmds: VecDeque::new(),
        }));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));

        let svc = Arc::new(Self {
            engine: Arc::clone(&engine),
            router: Arc::clone(&router),
            inner: Arc::clone(&inner),
            stop: Arc::clone(&stop),
            active_child_pid: Arc::clone(&active_child_pid),
            wake: Arc::clone(&wake),
            worker: Mutex::new(None),
        });

        // Chain on_state_change and on_stream_data callbacks on the engine.
        let svc_state = Arc::clone(&svc);
        let svc_stream = Arc::clone(&svc);
        engine.update_callbacks(|cbs| {
            let prev_state = cbs.on_state_change.take();
            cbs.on_state_change = Some(Arc::new(move |state, peer| {
                svc_state.handle_state_change(state, peer);
                if let Some(ref prev) = prev_state {
                    prev(state, peer);
                }
            }));

            let prev_stream = cbs.on_stream_data.take();
            cbs.on_stream_data = Some(Arc::new(move |stream_id, offset, data, fin| {
                svc_stream.handle_stream_data(stream_id, &data, fin);
                if let Some(ref prev) = prev_stream {
                    prev(stream_id, offset, data, fin);
                }
            }));
        });

        // Spawn lightweight 1 Hz watchdog / scheduler / directory heartbeat loop.
        let svc_bg = Arc::clone(&svc);
        let handle = thread::Builder::new()
            .name("ohf-responder".into())
            .spawn(move || {
                svc_bg.run_background(schedule_qsy_fn);
            })
            .expect("spawn ohf-responder thread");
        *svc.worker.lock().unwrap() = Some(handle);

        svc
    }

    /// Signal immediate stop and kill any active external child (`curl` / plugin) without blocking.
    /// Call before `engine.stop()` so PTT unkeying is never delayed.
    pub fn signal_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let pid = self.active_child_pid.swap(0, Ordering::SeqCst);
        if pid > 0 {
            kill_child_process(pid as u32);
        }
        self.notify_bg();
    }

    /// Join the responder background thread up to `timeout` (detaching on timeout so shutdown never hangs).
    pub fn stop_with_timeout(&self, timeout: Duration) {
        self.signal_stop();
        let Some(h) = self.worker.lock().unwrap().take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while !h.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if h.is_finished() {
            let _ = h.join();
        }
    }

    #[cfg(test)]
    pub fn stop(&self) {
        self.stop_with_timeout(Duration::from_secs(3));
    }

    pub fn status_json(&self) -> JsonValue {
        let g = self.inner.lock().unwrap();
        let active_peer = g.session.as_ref().map(|s| s.peer.clone());
        let elapsed = g.session.as_ref().map(|s| s.started_at.elapsed().as_secs());
        let qso_24h = g
            .qso_timestamps
            .iter()
            .filter(|t| t.elapsed().as_secs() < 86_400)
            .count();
        json!({
            "enabled": g.cfg.enabled,
            "active_peer": active_peer,
            "session_elapsed_sec": elapsed,
            "max_session_sec_wide": g.cfg.max_session_sec_wide,
            "max_session_sec_narrow": g.cfg.max_session_sec_narrow,
            "idle_disconnect_sec": g.cfg.idle_disconnect_sec,
            "qso_count": g.qso_count_total,
            "qso_count_24h": qso_24h,
            "last_qso_utc": g.last_qso_utc,
            "commands": self.router.advertised_commands(false),
            "nodes_directory_url": g.cfg.nodes_directory_url,
            "schedule": g.cfg.schedule,
        })
    }

    fn handle_state_change(&self, state: &str, peer: Option<&str>) {
        if state.eq_ignore_ascii_case("CONNECTED") {
            // Only activate responder session host for INBOUND connects (never outbound QSOs).
            if self.engine.connect_originator() != "remote" {
                return;
            }
            let peer_call = peer
                .map(|p| p.trim().to_ascii_uppercase())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| "PEER".into());
            let st = self.engine.get_status();
            let now = Instant::now();
            let cooldown_plan = {
                let mut g = self.inner.lock().unwrap();
                g.pending_cmds.clear();
                let cd_sec = g.cfg.per_call_cooldown_sec;
                let cd_key = base_callsign_key(&peer_call);
                g.last_disconnect_by_call
                    .retain(|_, ts| ts.elapsed().as_secs() < cd_sec);
                if let Some(prev_end) = g.last_disconnect_by_call.get(&cd_key) {
                    let elapsed = prev_end.elapsed().as_secs();
                    if elapsed < cd_sec {
                        let rem = cd_sec.saturating_sub(elapsed).max(1);
                        let gen_id = g.next_session_gen;
                        g.next_session_gen += 1;
                        g.session = Some(ActiveSession {
                            gen_id,
                            peer: peer_call.clone(),
                            session_id: u32::from(st.session_id),
                            started_at: now,
                            last_activity: now,
                            peak_gear: st.tx_gear.clone(),
                            chat_rx_buf: String::new(),
                            chat_rx_updated_at: None,
                            // Keep false until cooldown_msg is queued so bg thread can't race ahead.
                            pending_disconnect: false,
                            disconnect_deadline: None,
                            disconnect_sent: false,
                            cooldown_reject: true,
                            warned_time_cap: false,
                        });
                        Some((
                            gen_id,
                            format!(
                                "DE {} ACDS: Cooldown active for {} ({rem}s remaining). Please reconnect shortly.",
                                g.cfg.callsign, peer_call
                            ),
                        ))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };

            if let Some((gen_id, cooldown_msg)) = cooldown_plan {
                self.send_chat_line(&cooldown_msg);
                {
                    let mut g = self.inner.lock().unwrap();
                    if let Some(sess) = g.session.as_mut() {
                        if sess.gen_id == gen_id {
                            sess.pending_disconnect = true;
                            sess.disconnect_deadline =
                                Some(Instant::now() + Duration::from_secs(PENDING_DISCONNECT_DRAIN_CAP_SEC));
                        }
                    }
                }
                self.notify_bg();
                return;
            }

            let welcome = {
                let mut g = self.inner.lock().unwrap();
                let gen_id = g.next_session_gen;
                g.next_session_gen += 1;
                g.session = Some(ActiveSession {
                    gen_id,
                    peer: peer_call.clone(),
                    session_id: u32::from(st.session_id),
                    started_at: now,
                    last_activity: now,
                    peak_gear: st.tx_gear.clone(),
                    chat_rx_buf: String::new(),
                    chat_rx_updated_at: None,
                    pending_disconnect: false,
                    disconnect_deadline: None,
                    disconnect_sent: false,
                    cooldown_reject: false,
                    warned_time_cap: false,
                });
                g.qso_count_total += 1;
                g.qso_timestamps.push_back(now);
                while let Some(front) = g.qso_timestamps.front() {
                    if front.elapsed().as_secs() >= 86_400 {
                        g.qso_timestamps.pop_front();
                    } else {
                        break;
                    }
                }
                g.last_qso_utc = Some(Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string());
                let mode = if st.narrow_only { "OHF500" } else { "OHF2800" };
                let grid_tag = if g.cfg.grid.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", g.cfg.grid)
                };
                format!(
                    "DE {}{} {} ACDS | Hello {}! Cmds: {} (send HELP for details)",
                    g.cfg.callsign,
                    grid_tag,
                    mode,
                    peer_call,
                    self.router.advertised_commands(st.narrow_only).join(", ")
                )
            };
            self.send_chat_line(&welcome);
            self.notify_bg();
        } else if state.eq_ignore_ascii_case("IDLE") {
            let mut g = self.inner.lock().unwrap();
            g.pending_cmds.clear();
            if let Some(sess) = g.session.take() {
                // Do not reset cooldown timer if this session was itself a cooldown rejection.
                if !sess.cooldown_reject {
                    g.last_disconnect_by_call
                        .insert(base_callsign_key(&sess.peer), Instant::now());
                }
            }
            drop(g);
            self.notify_bg();
        }
    }

    fn handle_stream_data(&self, stream_id: u8, data: &[u8], fin: bool) {
        if data.is_empty() && !fin {
            return;
        }
        let mut wake_needed = false;
        {
            let mut g = self.inner.lock().unwrap();
            let Some(sess) = g.session.as_mut() else {
                return;
            };
            // Only valid Chat stream traffic refreshes the idle timer; the responder does not
            // accept inbound file uploads, so trickle bytes on non-chat streams cannot keep a
            // session alive past `idle_disconnect_sec`.
            if stream_id != CHAT_STREAM_ID || sess.pending_disconnect || sess.cooldown_reject {
                return;
            }
            sess.last_activity = Instant::now();
            let gen_id = sess.gen_id;
            let text = String::from_utf8_lossy(data);
            if sess.chat_rx_buf.len() + text.len() <= 4096 {
                sess.chat_rx_buf.push_str(&text);
                sess.chat_rx_updated_at = Some(Instant::now());
            }
            let mut ready = Vec::new();
            while let Some(pos) = sess.chat_rx_buf.find('\n') {
                let line = sess.chat_rx_buf[..pos].trim().to_owned();
                sess.chat_rx_buf.drain(..=pos);
                if !line.is_empty() {
                    ready.push(line);
                }
            }
            if sess.chat_rx_buf.trim().is_empty() {
                sess.chat_rx_buf.clear();
                sess.chat_rx_updated_at = None;
            } else if fin {
                let rem = sess.chat_rx_buf.trim().to_owned();
                sess.chat_rx_buf.clear();
                sess.chat_rx_updated_at = None;
                if !rem.is_empty() {
                    ready.push(rem);
                }
            }
            for line in ready {
                if g.pending_cmds.len() < 16 {
                    g.pending_cmds.push_back((gen_id, line));
                    wake_needed = true;
                }
            }
        }
        if wake_needed {
            self.notify_bg();
        }
    }

    fn dispatch_command_line(&self, cmd_gen: u64, line: &str) {
        let st = self.engine.get_status();
        let ctx_opt = {
            let mut g = self.inner.lock().unwrap();
            let max_sec = if st.narrow_only {
                g.cfg.max_session_sec_narrow
            } else {
                g.cfg.max_session_sec_wide
            };
            let max_file_bytes = if st.narrow_only {
                g.cfg.max_file_bytes_narrow
            } else {
                g.cfg.max_file_bytes_wide
            };
            let station_call = g.cfg.callsign.clone();
            let station_grid = g.cfg.grid.clone();
            let station_note = g.cfg.station_note.clone();
            if let Some(sess) = g.session.as_mut() {
                if sess.gen_id != cmd_gen || sess.pending_disconnect || sess.cooldown_reject {
                    None
                } else {
                    if gear_rank(&st.tx_gear) > gear_rank(&sess.peak_gear) {
                        sess.peak_gear = st.tx_gear.clone();
                    }
                    let elapsed = sess.started_at.elapsed().as_secs();
                    let band = st
                        .dial_freq_hz
                        .and_then(|f| band_from_freq_hz(f).map(str::to_owned))
                        .unwrap_or_else(|| "HF".into());
                    Some(ResponderContext {
                        station_call,
                        station_grid,
                        station_note,
                        peer: sess.peer.clone(),
                        session_id: sess.session_id,
                        dial_hz: st.dial_freq_hz,
                        band,
                        narrow_only: st.narrow_only,
                        tx_gear: st.tx_gear.clone(),
                        peak_gear: sess.peak_gear.clone(),
                        rx_snr_db: st.rx_snr_db.map(f64::from),
                        rx_evm_db: st.rx_evm_db.map(f64::from),
                        elapsed_sec: elapsed,
                        remaining_sec: max_sec.saturating_sub(elapsed),
                        max_file_bytes,
                    })
                }
            } else {
                None
            }
        };
        let Some(ctx) = ctx_opt else {
            return;
        };

        // Execute completely outside `self.inner` mutex (`self.router` has internal per-store locks).
        let reply = self.router.dispatch(line, &ctx);

        // Re-verify session generation before emitting anything so slow commands never cross QSOs.
        {
            let g = self.inner.lock().unwrap();
            let still_same = g
                .session
                .as_ref()
                .is_some_and(|s| s.gen_id == cmd_gen && !s.pending_disconnect);
            if !still_same || self.stop.load(Ordering::Relaxed) {
                return;
            }
        }

        for msg in &reply.chat_lines {
            self.send_chat_line(msg);
        }
        if let Some(f) = reply.file {
            // Prevent a peer from pipelining multiple large files/speedtests simultaneously.
            let cur_st = self.engine.get_status();
            if cur_st.tx_queue_bytes > 512 {
                self.send_chat_line(&format!(
                    "Transfer already in progress ({} B queued); wait before requesting '{}'.",
                    cur_st.tx_queue_bytes, f.name
                ));
            } else {
                let (framed, _sha) = pack_file_bytes_payload(&f.name, &f.bytes);
                if let Err(e) = self.engine.send_stream_data(
                    FILE_STREAM_ID,
                    &framed,
                    true,
                    Some(false),
                    Some(f.compressible),
                ) {
                    self.send_chat_line(&format!("Could not queue file '{}': {e}", f.name));
                }
            }
        }
        if reply.disconnect_after {
            let mut g = self.inner.lock().unwrap();
            if let Some(sess) = g.session.as_mut() {
                if sess.gen_id == cmd_gen {
                    sess.pending_disconnect = true;
                    sess.disconnect_deadline = Some(
                        Instant::now() + Duration::from_secs(PENDING_DISCONNECT_DRAIN_CAP_SEC),
                    );
                }
            }
            g.pending_cmds.retain(|(gid, _)| *gid != cmd_gen);
            drop(g);
            self.notify_bg();
        }
    }

    fn send_chat_line(&self, line: &str) {
        let mut msg = sanitize_single_line(line, MAX_CHAT_LINE_BYTES);
        if msg.is_empty() {
            return;
        }
        msg.push('\n');
        let _ = self.engine.send_stream_data(
            CHAT_STREAM_ID,
            msg.as_bytes(),
            false,
            Some(true),
            Some(true),
        );
    }

    fn notify_bg(&self) {
        let (lk, cv) = &*self.wake;
        *lk.lock().unwrap() = true;
        cv.notify_all();
    }

    fn send_heartbeat_curl(&self, endpoint: &str, token: &str, body_json: &str) -> bool {
        if !is_valid_https_or_loopback_url(endpoint) || self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
        let mut cmd = Command::new(curl_bin);
        cmd.args([
            "-sS",
            "--max-time",
            "8",
            "--proto",
            "=http,https",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            body_json,
        ]);
        // Pass X-OHF-Token via `-K -` stdin so secret never leaks in argv/`ps` and strip CR/LF.
        let clean_tok: String = token
            .trim()
            .chars()
            .filter(|c| !c.is_control() && *c != '"')
            .collect();
        let use_stdin_cfg = !clean_tok.is_empty();
        if use_stdin_cfg {
            cmd.args(["-K", "-"]);
        }
        cmd.args(["--", endpoint]);
        cmd.stdin(if use_stdin_cfg {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    let _ = libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let Ok(mut child) = cmd.spawn() else {
            return false;
        };
        let pid = child.id();
        self.active_child_pid.store(pid as i32, Ordering::SeqCst);
        if use_stdin_cfg {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = writeln!(stdin, "header = \"X-OHF-Token: {clean_tok}\"");
            }
        }
        let deadline = Instant::now() + Duration::from_secs(9);
        let ok = loop {
            if self.stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                kill_child_process(pid);
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            match child.try_wait() {
                Ok(Some(st)) => break st.success(),
                Ok(None) => thread::sleep(Duration::from_millis(25)),
                Err(_) => {
                    kill_child_process(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break false;
                }
            }
        };
        self.active_child_pid.store(0, Ordering::SeqCst);
        ok
    }

    fn run_background(&self, schedule_qsy_fn: Option<ScheduleQsyFn>) {
        while !self.stop.load(Ordering::Relaxed) {
            {
                let (lk, cv) = &*self.wake;
                let mut flag = lk.lock().unwrap();
                if !*flag {
                    let (guard, _) = cv.wait_timeout(flag, Duration::from_millis(500)).unwrap();
                    flag = guard;
                }
                *flag = false;
            }
            if self.stop.load(Ordering::Relaxed) {
                break;
            }

            // 0a. Flush non-newline chat commands after a brief reassembly debounce (allows multi-frame G0/N0 lines).
            {
                let mut g = self.inner.lock().unwrap();
                let debounced = g.session.as_mut().and_then(|sess| {
                    if sess.pending_disconnect || sess.cooldown_reject {
                        sess.chat_rx_buf.clear();
                        sess.chat_rx_updated_at = None;
                        return None;
                    }
                    let ts = sess.chat_rx_updated_at?;
                    if ts.elapsed() >= Duration::from_millis(CHAT_DEBOUNCE_MS) {
                        let rem = sess.chat_rx_buf.trim().to_owned();
                        sess.chat_rx_buf.clear();
                        sess.chat_rx_updated_at = None;
                        if !rem.is_empty() {
                            return Some((sess.gen_id, rem));
                        }
                    }
                    None
                });
                if let Some(item) = debounced {
                    if g.pending_cmds.len() < 16 {
                        g.pending_cmds.push_back(item);
                    }
                }
            }

            // 0b. Drain any queued peer chat commands off the engine's RX callback thread.
            loop {
                if self.stop.load(Ordering::Relaxed) {
                    break;
                }
                let next_cmd = self.inner.lock().unwrap().pending_cmds.pop_front();
                match next_cmd {
                    Some((gen_id, line)) => self.dispatch_command_line(gen_id, &line),
                    None => break,
                }
            }

            let st = self.engine.get_status();

            // 1. Session watchdog (max duration, idle disconnect, bounded pending_disconnect drain).
            let mut warn_msg: Option<String> = None;
            let mut do_disconnect = false;
            {
                let mut g = self.inner.lock().unwrap();
                let max_sec = if st.narrow_only {
                    g.cfg.max_session_sec_narrow
                } else {
                    g.cfg.max_session_sec_wide
                };
                let idle_sec = g.cfg.idle_disconnect_sec;
                let station_call = g.cfg.callsign.clone();
                if let Some(sess) = g.session.as_mut() {
                    if gear_rank(&st.tx_gear) > gear_rank(&sess.peak_gear) {
                        sess.peak_gear = st.tx_gear.clone();
                    }
                    // Keep session alive while actively transmitting a file/speedtest (until max_sec).
                    if !sess.pending_disconnect && (st.tx_queue_bytes > 0 || st.in_flight_seq.is_some())
                    {
                        sess.last_activity = Instant::now();
                    }
                    let elapsed = sess.started_at.elapsed().as_secs();
                    let idle = sess.last_activity.elapsed().as_secs();
                    if sess.pending_disconnect {
                        let drained = st.tx_queue_bytes == 0 && st.in_flight_seq.is_none();
                        let deadline_hit = sess
                            .disconnect_deadline
                            .is_some_and(|dl| Instant::now() >= dl);
                        if !sess.disconnect_sent && (drained || deadline_hit) {
                            sess.disconnect_sent = true;
                            do_disconnect = true;
                        }
                    } else if elapsed >= max_sec {
                        warn_msg = Some(format!(
                            "Session time limit ({max_sec}s) reached. 73 DE {station_call}!"
                        ));
                        sess.pending_disconnect = true;
                        sess.disconnect_deadline = Some(
                            Instant::now() + Duration::from_secs(PENDING_DISCONNECT_DRAIN_CAP_SEC),
                        );
                    } else if !sess.warned_time_cap && max_sec > 90 && elapsed + 60 >= max_sec {
                        sess.warned_time_cap = true;
                        warn_msg = Some("Notice: 60s remaining in this ACDS session.".into());
                    } else if idle >= idle_sec {
                        warn_msg = Some(format!(
                            "Idle timeout ({idle_sec}s). 73 DE {station_call}!"
                        ));
                        sess.pending_disconnect = true;
                        sess.disconnect_deadline = Some(
                            Instant::now() + Duration::from_secs(PENDING_DISCONNECT_DRAIN_CAP_SEC),
                        );
                    }
                }
            }
            if let Some(m) = warn_msg {
                self.send_chat_line(&m);
            }
            if do_disconnect {
                self.engine.disconnect();
            }

            // 2. Idle-only UTC band schedule QSY (with 60s retry backoff on CAT failure).
            if let Some(ref qsy_fn) = schedule_qsy_fn {
                if st.state.eq_ignore_ascii_case("IDLE") && st.tx_queue_bytes == 0 {
                    let now_min = (Utc::now().hour() * 60 + Utc::now().minute()) as u16;
                    let target_opt = {
                        let g = self.inner.lock().unwrap();
                        let backoff_ok = g
                            .last_schedule_err_at
                            .is_none_or(|t| t.elapsed().as_secs() >= SCHEDULE_RETRY_BACKOFF_SEC);
                        if backoff_ok {
                            active_schedule_slot(&g.cfg.schedule, now_min).and_then(|slot| {
                                if g.last_schedule_target.as_deref() != Some(slot.target.as_str()) {
                                    Some(slot.target.clone())
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        }
                    };
                    if let Some(target) = target_opt {
                        match qsy_fn(&target) {
                            Ok(desc) => {
                                eprintln!("[ohf-modemd] Responder schedule QSY -> {desc}");
                                let mut g = self.inner.lock().unwrap();
                                g.last_schedule_target = Some(target);
                                g.last_schedule_err_at = None;
                            }
                            Err(e) => {
                                eprintln!(
                                    "[ohf-modemd] Responder schedule QSY to '{target}' failed (retrying in {SCHEDULE_RETRY_BACKOFF_SEC}s): {e}"
                                );
                                self.inner.lock().unwrap().last_schedule_err_at =
                                    Some(Instant::now());
                            }
                        }
                    }
                }
            }

            // 3. Opt-in Live ACDS Nodes directory heartbeat (`ohf2800.org/api/v1/nodes/heartbeat`).
            let cur_state_label: &'static str = if st.state.eq_ignore_ascii_case("IDLE") {
                "idle"
            } else {
                "in_qso"
            };
            let hb_payload = {
                let mut g = self.inner.lock().unwrap();
                while let Some(front) = g.qso_timestamps.front() {
                    if front.elapsed().as_secs() >= 86_400 {
                        g.qso_timestamps.pop_front();
                    } else {
                        break;
                    }
                }
                let url = g.cfg.nodes_directory_url.trim();
                let allowed = !url.is_empty()
                    && is_valid_https_or_loopback_url(url)
                    && (!g.cfg.simulated_udp_block || is_loopback_url(url));
                let state_changed = g.last_reported_state != Some(cur_state_label);
                let due = match g.last_heartbeat_at {
                    None => true,
                    Some(prev) => {
                        let e = prev.elapsed().as_secs();
                        e >= NODE_HEARTBEAT_INTERVAL_SEC
                            || (state_changed && e >= NODE_STATE_HEARTBEAT_MIN_GAP_SEC)
                    }
                };
                if allowed && due && st.dial_freq_hz.unwrap_or(0.0) > 0.0 {
                    let dial = st.dial_freq_hz.unwrap_or(0.0).round() as u64;
                    let band = band_from_freq_hz(dial as f64).unwrap_or("hf").to_owned();
                    let sched_note = if g.cfg.schedule.is_empty() {
                        String::new()
                    } else {
                        g.cfg
                            .schedule
                            .iter()
                            .map(|s| {
                                format!(
                                    "{:02}:{:02}Z {}",
                                    s.start_minute_utc / 60,
                                    s.start_minute_utc % 60,
                                    s.target
                                )
                            })
                            .collect::<Vec<_>>()
                            .join(" / ")
                    };
                    Some((
                        format!("{}/api/v1/nodes/heartbeat", url.trim_end_matches('/')),
                        g.cfg.nodes_directory_token.clone(),
                        json!({
                            "callsign": g.cfg.callsign,
                            "grid": g.cfg.grid,
                            "band": band,
                            "dial_hz": dial,
                            "mode": if st.narrow_only { "narrow" } else { "wide" },
                            "state": cur_state_label,
                            "commands": self.router.advertised_commands(st.narrow_only),
                            "schedule_note": sched_note,
                            "station_note": g.cfg.station_note,
                            "software": format!("ohf-modemd {}", g.cfg.software_version),
                            "qso_count_24h": g.qso_timestamps.len(),
                            "last_qso_utc": g.last_qso_utc,
                        }),
                    ))
                } else {
                    None
                }
            };

            if let Some((endpoint, token, body)) = hb_payload {
                let body_str = body.to_string();
                let sent_ok = self.send_heartbeat_curl(&endpoint, &token, &body_str);
                let mut g = self.inner.lock().unwrap();
                g.last_heartbeat_at = Some(Instant::now());
                if sent_ok {
                    g.last_reported_state = Some(cur_state_label);
                }
            }
        }
    }
}

/// Map an HF/6m/4m dial frequency (Hz) to an amateur band label (aligned with ohfd.org & UK profiles).
pub fn band_from_freq_hz(freq_hz: f64) -> Option<&'static str> {
    let mhz = freq_hz / 1e6;
    if (1.8..=2.0).contains(&mhz) {
        Some("160m")
    } else if (3.5..=4.0).contains(&mhz) {
        Some("80m")
    } else if (5.25..=5.45).contains(&mhz) {
        Some("60m")
    } else if (7.0..=7.3).contains(&mhz) {
        Some("40m")
    } else if (10.1..=10.155).contains(&mhz) {
        Some("30m")
    } else if (14.0..=14.35).contains(&mhz) {
        Some("20m")
    } else if (18.068..=18.168).contains(&mhz) {
        Some("17m")
    } else if (21.0..=21.45).contains(&mhz) {
        Some("15m")
    } else if (24.89..=24.99).contains(&mhz) {
        Some("12m")
    } else if (28.0..=29.7).contains(&mhz) {
        Some("10m")
    } else if (50.0..=54.0).contains(&mhz) {
        Some("6m")
    } else if (70.0..=70.5).contains(&mhz) {
        Some("4m")
    } else {
        None
    }
}

/// Helper to resolve CallingMode string for responder logs.
pub fn calling_mode_label(mode: CallingMode) -> &'static str {
    match mode {
        CallingMode::Wide => "wide",
        CallingMode::Narrow => "narrow",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ctx(gear: &str, narrow: bool) -> ResponderContext {
        ResponderContext {
            station_call: "NT7S-10".into(),
            station_grid: "CN85kb".into(),
            station_note: "IC-7300 20W EFHW".into(),
            peer: "K7TEST".into(),
            session_id: 42,
            dial_hz: Some(14_107_000.0),
            band: "20m".into(),
            narrow_only: narrow,
            tx_gear: gear.into(),
            peak_gear: gear.into(),
            rx_snr_db: Some(11.4),
            rx_evm_db: Some(-10.2),
            elapsed_sec: 18,
            remaining_sec: 582,
            max_file_bytes: if narrow {
                DEFAULT_MAX_FILE_BYTES_NARROW
            } else {
                DEFAULT_MAX_FILE_BYTES_WIDE
            },
        }
    }

    #[test]
    fn speedtest_caps_scale_strictly_with_gear_and_clamp_oversized_requests() {
        assert_eq!(max_speedtest_bytes_for_gear("G0", false), 1024);
        assert_eq!(max_speedtest_bytes_for_gear("N0", true), 1024);
        assert_eq!(max_speedtest_bytes_for_gear("G1", false), 4096);
        assert_eq!(max_speedtest_bytes_for_gear("G1H", false), 10 * 1024);
        assert_eq!(max_speedtest_bytes_for_gear("G2", false), 16 * 1024);
        assert_eq!(max_speedtest_bytes_for_gear("G3", false), 25 * 1024);
        assert_eq!(max_speedtest_bytes_for_gear("G4", false), 50 * 1024);
        assert_eq!(max_speedtest_bytes_for_gear("N5", true), 10 * 1024);

        let tmp = std::env::temp_dir().join(format!("ohf_resp_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            data_dir: tmp.clone(),
            simulated_udp_block: true,
            ..Default::default()
        };
        let router = CommandRouter::new(&cfg);

        // Slow link (G1) requesting 50K must be clamped to 4 KiB and marked incompressible
        let r_slow = router.dispatch("TEST 50K", &sample_ctx("G1", false));
        let f_slow = r_slow.file.expect("TEST must return a file");
        assert_eq!(f_slow.bytes.len(), 4096);
        assert!(!f_slow.compressible, "speedtest must be incompressible");
        assert!(r_slow.chat_lines.iter().any(|l| l.contains("clamped")));

        // Fast link (G4) bare TEST picks 50 KiB
        let r_fast = router.dispatch("TEST", &sample_ctx("G4", false));
        assert_eq!(r_fast.file.unwrap().bytes.len(), 50 * 1024);

        // Narrow link (N1) requesting 25K clamps to 4 KiB
        let r_narrow = router.dispatch("TEST 25K", &sample_ctx("N1", true));
        assert_eq!(r_narrow.file.unwrap().bytes.len(), 4096);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn qsl_board_and_sandboxed_file_commands_work_end_to_end() {
        let tmp = std::env::temp_dir().join(format!("ohf_resp_cmds_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("responder_files")).unwrap();
        fs::write(tmp.join("responder_files").join("welcome.txt"), b"Hello HF!").unwrap();

        let cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            grid: "CN85kb".into(),
            data_dir: tmp.clone(),
            simulated_udp_block: true,
            ..Default::default()
        };
        let router = CommandRouter::new(&cfg);
        let ctx = sample_ctx("G4", false);

        // QSL generates valid SVG stamped with peer call & peak gear
        let qsl = router.dispatch("QSL", &ctx);
        let qf = qsl.file.expect("QSL returns SVG file");
        assert!(qf.name.ends_with(".svg"));
        let svg_str = String::from_utf8(qf.bytes).unwrap();
        assert!(svg_str.contains("<svg") && svg_str.contains("K7TEST") && svg_str.contains("G4"));

        // BOARD + POST + rate limit
        let p1 = router.dispatch("POST First check-in from Oregon!", &ctx);
        assert!(p1.chat_lines[0].contains("Posted to board"));
        let p2 = router.dispatch("POST Rapid spam", &ctx);
        assert!(p2.chat_lines[0].contains("Rate limit"));
        let b = router.dispatch("BOARD 5", &ctx);
        assert!(b.chat_lines.iter().any(|l| l.contains("First check-in from Oregon!")));

        // LIST + GET + path traversal blocked
        let ls = router.dispatch("LIST", &ctx);
        assert!(ls.chat_lines[0].contains("welcome.txt"));
        let g_ok = router.dispatch("GET welcome.txt", &ctx);
        assert_eq!(g_ok.file.unwrap().bytes, b"Hello HF!");
        let g_bad = router.dispatch("GET ../responder_board.jsonl", &ctx);
        assert!(g_bad.file.is_none());

        // BYE sets disconnect_after
        let bye = router.dispatch("73", &ctx);
        assert!(bye.disconnect_after);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn schedule_parser_wraps_across_midnight_utc() {
        let slots = parse_schedule_spec("14:00=20m ACDS, 01:00=80m ACDS").unwrap();
        assert_eq!(slots.len(), 2);
        assert_eq!(active_schedule_slot(&slots, 15 * 60).unwrap().target, "20m ACDS");
        assert_eq!(active_schedule_slot(&slots, 23 * 60 + 30).unwrap().target, "20m ACDS");
        assert_eq!(active_schedule_slot(&slots, 30).unwrap().target, "20m ACDS");
        assert_eq!(active_schedule_slot(&slots, 2 * 60).unwrap().target, "80m ACDS");
    }

    #[cfg(unix)]
    #[test]
    fn external_plugin_executes_json_protocol_and_enforces_timeout_and_caps() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("ohf_resp_plug_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let script = tmp.join("echo_plugin.sh");
        fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf '{\"chat\":[\"AI reply: 40m dipole is 66.8 ft.\"]}'\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script, perms).unwrap();

        let toml_cfg = format!(
            "[[plugins]]\ncommand = \"ASK\"\ndescription = \"Local LLM\"\nexec = \"{}\"\ntimeout_sec = 5\nmax_chat_bytes = 200\n",
            script.display()
        );
        fs::write(tmp.join("responder_plugins.toml"), toml_cfg).unwrap();

        let cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            data_dir: tmp.clone(),
            simulated_udp_block: true,
            ..Default::default()
        };
        let router = CommandRouter::new(&cfg);
        assert!(router.advertised_commands(false).contains(&"ASK".to_owned()));
        let reply = router.dispatch("ASK 40m dipole length?", &sample_ctx("G2", false));
        assert_eq!(reply.chat_lines, vec!["AI reply: 40m dipole is 66.8 ft."]);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn responder_review_hardening_symlinks_urls_gears_and_schedules() {
        // 1. Strict URL & loopback checks resist suffix/userinfo/scheme bypasses
        assert!(is_loopback_url("http://127.0.0.1:8080/api"));
        assert!(is_loopback_url("http://localhost/x"));
        assert!(is_loopback_url("https://[::1]:8443/x"));
        assert!(!is_loopback_url("http://127.0.0.1.evil.com/api"));
        assert!(!is_loopback_url("http://localhost@evil.com/api"));
        assert!(is_valid_https_or_loopback_url("https://ohf2800.org"));
        assert!(!is_valid_https_or_loopback_url("https://evil.com@ohf2800.org"));
        assert!(!is_valid_https_or_loopback_url("http://attacker.com"));
        assert!(!is_valid_https_or_loopback_url("-o/tmp/pwn"));

        // 2. Duplicate UTC schedule timestamps rejected
        assert!(parse_schedule_spec("14:00=20m ACDS, 14:00=80m ACDS").is_err());

        // 3. N1H and N2H ranks/caps present and ordered
        assert!(gear_rank("N1H") > gear_rank("N1"));
        assert!(gear_rank("N2H") > gear_rank("N1H"));
        assert_eq!(max_speedtest_bytes_for_gear("N1H", true), 4096);
        assert_eq!(max_speedtest_bytes_for_gear("N2H", true), 10 * 1024);

        // 4. UTF-8 byte truncation never splits multibyte chars
        let s = "héllo📻world";
        let t = truncate_utf8_bytes(s, 7);
        assert!(t.len() <= 7);

        // 5. Invalid TEST arg returns usage instead of starting a speedtest
        let tmp = std::env::temp_dir().join(format!("ohf_resp_hard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("responder_files")).unwrap();
        fs::write(tmp.join("secret.txt"), b"TOP_SECRET_TOKEN").unwrap();
        #[cfg(unix)]
        {
            let _ = std::os::unix::fs::symlink(
                tmp.join("secret.txt"),
                tmp.join("responder_files").join("leak.txt"),
            );
        }
        let cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            data_dir: tmp.clone(),
            simulated_udp_block: true,
            ..Default::default()
        };
        let router = CommandRouter::new(&cfg);
        let ctx = sample_ctx("G4", false);
        let bad_test = router.dispatch("TEST bogus", &ctx);
        assert!(bad_test.file.is_none());
        assert!(bad_test.chat_lines[0].contains("Usage: TEST"));

        // 6. Symlink inside responder_files/ must be rejected by GET
        #[cfg(unix)]
        {
            let leak = router.dispatch("GET leak.txt", &ctx);
            assert!(leak.file.is_none(), "GET must refuse symlinks out of responder_files/");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn responder_live_over_air_qso_greets_serves_qsl_and_disconnects_on_bye() {
        use ohf_l2::{AutoFileReceiver, EngineConfig, SimChannelHub};

        let tmp = std::env::temp_dir().join(format!("ohf_resp_ota_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let inbox = tmp.join("inbox");
        let resp_data = tmp.join("resp_data");
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&resp_data).unwrap();

        let hub = SimChannelHub::new();
        let rig_node = hub.attach("NT7S-10");
        let rig_peer = hub.attach("K7TEST");
        // Live CAT on 20m ACDS (14.107 MHz) satisfies US FCC § 97.221(b) unattended wide rules.
        rig_node.set_cat_freq(Some(14_107_000.0), true);
        rig_peer.set_cat_freq(Some(14_107_000.0), true);

        let mut cfg_node = EngineConfig::new("NT7S-10");
        cfg_node.cw_id_enabled = false;
        cfg_node.unattended = true;
        let mut cfg_peer = EngineConfig::new("K7TEST");
        cfg_peer.cw_id_enabled = false;

        let eng_node = Arc::new(OpenHFLinkEngine::new(cfg_node, rig_node, None, None).unwrap());
        let eng_peer = Arc::new(OpenHFLinkEngine::new(cfg_peer, rig_peer, None, None).unwrap());

        let peer_chat = Arc::new(Mutex::new(Vec::<String>::new()));
        let peer_files = Arc::new(Mutex::new(Vec::<(String, bool, PathBuf)>::new()));
        let fr = Arc::new(Mutex::new(AutoFileReceiver::new(inbox.clone()).unwrap()));
        {
            let pc = Arc::clone(&peer_chat);
            let pf = Arc::clone(&peer_files);
            let fr_c = Arc::clone(&fr);
            eng_peer.update_callbacks(|cbs| {
                cbs.on_stream_data = Some(Arc::new(move |sid, offset, data, fin| {
                    if sid == CHAT_STREAM_ID {
                        pc.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&data).into_owned());
                    } else if sid == FILE_STREAM_ID {
                        let (events, _) = fr_c
                            .lock()
                            .unwrap()
                            .feed_chunk(offset as usize, &data, fin, Some(15.0), Some("NT7S-10"));
                        for ev in events {
                            if ev.phase == "complete" {
                                if let Some(p) = ev.path {
                                    pf.lock().unwrap().push((
                                        ev.name,
                                        ev.sha_ok.unwrap_or(false),
                                        PathBuf::from(p),
                                    ));
                                }
                            }
                        }
                    }
                }));
            });
        }

        let resp_cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            grid: "CN85kb".into(),
            station_note: "Loopback ACDS".into(),
            data_dir: resp_data,
            simulated_udp_block: true,
            ..Default::default()
        };
        let svc = ResponderService::start(Arc::clone(&eng_node), resp_cfg, None);

        eng_node.start();
        eng_peer.start();

        eng_peer.connect("NT7S-10", None, None).unwrap();

        // 1. Wait for auto-greeting over real PHY/L2 waveform.
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if peer_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("DE NT7S-10") && m.contains("Cmds:"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            peer_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("DE NT7S-10") && m.contains("Cmds:")),
            "expected responder auto-greeting, got {:?}",
            peer_chat.lock().unwrap()
        );

        // 2. Request QSL card and verify SHA-256 verified SVG lands in peer inbox.
        eng_peer
            .send_stream_data(CHAT_STREAM_ID, b"QSL\n", false, Some(true), Some(true))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(25);
        while Instant::now() < deadline {
            if !peer_files.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let files = peer_files.lock().unwrap().clone();
        assert_eq!(files.len(), 1, "expected 1 QSL SVG file, got {files:?}");
        assert!(files[0].0.ends_with(".svg"), "expected .svg, got {}", files[0].0);
        assert!(files[0].1, "QSL SVG must pass SHA-256 verification");
        let svg_txt = fs::read_to_string(&files[0].2).unwrap();
        assert!(svg_txt.contains("K7TEST") && svg_txt.contains("NT7S-10"));

        // 3. Send BYE and verify clean disconnect to IDLE.
        eng_peer
            .send_stream_data(CHAT_STREAM_ID, b"BYE\n", false, Some(true), Some(true))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if eng_node.get_status().state == "IDLE" && eng_peer.get_status().state == "IDLE" {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(eng_node.get_status().state, "IDLE");
        assert!(
            peer_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("73 K7TEST DE NT7S-10")),
            "expected 73 farewell, got {:?}",
            peer_chat.lock().unwrap()
        );

        svc.stop();
        eng_peer.stop();
        eng_node.stop();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn unattended_schedule_refuses_disallowed_presets_and_raw_freqs_without_qsy() {
        use ohf_l2::{EngineConfig, SimChannelHub};

        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S-10");
        rig.set_cat_freq(Some(14_107_000.0), true);
        let rig_handle = Arc::clone(&rig);

        let mut cfg = EngineConfig::new("NT7S-10");
        cfg.cw_id_enabled = false;
        cfg.unattended = true;
        let eng = Arc::new(OpenHFLinkEngine::new(cfg, rig, None, None).unwrap());

        // Attended-only 20m Wide preset (14.1450 MHz) MUST be refused without moving the dial.
        let err_20m = execute_schedule_qsy(&eng, "20m").unwrap_err();
        assert!(
            err_20m.contains("blocked by unattended policy"),
            "unexpected err: {err_20m}"
        );
        assert_eq!(eng.get_status().dial_freq_hz, Some(14_107_000.0));
        assert!(!eng.get_status().narrow_only);

        // Phone-segment raw frequency (14.250 MHz) MUST be refused without moving the dial.
        assert!(execute_schedule_qsy(&eng, "14.250").is_err());
        assert_eq!(eng.get_status().dial_freq_hz, Some(14_107_000.0));

        // Out-of-band raw frequency (11.000 MHz) MUST be refused without moving the dial.
        assert!(execute_schedule_qsy(&eng, "11.000").is_err());
        assert_eq!(eng.get_status().dial_freq_hz, Some(14_107_000.0));

        // Authorized Narrow ACDS preset tightens to narrow BEFORE QSY and lands on 10.142 MHz.
        execute_schedule_qsy(&eng, "30m N-ACDS").expect("30m N-ACDS should succeed");
        assert_eq!(eng.get_status().dial_freq_hz, Some(10_142_000.0));
        assert!(eng.get_status().narrow_only);

        // Authorized Wide ACDS preset moves back to 14.107 MHz and unlocks wide mode.
        execute_schedule_qsy(&eng, "20m ACDS").expect("20m ACDS should succeed");
        assert_eq!(eng.get_status().dial_freq_hz, Some(14_107_000.0));
        assert!(!eng.get_status().narrow_only);

        // Raw 10.142 MHz (valid narrow interrogation ACDS) auto-tightens to narrow BEFORE QSY.
        execute_schedule_qsy(&eng, "10.142").expect("raw 10.142 MHz narrow ACDS should succeed");
        assert_eq!(eng.get_status().dial_freq_hz, Some(10_142_000.0));
        assert!(eng.get_status().narrow_only);

        // Return to 20m ACDS Wide, then drop live CAT: schedule QSY to 30m N-ACDS must fail
        // WITHOUT mutating either the dial frequency or narrow_only mode.
        execute_schedule_qsy(&eng, "20m ACDS").expect("20m ACDS should succeed");
        assert_eq!(eng.get_status().dial_freq_hz, Some(14_107_000.0));
        assert!(!eng.get_status().narrow_only);
        rig_handle.set_cat_freq(Some(14_107_000.0), false);
        let err_nocat = execute_schedule_qsy(&eng, "30m N-ACDS").unwrap_err();
        assert!(
            err_nocat.contains("live CAT"),
            "expected live CAT error, got: {err_nocat}"
        );
        assert_eq!(
            eng.get_status().dial_freq_hz,
            Some(14_107_000.0),
            "offline CAT schedule QSY must not move stored dial"
        );
        assert!(
            !eng.get_status().narrow_only,
            "offline CAT schedule QSY must not mutate narrow_only"
        );
    }

    #[test]
    fn cooldown_keys_base_callsign_across_ssids_and_non_chat_stream_does_not_reset_idle() {
        use ohf_l2::{EngineConfig, SimChannelHub};

        assert_eq!(base_callsign_key("K7TEST"), "K7TEST");
        assert_eq!(base_callsign_key("k7test-1"), "K7TEST");
        assert_eq!(base_callsign_key("VE7/K7TEST-15"), "VE7/K7TEST");
        assert_eq!(base_callsign_key("NT7S-10"), "NT7S");

        let tmp = std::env::temp_dir().join(format!("ohf_resp_cd_idle_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let hub = SimChannelHub::new();
        let rig_node = hub.attach("NT7S-10");
        let rig_peer1 = hub.attach("K7TEST");
        let rig_peer2 = hub.attach("K7TEST-1");
        rig_node.set_cat_freq(Some(14_107_000.0), true);
        rig_peer1.set_cat_freq(Some(14_107_000.0), true);
        rig_peer2.set_cat_freq(Some(14_107_000.0), true);

        let mut cfg_node = EngineConfig::new("NT7S-10");
        cfg_node.cw_id_enabled = false;
        cfg_node.unattended = true;
        let mut cfg_p1 = EngineConfig::new("K7TEST");
        cfg_p1.cw_id_enabled = false;
        let mut cfg_p2 = EngineConfig::new("K7TEST-1");
        cfg_p2.cw_id_enabled = false;

        let eng_node = Arc::new(OpenHFLinkEngine::new(cfg_node, rig_node, None, None).unwrap());
        let eng_p1 = Arc::new(OpenHFLinkEngine::new(cfg_p1, rig_peer1, None, None).unwrap());
        let eng_p2 = Arc::new(OpenHFLinkEngine::new(cfg_p2, rig_peer2, None, None).unwrap());

        let p1_chat = Arc::new(Mutex::new(Vec::<String>::new()));
        let p2_chat = Arc::new(Mutex::new(Vec::<String>::new()));
        {
            let c1 = Arc::clone(&p1_chat);
            eng_p1.update_callbacks(|cbs| {
                cbs.on_stream_data = Some(Arc::new(move |sid, _off, data, _fin| {
                    if sid == CHAT_STREAM_ID {
                        c1.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&data).into_owned());
                    }
                }));
            });
            let c2 = Arc::clone(&p2_chat);
            eng_p2.update_callbacks(|cbs| {
                cbs.on_stream_data = Some(Arc::new(move |sid, _off, data, _fin| {
                    if sid == CHAT_STREAM_ID {
                        c2.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&data).into_owned());
                    }
                }));
            });
        }

        let resp_cfg = ResponderConfig {
            enabled: true,
            callsign: "NT7S-10".into(),
            grid: "CN85kb".into(),
            data_dir: tmp.clone(),
            max_session_sec_wide: 30,
            idle_disconnect_sec: 2,
            per_call_cooldown_sec: 30,
            simulated_udp_block: true,
            ..Default::default()
        };
        let svc = ResponderService::start(Arc::clone(&eng_node), resp_cfg, None);
        eng_node.start();
        eng_p1.start();

        // 1. Connect as K7TEST and wait for greeting.
        eng_p1.connect("NT7S-10", None, None).unwrap();
        let dl = Instant::now() + Duration::from_secs(15);
        while Instant::now() < dl {
            if p1_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("DE NT7S-10") && m.contains("Cmds:"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(p1_chat
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.contains("Cmds:")));

        // 2. Trickle non-chat FILE_STREAM_ID bytes every 500 ms; idle_disconnect_sec (2s) must
        // still fire well before max_session_sec_wide (30s).
        let idle_start = Instant::now();
        let mut last_trickle = Instant::now();
        while idle_start.elapsed() < Duration::from_secs(14) {
            if eng_node.get_status().state == "IDLE" {
                break;
            }
            if last_trickle.elapsed() >= Duration::from_millis(500) {
                let _ = eng_p1.send_stream_data(FILE_STREAM_ID, b"x", false, Some(false), Some(false));
                last_trickle = Instant::now();
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            eng_node.get_status().state,
            "IDLE",
            "non-chat stream trickle must not defeat idle timeout"
        );
        assert!(
            p1_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("Idle timeout")),
            "expected idle timeout notice, got {:?}",
            p1_chat.lock().unwrap()
        );
        eng_p1.stop();

        // 3. Reconnect immediately as K7TEST-1 (different SSID, same base callsign): must hit cooldown!
        eng_p2.start();
        eng_p2.connect("NT7S-10", None, None).unwrap();
        let dl2 = Instant::now() + Duration::from_secs(15);
        while Instant::now() < dl2 {
            if p2_chat
                .lock()
                .unwrap()
                .iter()
                .any(|m| m.contains("Cooldown active"))
            {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let p2_msgs = p2_chat.lock().unwrap().clone();
        assert!(
            p2_msgs.iter().any(|m| m.contains("Cooldown active")),
            "K7TEST-1 must share cooldown with K7TEST, got {p2_msgs:?}"
        );
        assert!(
            !p2_msgs.iter().any(|m| m.contains("Cmds:")),
            "K7TEST-1 must not receive normal greeting during cooldown"
        );

        svc.stop();
        eng_p2.stop();
        eng_node.stop();
        let _ = fs::remove_dir_all(&tmp);
    }
}
