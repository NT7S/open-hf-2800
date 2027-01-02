//! Shared UI-agnostic client state store & high-level operator controller (`ohf-app`).

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use chrono::{DateTime, Utc};
use ohf_proto::{
    state_flags, AudioDeviceInfo, BandplanProfile, CalibrateMode, CallingMode, ControlCmd,
    LinkStatus, ProfileEntry, ProfileRegistry, SerialPortInfo, ServerEvent, StreamId,
    TelemetryFrame,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::adif::{append_adif, QsoLogEntry};
use crate::client::OhfConnection;
use crate::coaching::CoachingMonitor;
use crate::config::{ClientConfig, DaemonMode};
use crate::profiles_sync::{
    default_profiles_dir, sync_verified_profiles_online, ProfileSyncState,
};
use crate::qsl::{render_qsl_for_state, QslRenderResult};
use crate::supervisor::{probe_local_devices, SupervisedDaemon};
use crate::updater::{
    apply_verified_update, check_latest_release, default_update_stage_root, detect_install_kind,
    download_and_verify_release_asset_for, ApplyUpdateResult, InstallKind, ReleaseInfo,
    UpdateCheckOutcome, UpdateState,
};
use crate::waterfall::{OhfdWaterfallStore, WaterfallStore};

pub const MAX_CHAT_HISTORY: usize = 500;
pub const MAX_QSO_FEED: usize = 300;
pub const MAX_TALKGROUP_HISTORY: usize = 300;
pub const MAX_BULLETIN_ITEMS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected {
        host: String,
        api_port: u16,
        telemetry_port: u16,
        managed: bool,
    },
    Error(String),
}

/// TNC bridge TCP ports actually bound by the currently running managed local daemon
/// (populated from `OHF_READY`, cleared on disconnect).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ActiveTncPorts {
    pub winlink_ctrl_port: Option<u16>,
    pub winlink_data_port: Option<u16>,
    pub kiss_port: Option<u16>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ChatTxStatus {
    /// Outgoing DGRAM_TX RPC is in flight; daemon has not assigned `seq` yet.
    Submitting { epoch: u64 },
    /// Outgoing DGRAM tracked on connection `epoch` by `seq`.
    Dgram {
        epoch: u64,
        seq: u16,
        state: String,
        reason: String,
        expires_in_sec: Option<f64>,
    },
    /// Outgoing reliable ARQ Stream #1 message tracked against `stream_tx_acked["1"]`.
    Stream {
        epoch: u64,
        end_offset: u64,
        state: String,
        reason: String,
    },
    /// Latched terminal state (`sent`, `expired`, `canceled`, `failed`) — immune to history eviction and restarts.
    Terminal {
        seq: Option<u16>,
        state: String,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub id: u64,
    pub utc: DateTime<Utc>,
    pub from: String,
    pub text: String,
    pub is_local: bool,
    pub is_system: bool,
    /// Datagram sequence number of a locally sent message, if applicable.
    pub tx_seq: Option<u16>,
    /// Live / latched transmission status for local messages.
    pub tx_status: Option<ChatTxStatus>,
    /// Source callsign of an incoming CQ / datagram that the operator can click to Connect.
    pub reply_callsign: Option<String>,
    /// Audio carrier frequency (Hz) where the incoming CQ / datagram was received.
    pub reply_carrier_hz: Option<f32>,
    /// RF frequency (Hz, dial + audio carrier) on which this TX or RX message occurred (`None` if unknown or system message).
    pub rf_freq_hz: Option<f64>,
}

impl ChatMessage {
    /// Returns `(state, reason, expires_in_sec, hover_text)` for rendering a TX status badge.
    pub fn tx_badge(&self, ls: Option<&LinkStatus>) -> Option<(String, String, Option<f64>, String)> {
        if let Some(st) = &self.tx_status {
            return Some(match st {
                ChatTxStatus::Submitting { .. } => (
                    "queued".into(),
                    String::new(),
                    None,
                    "submitting to modem...".into(),
                ),
                ChatTxStatus::Dgram {
                    seq,
                    state,
                    reason,
                    expires_in_sec,
                    ..
                } => {
                    let hover = if reason.is_empty() {
                        format!("seq={seq}")
                    } else {
                        format!("seq={seq} — {reason}")
                    };
                    (state.clone(), reason.clone(), *expires_in_sec, hover)
                }
                ChatTxStatus::Stream {
                    end_offset,
                    state,
                    reason,
                    ..
                } => {
                    let hover = if reason.is_empty() {
                        format!("stream #1 byte={end_offset}")
                    } else {
                        format!("stream #1 byte={end_offset} — {reason}")
                    };
                    (state.clone(), reason.clone(), None, hover)
                }
                ChatTxStatus::Terminal { seq, state, reason } => {
                    let base = seq
                        .map(|s| format!("seq={s}"))
                        .unwrap_or_else(|| "stream #1".into());
                    let hover = if reason.is_empty() {
                        base
                    } else {
                        format!("{base} — {reason}")
                    };
                    (state.clone(), reason.clone(), None, hover)
                }
            });
        }
        let seq = self.tx_seq?;
        let (state, reason, left) = dgram_state_from_link_status(ls, seq);
        let hover = if reason.is_empty() {
            format!("seq={seq}")
        } else {
            format!("seq={seq} — {reason}")
        };
        Some((state, reason, left, hover))
    }
}

pub fn dgram_state_from_link_status(ls: Option<&LinkStatus>, seq: u16) -> (String, String, Option<f64>) {
    let Some(ls) = ls else {
        return ("queued".into(), String::new(), None);
    };
    if let Some(p) = ls.tx_pending.iter().find(|p| p.seq == seq && p.kind.starts_with("DGRAM")) {
        return (p.state.clone(), p.reason.clone(), p.expires_in_sec);
    }
    if let Some(h) = ls.tx_history.iter().rev().find(|h| h.seq == seq && h.kind.starts_with("DGRAM")) {
        return (h.state.clone(), h.reason.clone(), None);
    }
    ("queued".into(), String::new(), None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferDir {
    Outgoing,
    Incoming,
}

#[derive(Debug, Clone)]
pub struct FileTransferItem {
    pub id: u64,
    pub dir: TransferDir,
    pub name: String,
    pub peer: String,
    pub size: u64,
    pub bytes_done: u64,
    pub sha256: String,
    pub sha_ok: Option<bool>,
    pub path: Option<String>,
    pub done: bool,
    pub error: Option<String>,
    /// UTC timestamp when this file transfer started (or was queued).
    pub started_utc: DateTime<Utc>,
    /// UTC timestamp when this file transfer reached a terminal state (complete, error, or abort).
    pub completed_utc: Option<DateTime<Utc>>,
}

/// Compact human-readable age/duration string: `0s`..`59s`, `1m`..`59m`,
/// `1h` / `1h 15m`, `1d` / `1d 3h`. Negative deltas (clock skew) clamp to `0s`.
pub fn format_compact_age_secs(secs: i64) -> String {
    let s = secs.max(0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3_600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let h = s / 3_600;
        let m = (s % 3_600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h {m}m")
        }
    } else {
        let d = s / 86_400;
        let h = (s % 86_400) / 3_600;
        if h == 0 {
            format!("{d}d")
        } else {
            format!("{d}d {h}h")
        }
    }
}

fn format_exact_duration_secs(secs: i64) -> String {
    let s = secs.max(0) as u64;
    if s < 60 {
        format!("{s}s")
    } else if s < 3_600 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{}h {:02}m {:02}s", s / 3_600, (s % 3_600) / 60, s % 60)
    }
}

impl FileTransferItem {
    /// Reference UTC timestamp for display: completion time once finished, else start time.
    pub fn display_utc(&self) -> DateTime<Utc> {
        if self.done {
            self.completed_utc.unwrap_or(self.started_utc)
        } else {
            self.started_utc
        }
    }

    /// Compact UTC timestamp + relative age for file cards:
    /// - Completed (same UTC day): `"17:28:04 UTC · 4m ago"`
    /// - Completed (different UTC day): `"12-26 23:45 UTC · 18h 12m ago"`
    /// - In progress: `"Started 17:29:10 UTC · 42s"`
    pub fn format_timestamp_and_age(&self, now_utc: DateTime<Utc>) -> String {
        let ts = self.display_utc();
        let age = format_compact_age_secs((now_utc - ts).num_seconds());
        let ts_str = if ts.date_naive() == now_utc.date_naive() {
            ts.format("%H:%M:%S UTC").to_string()
        } else {
            ts.format("%m-%d %H:%M UTC").to_string()
        };
        if self.done {
            format!("{ts_str} · {age} ago")
        } else {
            format!("Started {ts_str} · {age}")
        }
    }

    /// Detailed multi-line hover text with full UTC/local timestamps, duration, and peer.
    pub fn format_timestamp_tooltip(&self, now_utc: DateTime<Utc>) -> String {
        let ts = self.display_utc();
        let age = format_compact_age_secs((now_utc - ts).num_seconds());
        let local = ts.with_timezone(&chrono::Local);
        let (done_verb, peer_prep) = match self.dir {
            TransferDir::Incoming => ("Received", "From"),
            TransferDir::Outgoing => ("Sent", "To"),
        };
        let mut lines = Vec::with_capacity(4);
        if self.done {
            let verb = if self.error.is_some() { "Ended" } else { done_verb };
            lines.push(format!(
                "{verb}: {} ({age} ago)",
                ts.format("%Y-%m-%d %H:%M:%S UTC")
            ));
            lines.push(format!("Local: {}", local.format("%Y-%m-%d %H:%M:%S %:z")));
            if let Some(done_ts) = self.completed_utc {
                let dur_s = (done_ts - self.started_utc).num_seconds();
                if dur_s >= 0 {
                    lines.push(format!("Duration: {}", format_exact_duration_secs(dur_s)));
                }
            }
        } else {
            lines.push(format!(
                "Started: {} ({age} elapsed)",
                ts.format("%Y-%m-%d %H:%M:%S UTC")
            ));
            lines.push(format!("Local: {}", local.format("%Y-%m-%d %H:%M:%S %:z")));
        }
        if !self.peer.is_empty() {
            lines.push(format!("{peer_prep}: {}", self.peer));
        }
        lines.join("\n")
    }
}

#[derive(Debug, Clone)]
pub struct TalkgroupMessage {
    pub ts: DateTime<Utc>,
    pub group: String,
    pub orig: String,
    pub via: Option<String>,
    pub hop: u8,
    pub seq: u16,
    pub gear: String,
    pub snr_db: Option<f32>,
    pub outgoing: bool,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct BulletinItem {
    pub bid: u16,
    pub orig: String,
    pub dst: String,
    pub title: String,
    pub outgoing: bool,
    pub phase: String,
    pub total_blocks: u16,
    pub received_blocks: u16,
    pub missing_blocks: Vec<u16>,
    pub want_header: bool,
    pub total_bytes: u32,
    pub sha256_hex: Option<String>,
    pub sha_ok: Option<bool>,
    pub saved_path: Option<String>,
    pub preview_text: Option<String>,
    pub pending_fill_requesters: Vec<String>,
    pub pending_fill_blocks: Vec<u16>,
    pub snr_db: Option<f32>,
    pub error: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// An outgoing coordinated QSY that needs the operator's explicit confirmation (cross-band
/// without `auto_bands`, or a bandplan advisory). The GUI shows a confirm dialog; the TUI asks
/// for `/qsy-peer … --confirm`.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingQsyConfirm {
    pub freq_hz: f64,
    pub fallback_sec: Option<u16>,
    pub narrow: Option<bool>,
    pub reason: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PendingQsyPrompt {
    pub qid: u16,
    pub peer: String,
    pub from_hz: f64,
    pub to_hz: f64,
    pub from_band: Option<String>,
    pub to_band: Option<String>,
    pub is_cross_band: bool,
    pub narrow: bool,
    pub fallback_sec: u16,
    pub advisory: Option<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HeardEntry {
    pub callsign: String,
    pub last_seen: DateTime<Utc>,
    pub snr_db: f32,
    pub evm_db: f32,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub gear: String,
    pub grid: String,
    pub caps: Vec<String>,
    pub last_kind: String,
    pub rx_count: u32,
}

#[derive(Debug, Clone)]
pub struct QsoFeedItem {
    pub utc: DateTime<Utc>,
    pub src: String,
    pub dst: String,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub gear: String,
    pub snr_db: Option<f32>,
    pub text: String,
    pub addressed_to_us: bool,
}

/// Format an RF frequency in Hz as a compact MHz string (e.g. `"14.1465 MHz"`), returning `None`
/// when unknown, non-finite, or below 100 kHz.
pub fn format_rf_freq_mhz(rf_freq_hz: Option<f64>) -> Option<String> {
    let hz = rf_freq_hz?;
    if !hz.is_finite() || hz < 100_000.0 {
        return None;
    }
    Some(format!("{:.4} MHz", hz / 1e6))
}

/// Expand the editable Rapid QSO CQ template (`{CALL}`, `{GRID}`, case-insensitive) into clean
/// over-the-air text. Blank templates fall back to `DEFAULT_RAPID_QSO_CQ` (`"CQ DE {CALL} {GRID}"`).
pub fn format_rapid_qso_cq(template: &str, callsign: &str, grid: &str) -> String {
    let tmpl = if template.trim().is_empty() {
        crate::config::DEFAULT_RAPID_QSO_CQ
    } else {
        template.trim()
    };
    let call = callsign.trim().to_ascii_uppercase();
    let grid_raw = grid.trim();
    let grid_clean: String = if grid_raw.len() >= 4
        && grid_raw.as_bytes()[0].is_ascii_alphabetic()
        && grid_raw.as_bytes()[1].is_ascii_alphabetic()
        && grid_raw.as_bytes()[2].is_ascii_digit()
        && grid_raw.as_bytes()[3].is_ascii_digit()
    {
        let mut s = String::with_capacity(grid_raw.len());
        for (i, ch) in grid_raw.chars().enumerate() {
            if i < 2 {
                s.push(ch.to_ascii_uppercase());
            } else if i < 6 && ch.is_ascii_alphabetic() {
                s.push(ch.to_ascii_lowercase());
            } else {
                s.push(ch);
            }
        }
        s
    } else {
        grid_raw.to_owned()
    };
    let with_call = replace_placeholder_ci(tmpl, "{CALL}", &call);
    let expanded = replace_placeholder_ci(&with_call, "{GRID}", &grid_clean);
    expanded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Keep a frontend's editable CQ text in step with the expanded `rapid_qso_cq` template.
///
/// `expanded` is the current [`format_rapid_qso_cq`] result and `last_auto` the last value this
/// function placed in `cq_input`. When the expansion changes (new callsign / grid after the
/// First-Run Wizard, an edited template), `cq_input` follows it unless the operator typed their
/// own text into it.
pub fn sync_auto_cq_text(cq_input: &mut String, last_auto: &mut String, expanded: String) {
    if expanded != *last_auto {
        if cq_input.trim().is_empty() || *cq_input == *last_auto {
            *cq_input = expanded.clone();
        }
        *last_auto = expanded;
    }
}

/// Replace every ASCII-case-insensitive occurrence of `placeholder` (e.g. `{Call}`) in `text`.
fn replace_placeholder_ci(text: &str, placeholder: &str, value: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.char_indices().map(|(i, _)| i).find(|&i| {
        rest.as_bytes()
            .get(i..i + placeholder.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(placeholder.as_bytes()))
    }) {
        out.push_str(&rest[..pos]);
        out.push_str(value);
        rest = &rest[pos + placeholder.len()..];
    }
    out.push_str(rest);
    out
}

/// Live state for periodic Auto-CQ calling with an operator safety timeout.
#[derive(Debug, Clone, Default)]
pub struct AutoCqStatus {
    pub active: bool,
    pub message: String,
    pub gear: String,
    pub carrier_hz: f32,
    pub stream_id: u8,
    pub interval_sec: u32,
    pub timeout_min: u32,
    pub stop_on_reply: bool,
    pub started_at: Option<Instant>,
    pub expires_at: Option<Instant>,
    pub next_tx_at: Option<Instant>,
    pub sent_count: u32,
    pub deferred_busy: bool,
    pub last_stop_reason: Option<String>,
    /// True when started from Field / Rapid QSO mode (sends CBOR `QsoMessage` CQs via `send_fast_qso_cq`).
    pub field_fast_qso: bool,
}

impl AutoCqStatus {
    pub fn remaining_timeout_sec(&self) -> u64 {
        self.expires_at
            .map(|e| e.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    pub fn remaining_next_tx_sec(&self) -> u64 {
        self.next_tx_at
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs())
            .unwrap_or(0)
    }

    pub fn stop(&mut self, reason: impl Into<String>) {
        self.active = false;
        self.deferred_busy = false;
        self.expires_at = None;
        self.next_tx_at = None;
        self.last_stop_reason = Some(reason.into());
    }
}

/// Notice to show instead of sending `OHFD_TX` when the operator set a non-zero OHFD drive backoff
/// but the connected daemon's status does not advertise support for it (PR #100 review).
///
/// When connected (`is_connected == true`) but `ls` has not arrived yet, fails closed for non-zero
/// backoff so a fast send right after connect/reconnect cannot bypass the check against an older
/// remote daemon. When offline (`is_connected == false`), returns `None` so `send_cmd_async`
/// reports the normal offline notice.
pub(crate) fn ohfd_backoff_unsupported_notice(
    ls: Option<&LinkStatus>,
    is_connected: bool,
    backoff_db: f32,
) -> Option<String> {
    if backoff_db <= 0.0 {
        return None;
    }
    let drive_s = ohf_proto::format_ohfd_drive_db(backoff_db);
    let Some(ls) = ls else {
        if is_connected {
            return Some(format!(
                "OHFD TX not sent yet: waiting for daemon status before applying {drive_s} OHFD Drive. Try again in a moment."
            ));
        }
        return None;
    };
    if ls.ohfd_tx_backoff_supported {
        return None;
    }
    Some(format!(
        "OHFD TX not sent: this daemon is too old to apply the {drive_s} OHFD Drive and \
         would transmit at full drive. Upgrade the daemon, or set OHFD Drive to 0 dB and lower \
         your rig's power by hand."
    ))
}

/// Whether a daemon `OHFD_TX` rejection is transient (defer and retry) vs fatal (stop repeat).
pub(crate) fn is_transient_ohfd_repeat_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    if low.contains("unattended")
        || low.contains("tx hold")
        || low.contains("link session")
        || low.contains("stopping")
        || low.contains("backoff")
        || low.contains("bandplan")
        || low.contains("subband")
        || low.contains("not authorized")
        || low.contains("prohibited")
    {
        return false;
    }
    low.contains("busy")
        || low.contains("already active")
        || low.contains("dial frequency")
        || low.contains("rigctld")
        || low.contains("flrig")
}

/// Auto-CQ hold after a QSY (CAT settle, mode switch, AGC recovery).
const QSY_AUTO_CQ_SETTLE: Duration = Duration::from_millis(2500);

/// Minimum guard between consecutive Auto-CQ transmissions (prevents rapid stop/start or
/// double-click back-to-back CQ bursts).
const AUTO_CQ_MIN_REFIRE_GUARD: Duration = Duration::from_secs(5);

/// Bounded pseudo-random jitter for Auto-CQ repeat intervals so two stations calling CQ at the
/// same configured interval (e.g., 30 s) never phase-lock on top of each other.
///
/// Applies `±min(5 s, interval / 6)` around `interval_sec`, clamped to at least 15 s.
pub(crate) fn auto_cq_jittered_interval(interval_sec: u32, seed: u64) -> Duration {
    let base_ms = (interval_sec.clamp(15, 600) as u64) * 1000;
    let max_jitter_ms = (base_ms / 6).min(5_000);
    let lo_ms = base_ms.saturating_sub(max_jitter_ms).max(15_000);
    let hi_ms = base_ms + max_jitter_ms;
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    let span = (hi_ms - lo_ms) + 1;
    Duration::from_millis(lo_ms + (z % span))
}

/// Bounded pseudo-random jitter (`1.5..=3.5 s`) when Auto-CQ defers for BUSY/RX so two stations
/// waiting for the same channel-clear do not key together on a fixed 2.0 s boundary.
pub(crate) fn auto_cq_busy_defer_delay(seed: u64) -> Duration {
    let mut z = seed.wrapping_add(0xD1B5_4A32_D192_ED03);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    Duration::from_millis(1_500 + (z % 2_001))
}

fn auto_cq_entropy_seed(callsign: &str, sent_count: u32) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in callsign.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    h ^ nanos.rotate_left(17) ^ ((sent_count as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// Push an active Auto-CQ's next transmission out to at least `settle` from now.
fn defer_auto_cq_locked(st: &mut AppState, settle: Duration) {
    if st.auto_cq.active {
        let hold_until = Instant::now() + settle;
        if st.auto_cq.next_tx_at.is_none_or(|t| t < hold_until) {
            st.auto_cq.next_tx_at = Some(hold_until);
        }
    }
    crate::ohfd_seq::defer_ohfd_repeat_for_qsy(&mut st.ohfd_repeat, settle);
}

/// Send `SET_FREQ`, apply the daemon's reply (dial, manual fallback, notice), and return
/// `Some((reported_freq_hz, source))` when `ok` is true. Notice `reported_freq_hz` preserves
/// `None` if the daemon omitted `freq_hz`, so callers verifying CAT QSY can detect missing or
/// mismatched readbacks instead of assuming the requested frequency landed.
fn send_set_freq_and_apply_detail(
    c: &OhfConnection,
    st_c: &Mutex<AppState>,
    freq_hz: f64,
) -> Option<(Option<f64>, String)> {
    let reply = c.send_cmd(&ControlCmd::SetFreq {
        freq_hz: Some(freq_hz),
    });
    let Ok(mut s) = st_c.lock() else {
        return None;
    };
    match reply {
        Ok(resp) if resp.ok => {
            let reported = resp.extra.get("freq_hz").and_then(|v| v.as_f64());
            let actual = reported.unwrap_or(freq_hz);
            let source = resp
                .extra
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("manual")
                .to_owned();
            if source != "cat" {
                s.config.manual_freq_hz = actual;
            }
            if let Some(ls) = &mut s.link_status {
                ls.dial_freq_hz = Some(actual);
            }
            s.set_last_notice(if source == "cat" {
                format!("QSY via CAT -> {:.4} MHz", actual / 1e6)
            } else {
                format!("Dial frequency set to {:.4} MHz (manual)", actual / 1e6)
            });
            Some((reported, source))
        }
        Ok(resp) => {
            s.set_last_notice(
                resp.error
                    .unwrap_or_else(|| "Daemon refused QSY request".into()),
            );
            None
        }
        Err(e) => {
            s.set_last_notice(format!("QSY failed: {e}"));
            None
        }
    }
}

/// Send `SET_FREQ` and apply the daemon's reply (dial, manual fallback, notice). Returns whether
/// the QSY succeeded. Shared by `set_freq_hz` and `select_calling_preset`.
fn send_set_freq_and_apply(c: &OhfConnection, st_c: &Mutex<AppState>, freq_hz: f64) -> bool {
    send_set_freq_and_apply_detail(c, st_c, freq_hz).is_some()
}

/// Send `SET_NARROW_ONLY` and apply the daemon's reply to `link_status`. Returns whether the
/// daemon accepted it (the caller restores its optimistic state otherwise).
fn send_narrow_only_and_apply(c: &OhfConnection, st_c: &Mutex<AppState>, enabled: bool) -> bool {
    let reply = c.send_cmd(&ControlCmd::SetNarrowOnly { enabled });
    let Ok(mut s) = st_c.lock() else {
        return false;
    };
    match reply {
        Ok(resp) if resp.ok => {
            if let (Some(ls), Some(actual)) = (
                s.link_status.as_mut(),
                resp.extra.get("narrow_only").and_then(|v| v.as_bool()),
            ) {
                ls.narrow_only = actual;
            }
            true
        }
        Ok(resp) => {
            s.set_last_notice(
                resp.error
                    .unwrap_or_else(|| "Modem refused narrow/wide mode change".into()),
            );
            false
        }
        Err(e) => {
            s.set_last_notice(format!("Narrow/wide switch failed: {e}"));
            false
        }
    }
}

/// Complete client UI snapshot shared by `ohf-gui` and `ohf-tui`.
/// Split a station callsign such as `NT7S-7` into `("NT7S", 7)` for `OHFD_TX`, whose frame
/// carries the SSID natively. Anything that is not `BASE-<0..=15>` is returned unchanged with
/// SSID 0 (the daemon then validates it).
pub fn split_callsign_ssid(call: &str) -> (String, u8) {
    let c = call.trim().to_ascii_uppercase();
    if let Some((base, ssid)) = c.rsplit_once('-') {
        if let Ok(n) = ssid.parse::<u8>() {
            if n <= 15 && !base.is_empty() {
                return (base.to_owned(), n);
            }
        }
    }
    (c, 0)
}

/// One decoded Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` frame displayed by both GUI and TUI.
#[derive(Debug, Clone, PartialEq)]
pub struct OhfdRxRecord {
    pub ts_utc: String,
    pub tier: String,
    pub full_callsign: String,
    pub grid: Option<String>,
    pub power_dbm: Option<i8>,
    pub seq: u8,
    pub schema: u8,
    pub payload: serde_json::Value,
    pub carrier_hz: f32,
    pub rf_freq_hz: Option<f64>,
    pub snr_2500_db: f32,
    pub drift_hz_per_min: f32,
    pub decoder_stage: String,
    pub raw_hex: String,
}

/// Human-readable one-line summary of an OHFD payload (`schema` + JSON object), shared by
/// both `OhfdRxRecord` (Heard list) and `OhfdTxRecord` (Transmissions Sent list).
pub fn format_ohfd_payload_summary(schema: u8, payload: &serde_json::Value) -> String {
    let p = payload;
    match p.get("kind").and_then(serde_json::Value::as_str) {
        Some("beacon") => {
            let tag = p.get("tag").and_then(serde_json::Value::as_str).unwrap_or("");
            if tag.is_empty() {
                "BEACON".to_owned()
            } else {
                format!("BEACON tag={tag}")
            }
        }
        Some("short_text") => {
            let txt = p.get("text").and_then(serde_json::Value::as_str).unwrap_or("");
            format!("TXT: {txt}")
        }
        Some("balloon") => {
            let alt = p
                .get("altitude_m")
                .and_then(serde_json::Value::as_u64)
                .map(|v| format!("{v}m"))
                .unwrap_or_else(|| "?".into());
            let tc = p
                .get("temp_c")
                .and_then(serde_json::Value::as_i64)
                .map(|v| format!("{v}C"))
                .unwrap_or_else(|| "?".into());
            let mv = p
                .get("voltage_mv")
                .and_then(serde_json::Value::as_u64)
                .map(|v| format!("{:.2}V", v as f64 / 1000.0))
                .unwrap_or_else(|| "?".into());
            format!("BLN {alt} {tc} {mv}")
        }
        Some("weather") => {
            let tc = p
                .get("temp_c")
                .and_then(serde_json::Value::as_f64)
                .map(|v| format!("{v:.1}C"))
                .unwrap_or_else(|| "?".into());
            let hp = p
                .get("pressure_hpa")
                .and_then(serde_json::Value::as_u64)
                .map(|v| format!("{v}hPa"))
                .unwrap_or_else(|| "?".into());
            let rh = p
                .get("humidity_pct")
                .and_then(serde_json::Value::as_u64)
                .map(|v| format!("{v}%"))
                .unwrap_or_else(|| "?".into());
            format!("WX {tc} {hp} {rh}")
        }
        Some("aprs_telemetry") => format!(
            "APRS T# {}",
            p.get("ch")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".into())
        ),
        Some("self_spot") => {
            let freq = p
                .get("freq_hz")
                .and_then(serde_json::Value::as_u64)
                .map(|f| format!("{:.4}MHz", f as f64 / 1e6))
                .unwrap_or_else(|| "QRT".into());
            let mode = p
                .get("mode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?");
            let act = p
                .get("activity")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if act.is_empty() {
                format!("SPOT {freq} {mode}")
            } else {
                format!("SPOT {freq} {mode} {act}")
            }
        }
        Some("extended_call") => format!(
            "EXT {}",
            p.get("call_suffix")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        ),
        Some("precision_pos") => {
            let st = p
                .get("check_in_status_label")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("NONE");
            let la = p.get("lat_sub7").and_then(serde_json::Value::as_u64).unwrap_or(0);
            let lo = p.get("lon_sub7").and_then(serde_json::Value::as_u64).unwrap_or(0);
            if st == "NONE" {
                format!("POS {la}/{lo}")
            } else {
                format!("CHK {st} ({la}/{lo})")
            }
        }
        Some("page_ack") => format!(
            "PAGE {} {}",
            p.get("target_call").and_then(serde_json::Value::as_str).unwrap_or("?"),
            p.get("reason_label").and_then(serde_json::Value::as_str).unwrap_or("?")
        ),
        Some("emcomm_sitrep") => format!(
            "EMCOMM sev={} needs=0x{:X}",
            p.get("severity").and_then(serde_json::Value::as_u64).unwrap_or(0),
            p.get("needs_mask").and_then(serde_json::Value::as_u64).unwrap_or(0)
        ),
        Some("control_reserved") => format!(
            "CTRL 7.{} RSVD",
            p.get("sub_id").and_then(serde_json::Value::as_u64).unwrap_or(0)
        ),
        Some("raw") => format!(
            "RAW {}",
            p.get("bits35_hex")
                .or_else(|| p.get("bits38_hex"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
        ),
        _ => format!("S{schema}"),
    }
}

/// Outgoing Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) transmission entry shown in the
/// Deep-SNR tab's Transmissions Sent list.
#[derive(Debug, Clone, PartialEq)]
pub struct OhfdTxRecord {
    /// Connection epoch (`AppState::conn_epoch`) that produced this entry (`0` for demo/offline),
    /// scoping `tx_id` matching so a daemon restart resetting `next_tx_id = 1` never collides with
    /// an earlier session's records.
    pub conn_epoch: u64,
    /// Daemon-assigned monotonic TX ID (`0` for locally recorded rejections or legacy daemons).
    pub tx_id: u64,
    /// `"sending"`, `"sent"`, `"aborted"`, or `"failed"`.
    pub state: String,
    /// UTC start timestamp (`YYYY-MM-DDTHH:MM:SSZ`).
    pub ts_utc: String,
    /// UTC completion timestamp (`YYYY-MM-DDTHH:MM:SSZ`) when finished.
    pub completed_utc: Option<String>,
    pub tier: String,
    pub full_callsign: String,
    pub grid: Option<String>,
    pub power_dbm: Option<i8>,
    pub tx_backoff_db: f32,
    pub seq: u8,
    pub schema: u8,
    pub payload: serde_json::Value,
    pub tone0_hz: f32,
    pub dial_freq_hz: Option<f64>,
    pub rf_freq_hz: Option<f64>,
    pub duration_sec: f32,
    pub reason: Option<String>,
    /// Trigger source (`"Single"`, `"Repeat"`, `"Hop"`), or `None` if initiated externally.
    pub source: Option<String>,
}

impl OhfdTxRecord {
    pub fn payload_summary(&self) -> String {
        format_ohfd_payload_summary(self.schema, &self.payload)
    }

    pub fn band_label(&self) -> String {
        let Some(hz) = self.dial_freq_hz.or(self.rf_freq_hz).filter(|f| f.is_finite() && *f > 0.0)
        else {
            return "--".to_owned();
        };
        let b = crate::adif::freq_to_band(hz);
        if !b.is_empty() {
            b.to_owned()
        } else {
            format!("{:.3}M", hz / 1e6)
        }
    }
}

impl OhfdRxRecord {
    pub fn short_summary(&self) -> String {
        let grid = self.grid.as_deref().unwrap_or("NO_FIX");
        let pwr = self
            .power_dbm
            .map(|p| format!("{p:+}dBm"))
            .unwrap_or_else(|| "N/A".to_owned());
        format!(
            "{} {:<10} {} {} {:+.1}dB ({})",
            self.tier, self.full_callsign, grid, pwr, self.snr_2500_db, self.decoder_stage
        )
    }

    pub fn payload_summary(&self) -> String {
        format_ohfd_payload_summary(self.schema, &self.payload)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CachedDgramAck {
    pub epoch: u64,
    pub seq: u16,
    pub src: String,
    pub ok: bool,
    pub snr_db: Option<f32>,
    pub evm_db: Option<f32>,
    pub rec_gear: Option<String>,
}

/// Bounded ring of recent `DGRAM_ACK` events so an early `DGRAM_ACK` arriving before
/// `DGRAM_TX`'s TCP reply returns is never dropped.
pub(crate) type RecentDgramAcks = VecDeque<CachedDgramAck>;

pub struct AppState {
    pub profile_name: Option<String>,
    /// Folder-local portable directory when running in portable mode (Issue #111).
    pub portable_dir: Option<PathBuf>,
    pub config: ClientConfig,
    pub conn_state: ConnectionState,
    /// True while a daemon start/connect or stop/disconnect transition is actively running.
    pub lifecycle_busy: bool,
    pub link_status: Option<LinkStatus>,
    pub waterfall: WaterfallStore,
    pub chat: VecDeque<ChatMessage>,
    pub chat_rx_utf8_buf: Vec<u8>,
    pub transfers: Vec<FileTransferItem>,
    pub heard: BTreeMap<String, HeardEntry>,
    pub qso_feed: VecDeque<QsoFeedItem>,
    pub qso_log: Vec<QsoLogEntry>,
    pub talkgroup_feed: VecDeque<TalkgroupMessage>,
    pub bulletins: Vec<BulletinItem>,
    pub pending_qsy: Option<PendingQsyPrompt>,
    pub pending_qsy_confirm: Option<PendingQsyConfirm>,
    pub active_slot_hz: f32,
    pub audio_inputs: Vec<AudioDeviceInfo>,
    pub audio_outputs: Vec<AudioDeviceInfo>,
    pub serial_ports: Vec<SerialPortInfo>,
    pub devices_probing: bool,
    pub device_probe_error: Option<String>,
    /// Latest async notice for the status bar. Write it only through [`Self::set_last_notice`]
    /// so `last_notice_seq` advances and frontends with their own banner (ohf-tui) show it.
    pub last_notice: Option<String>,
    /// Monotonic counter bumped whenever an asynchronous daemon/controller notice is recorded via
    /// [`Self::set_last_notice`], so frontends with their own local status banner (like `ohf-tui`)
    /// can let newer daemon errors supersede an older local command banner.
    pub last_notice_seq: u64,
    pub winlink_connected: bool,
    pub winlink_buffer_bytes: u64,
    /// Bound Winlink/KISS ports reported by the currently running managed daemon (`None` when
    /// offline or attached to a remote daemon). Keeps live status & Pat snippets truthful when
    /// the operator edits ports before restarting the modem (PR #107 review).
    pub active_tnc_ports: Option<ActiveTncPorts>,
    /// Snapshot of `ClientConfig` used when the currently running managed daemon was launched.
    /// Used by GUI & TUI Setup tabs to highlight when restart-only settings have pending edits.
    pub launched_config: Option<ClientConfig>,
    pub auto_cq: AutoCqStatus,
    /// Monotonic timestamp of the most recent Auto-CQ send (persists across stop/restart so a
    /// quick restart or double-click cannot fire two CQs back-to-back).
    pub(crate) last_auto_cq_tx_at: Option<Instant>,
    pub ohfd_repeat: crate::ohfd_seq::OhfdRepeatStatus,
    pub ohfd_hop: crate::ohfd_hop::OhfdHopStatus,
    pub pota_qso: crate::pota_qso::PotaQsoState,
    /// Auto-logged ADIF entries queued by `apply_event` so `on_event` flushes them to disk outside the mutex.
    pub(crate) pending_auto_logs: Vec<QsoLogEntry>,
    /// Auto-logged ADIF entries currently being flushed to disk outside `AppState` mutex.
    pub(crate) flushing_auto_logs: Vec<QsoLogEntry>,
    /// Tombstones recorded by `undo_last_auto_qso` for entries currently in `flushing_auto_logs`
    /// so an in-flight flush either skips disk write or immediately removes what it just wrote.
    pub(crate) tombstoned_auto_logs: Vec<QsoLogEntry>,
    /// Bounded ring of recent `DGRAM_ACK` events so an early `DGRAM_ACK` arriving before
    /// `DGRAM_TX`'s TCP reply returns is never dropped.
    pub(crate) recent_dgram_acks: RecentDgramAcks,
    /// Set by `apply_event` when a stop path (e.g. VFO spin / link active) stops `ohfd_hop`
    /// so `AppController` bumps `ohfd_hop_gen` and aborts any active hop TX.
    pub(crate) pending_ohfd_hop_gen_bump: bool,
    pub(crate) pending_ohfd_hop_abort: bool,
    /// Shared monotonic Auto-CQ generation counter (also held by `AppController`) so any
    /// `apply_event` stop-on-reply or link-active transition immediately invalidates in-flight
    /// worker ticks before they can transmit.
    pub(crate) auto_cq_gen: Arc<AtomicU64>,
    pub update_state: UpdateState,
    pub update_restart_requested: bool,
    pub gpu_adapter_info: Option<String>,
    pub gpu_is_software: bool,
    pub conn_epoch: u64,
    pub coaching: CoachingMonitor,
    pub bandplan_registry: ProfileRegistry,
    pub profile_sync_state: ProfileSyncState,
    pub ohfd_rx_log: VecDeque<OhfdRxRecord>,
    pub ohfd_tx_log: VecDeque<OhfdTxRecord>,
    pub ohfd_waterfall: OhfdWaterfallStore,
    pub solar_indices: crate::advisor::SolarIndices,
    pub solar_fetching: bool,
    pub solar_last_error: Option<String>,
    solar_gen: u64,
    pub band_advisor_report: Option<crate::advisor::BandAdvisorReport>,
    pub band_advisor_error: Option<String>,
    last_applied_tx_gain_band: Option<String>,
    pending_band_tx_gain: Option<(String, f32)>,
    /// Recent `DaemonAlert` and `LinkStatus` audio alert codes (`rx_audio_stall`,
    /// `rx_audio_silent`, `tx_audio_error`) tracked separately for two-way 5 s deduplication so
    /// neither arrival order (`DaemonAlert -> LinkStatus` or `LinkStatus -> DaemonAlert`) prints
    /// duplicate notice/chat lines while consecutive genuine `DaemonAlert`s are never suppressed.
    recent_daemon_audio_alerts: BTreeMap<String, Instant>,
    recent_link_audio_alerts: BTreeMap<String, Instant>,
    next_transfer_id: u64,
    next_chat_id: u64,
    stream1_queued_bytes: u64,
    /// Outgoing Stream #2 file bytes pushed into `self.transfers` whose `ControlCmd::StreamData`
    /// RPC has not yet been accepted by the daemon (#133).
    stream2_unsubmitted_bytes: u64,
    /// Monotonic Stream #2 queue generation bumped on every disconnect, `CONNECTING`, outgoing
    /// `STREAM_ABORT`, or modem socket drop so held worker jobs can never submit stale file bytes
    /// after an abort or to the next peer on the same socket (#136).
    stream2_gen: u64,
    /// Map from daemon-assigned `transfer_id` (returned by `STREAM_DATA` / `STREAM_TX_DONE`)
    /// to local `FileTransferItem.id` (#136).
    stream2_daemon_tids: BTreeMap<u64, u64>,
}

enum Stream2RpcJob {
    SendFile {
        conn_epoch: u64,
        stream2_gen: u64,
        transfer_id: u64,
        wire_len: u64,
        stream_bytes: Vec<u8>,
        conn: Option<Arc<OhfConnection>>,
    },
}

struct Stream2RpcQueue {
    jobs: Mutex<VecDeque<Stream2RpcJob>>,
    cvar: std::sync::Condvar,
    worker_started: AtomicBool,
}

impl Stream2RpcQueue {
    fn new() -> Self {
        Self {
            jobs: Mutex::new(VecDeque::new()),
            cvar: std::sync::Condvar::new(),
            worker_started: AtomicBool::new(false),
        }
    }

    fn push(&self, job: Stream2RpcJob) {
        let mut q = self.jobs.lock().unwrap();
        q.push_back(job);
        self.cvar.notify_one();
    }

    fn ensure_worker_started(
        self: &Arc<Self>,
        state: &Arc<Mutex<AppState>>,
        wake: &Arc<dyn Fn() + Send + Sync>,
    ) {
        if self.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let q = Arc::clone(self);
        let st = Arc::clone(state);
        let wake_c = Arc::clone(wake);
        let _ = thread::Builder::new()
            .name("ohf-stream2-tx".into())
            .spawn(move || loop {
                let job = {
                    let mut guard = q.jobs.lock().unwrap();
                    while guard.is_empty() {
                        guard = q.cvar.wait(guard).unwrap();
                    }
                    guard.pop_front().unwrap()
                };
                execute_stream2_job(&st, job);
                wake_c();
            });
    }
}

fn execute_stream2_job(state: &Arc<Mutex<AppState>>, job: Stream2RpcJob) {
    let conn = match &job {
        Stream2RpcJob::SendFile { conn, .. } => conn.clone(),
    };
    execute_stream2_job_with(state, job, |cmd| match &conn {
        None => Err(
            "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.".to_owned(),
        ),
        Some(c) => match c.send_cmd(cmd) {
            Ok(resp) if resp.ok => Ok(resp
                .extra
                .get("transfer_id")
                .and_then(|v| v.as_u64())),
            Ok(resp) => Err(resp
                .error
                .unwrap_or_else(|| "Daemon rejected file transfer".into())),
            Err(e) => Err(e.to_string()),
        },
    });
}

fn execute_stream2_job_with<F>(state: &Arc<Mutex<AppState>>, job: Stream2RpcJob, mut send_rpc: F)
where
    F: FnMut(&ControlCmd) -> Result<Option<u64>, String>,
{
    match job {
        Stream2RpcJob::SendFile {
            conn_epoch,
            stream2_gen,
            transfer_id,
            wire_len,
            stream_bytes,
            ..
        } => {
            if let Ok(s) = state.lock() {
                if s.conn_epoch != conn_epoch || s.stream2_gen != stream2_gen {
                    return;
                }
            }
            let cmd = ControlCmd::StreamData {
                stream_id: StreamId::File as u8,
                data_b64: B64.encode(&stream_bytes),
                fin: true,
                urgent: Some(false),
                compressible: Some(true),
            };
            let rpc_res = send_rpc(&cmd);
            if let Ok(mut s) = state.lock() {
                if s.conn_epoch != conn_epoch || s.stream2_gen != stream2_gen {
                    return;
                }
                s.stream2_unsubmitted_bytes = s.stream2_unsubmitted_bytes.saturating_sub(wire_len);
                match rpc_res {
                    Ok(Some(daemon_tid)) => {
                        s.stream2_daemon_tids.insert(daemon_tid, transfer_id);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        if let Some(tx) = s.transfers.iter_mut().find(|t| t.id == transfer_id) {
                            tx.done = true;
                            tx.completed_utc.get_or_insert_with(Utc::now);
                            tx.sha_ok = None;
                            tx.error = Some(err.clone());
                        }
                        s.set_last_notice(err);
                    }
                }
            }
        }
    }
}

/// Rugged gear for rapid-QSO macros, CQ and Auto-CQ on a 500 Hz narrow session or slot (PR #79).
pub const NARROW_QSO_GEAR: &str = "N1";

/// A TX slot this far (Hz) from the 1500 Hz center is a 500 Hz narrow slot (`S1`–`S4`).
const NARROW_SLOT_OFFSET_HZ: f32 = 40.0;

/// Gear for rapid-QSO macros, CQ and Auto-CQ, shared by `ohf-gui` and `ohf-tui` (PR #79): rugged
/// `N1` while the session is 500 Hz narrow or the TX slot is off-center, otherwise `wide_gear`
/// (each frontend's own Wide default). Python `ohf-qso` defaults to the same `N1`.
pub fn rapid_qso_gear(narrow_only: bool, active_slot_hz: f32, wide_gear: &str) -> String {
    if narrow_only || (active_slot_hz - ohf_proto::USB_CARRIER_HZ).abs() >= NARROW_SLOT_OFFSET_HZ {
        NARROW_QSO_GEAR.to_owned()
    } else {
        wide_gear.to_owned()
    }
}

impl AppState {
    /// Live session `narrow_only` while a modem is reporting status, else Setup's saved option.
    /// Shared by the GUI and TUI (Issue #70) so CQ / Auto-CQ / ADIF submode all agree.
    pub fn effective_narrow_only(&self) -> bool {
        self.link_status
            .as_ref()
            .map(|ls| ls.narrow_only)
            .unwrap_or(self.config.narrow_only)
    }

    /// Resolved path of the active `client.toml` file (portable directory, named profile, or OS config dir).
    pub fn active_config_path(&self) -> PathBuf {
        ClientConfig::config_path_for_location(
            self.profile_name.as_deref(),
            self.portable_dir.as_deref(),
        )
    }

    /// True whenever the modem is currently transmitting (waterfall PTT flag, calibration TX,
    /// or OHFD transmission). Used to guard QSY / mode-switch controls against mid-TX races.
    pub fn is_tx_active(&self) -> bool {
        let ptt = (self.waterfall.state_flags & state_flags::PTT) != 0;
        let ls_tx = self
            .link_status
            .as_ref()
            .is_some_and(|ls| ls.calibrating_tx || ls.ohfd_tx_active);
        ptt || ls_tx
    }

    /// Issue #70: a running Auto-CQ keeps the gear it was started with. Once the session goes
    /// 500 Hz narrow (auto-narrow preset or "Switch to 500 Hz Narrow"), a wide gear would be
    /// refused on every call, so move it to N1. Narrow gears are legal in Wide mode and stay.
    pub(crate) fn narrow_auto_cq_gear_if_needed(&mut self) {
        if !self.auto_cq.active || !self.effective_narrow_only() {
            return;
        }
        let is_wide = ohf_proto::GearId::from_str_id(&self.auto_cq.gear)
            .map(|g| g.is_wide())
            .unwrap_or(false);
        if is_wide {
            let old = std::mem::replace(&mut self.auto_cq.gear, "N1".to_owned());
            self.push_chat(
                "AUTO-CQ",
                format!("Session is 500 Hz Narrow: Auto-CQ gear {} -> N1", old.trim()),
                false,
                true,
            );
        }
    }

    pub fn new(config: ClientConfig, profile_name: Option<String>) -> Self {
        Self::with_location(config, profile_name, None)
    }

    pub fn with_location(
        config: ClientConfig,
        profile_name: Option<String>,
        portable_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            profile_name,
            portable_dir,
            config,
            conn_state: ConnectionState::Disconnected,
            lifecycle_busy: false,
            link_status: None,
            waterfall: WaterfallStore::default(),
            chat: VecDeque::with_capacity(MAX_CHAT_HISTORY),
            chat_rx_utf8_buf: Vec::new(),
            transfers: Vec::new(),
            heard: BTreeMap::new(),
            qso_feed: VecDeque::with_capacity(MAX_QSO_FEED),
            qso_log: Vec::new(),
            talkgroup_feed: VecDeque::with_capacity(MAX_TALKGROUP_HISTORY),
            bulletins: Vec::new(),
            pending_qsy: None,
            pending_qsy_confirm: None,
            active_slot_hz: 1_500.0,
            audio_inputs: Vec::new(),
            audio_outputs: Vec::new(),
            serial_ports: Vec::new(),
            devices_probing: false,
            device_probe_error: None,
            last_notice: None,
            last_notice_seq: 0,
            winlink_connected: false,
            winlink_buffer_bytes: 0,
            active_tnc_ports: None,
            launched_config: None,
            auto_cq: AutoCqStatus::default(),
            last_auto_cq_tx_at: None,
            ohfd_repeat: crate::ohfd_seq::OhfdRepeatStatus::default(),
            ohfd_hop: crate::ohfd_hop::OhfdHopStatus::default(),
            pota_qso: crate::pota_qso::PotaQsoState::default(),
            pending_auto_logs: Vec::new(),
            flushing_auto_logs: Vec::new(),
            tombstoned_auto_logs: Vec::new(),
            recent_dgram_acks: VecDeque::with_capacity(32),
            pending_ohfd_hop_gen_bump: false,
            pending_ohfd_hop_abort: false,
            auto_cq_gen: Arc::new(AtomicU64::new(0)),
            update_state: UpdateState::Idle,
            update_restart_requested: false,
            gpu_adapter_info: None,
            gpu_is_software: false,
            conn_epoch: 1,
            coaching: CoachingMonitor::default(),
            bandplan_registry: ProfileRegistry::load_from_dir(&default_profiles_dir()),
            profile_sync_state: ProfileSyncState::Idle,
            ohfd_rx_log: VecDeque::with_capacity(200),
            ohfd_tx_log: VecDeque::with_capacity(200),
            ohfd_waterfall: OhfdWaterfallStore::default(),
            solar_indices: crate::advisor::SolarIndices::default(),
            solar_fetching: false,
            solar_last_error: None,
            solar_gen: 0,
            band_advisor_report: None,
            band_advisor_error: None,
            last_applied_tx_gain_band: None,
            pending_band_tx_gain: None,
            recent_daemon_audio_alerts: BTreeMap::new(),
            recent_link_audio_alerts: BTreeMap::new(),
            next_transfer_id: 1,
            next_chat_id: 1,
            stream1_queued_bytes: 0,
            stream2_unsubmitted_bytes: 0,
            stream2_gen: 0,
            stream2_daemon_tids: BTreeMap::new(),
        }
    }

    /// Return the currently selected regional bandplan profile entry (falling back to `us-fcc`).
    pub fn active_bandplan(&self) -> &ProfileEntry {
        self.bandplan_registry
            .resolve_or_default(&self.config.bandplan_profile_id)
    }

    /// Return `(ctrl_port, data_port, pending_restart)` for operator displays and Pat snippets.
    ///
    /// When a managed local daemon is running and bound Winlink ports, returns the actually bound
    /// ports so the UI never advertises newly edited ports before the daemon restarts.
    pub fn displayed_winlink_ports(&self) -> (u16, u16, bool) {
        if let Some(active) = self.active_tnc_ports {
            if let (Some(c), Some(d)) = (active.winlink_ctrl_port, active.winlink_data_port) {
                let pending = !self.config.winlink_enabled
                    || c != self.config.winlink_ctrl_port
                    || d != self.config.winlink_data_port;
                return (c, d, pending);
            }
            return (
                self.config.winlink_ctrl_port,
                self.config.winlink_data_port,
                self.config.winlink_enabled,
            );
        }
        (
            self.config.winlink_ctrl_port,
            self.config.winlink_data_port,
            false,
        )
    }

    /// True when the connected daemon is currently listening on the Winlink TNC shim.
    pub fn is_winlink_listening_live(&self) -> bool {
        match &self.conn_state {
            ConnectionState::Connected { managed: true, .. } => self
                .active_tnc_ports
                .is_some_and(|a| a.winlink_ctrl_port.is_some() && a.winlink_data_port.is_some()),
            ConnectionState::Connected { managed: false, .. } => {
                self.winlink_connected || self.config.winlink_enabled
            }
            _ => false,
        }
    }

    /// Return `(live_bound_kiss_port, pending_restart)` for the KISS-over-TCP bridge.
    pub fn displayed_kiss_port(&self) -> (Option<u16>, bool) {
        if let Some(active) = self.active_tnc_ports {
            let live = active.kiss_port;
            let desired = if self.config.kiss_enabled {
                Some(self.config.kiss_port)
            } else {
                None
            };
            return (live, live != desired);
        }
        let configured = if self.config.kiss_enabled {
            Some(self.config.kiss_port)
        } else {
            None
        };
        (configured, false)
    }

    /// Record a verified-catalog sync result. On success, reloads the live registry from disk
    /// (keeping any custom profile saved while the sync ran) and, when the active profile was
    /// among those installed, returns it with the enforce flag so the caller can push it to the
    /// running daemon, which would otherwise keep enforcing the old revision until restart.
    pub fn apply_profile_sync_outcome(
        &mut self,
        outcome: Result<(Vec<String>, usize), String>,
    ) -> Option<(BandplanProfile, bool)> {
        match outcome {
            Ok((installed, unchanged)) => {
                self.bandplan_registry.reload();
                let active = self.active_bandplan().profile.clone();
                let push = installed.contains(&active.id);
                self.profile_sync_state = if installed.is_empty() {
                    ProfileSyncState::UpToDate {
                        checked_count: unchanged,
                    }
                } else {
                    ProfileSyncState::Updated {
                        installed,
                        unchanged,
                    }
                };
                self.set_last_notice(self.profile_sync_state.summary());
                push.then_some((active, self.config.enforce_bandplan))
            }
            Err(e) => {
                self.profile_sync_state = ProfileSyncState::Error(e.clone());
                self.set_last_notice(format!("Verified profile sync failed: {e}"));
                None
            }
        }
    }

    /// Return a suggested regional bandplan profile for the current callsign if it differs
    /// from the currently active profile.
    pub fn suggested_bandplan_for_callsign(&self) -> Option<&ProfileEntry> {
        let sug = self
            .bandplan_registry
            .suggest_for_callsign(&self.config.callsign)?;
        if sug.profile.id != self.active_bandplan().profile.id {
            Some(sug)
        } else {
            None
        }
    }

    /// Record an async daemon/controller notice and bump `last_notice_seq` so UI banners surface it.
    pub fn set_last_notice(&mut self, msg: impl Into<String>) {
        self.last_notice = Some(msg.into());
        self.last_notice_seq = self.last_notice_seq.wrapping_add(1);
    }

    pub fn push_chat(&mut self, from: impl Into<String>, text: impl Into<String>, is_local: bool, is_system: bool) -> u64 {
        self.push_chat_with_status(from, text, is_local, is_system, None)
    }

    pub fn push_chat_with_status(
        &mut self,
        from: impl Into<String>,
        text: impl Into<String>,
        is_local: bool,
        is_system: bool,
        tx_status: Option<ChatTxStatus>,
    ) -> u64 {
        if self.chat.len() >= MAX_CHAT_HISTORY {
            self.chat.pop_front();
        }
        let id = self.next_chat_id;
        self.next_chat_id += 1;
        self.chat.push_back(ChatMessage {
            id,
            utc: Utc::now(),
            from: from.into(),
            text: text.into(),
            is_local,
            is_system,
            tx_seq: None,
            tx_status,
            reply_callsign: None,
            reply_carrier_hz: None,
            rf_freq_hz: None,
        });
        id
    }

    pub fn chat_by_id(&self, id: u64) -> Option<&ChatMessage> {
        self.chat.iter().rev().find(|m| m.id == id)
    }

    /// A Stream #1 send failed (offline, rejected, RPC error): the daemon never queued its bytes.
    /// Take them back out of the local queued-bytes counter and shift every *later* message's
    /// offset down, otherwise they would wait for bytes that will never be acknowledged.
    ///
    /// "Later" is decided by chat id (ids only grow), not by the failed message's end offset: when
    /// two sends A and B both fail and C succeeds, A's rollback has already moved B's and C's
    /// offsets, so B's recorded offset is stale and comparing against it would skip C.
    pub fn rollback_stream1_send(&mut self, epoch: u64, chat_id: u64, len: u64) {
        if self.conn_epoch != epoch {
            return;
        }
        self.stream1_queued_bytes = self.stream1_queued_bytes.saturating_sub(len);
        for m in self.chat.iter_mut() {
            if m.id <= chat_id {
                continue;
            }
            if let Some(ChatTxStatus::Stream { epoch: e, end_offset: off, .. }) = m.tx_status.as_mut() {
                if *e == epoch {
                    *off = off.saturating_sub(len);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn set_stream1_queued_bytes_for_test(&mut self, v: u64) {
        self.stream1_queued_bytes = v;
    }

    pub fn stream1_queued_bytes(&self) -> u64 {
        self.stream1_queued_bytes
    }

    pub fn chat_mut_by_id(&mut self, id: u64) -> Option<&mut ChatMessage> {
        self.chat.iter_mut().rev().find(|m| m.id == id)
    }

    pub fn reconcile_dgram_status_for_msg(&mut self, id: u64) {
        let cur_epoch = self.conn_epoch;
        let ls = self.link_status.clone();
        let Some(m) = self.chat_mut_by_id(id) else {
            return;
        };
        if let Some(ChatTxStatus::Dgram { epoch, seq, .. }) = m.tx_status.clone() {
            if epoch != cur_epoch {
                return;
            }
            if let Some(ls_ref) = ls.as_ref() {
                if let Some(p) = ls_ref.tx_pending.iter().find(|p| p.seq == seq && p.kind.starts_with("DGRAM")) {
                    m.tx_status = Some(ChatTxStatus::Dgram {
                        epoch,
                        seq,
                        state: p.state.clone(),
                        reason: p.reason.clone(),
                        expires_in_sec: p.expires_in_sec,
                    });
                } else if let Some(h) = ls_ref.tx_history.iter().rev().find(|h| h.seq == seq && h.kind.starts_with("DGRAM")) {
                    if matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed") {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: Some(seq),
                            state: h.state.clone(),
                            reason: h.reason.clone(),
                        });
                    } else {
                        m.tx_status = Some(ChatTxStatus::Dgram {
                            epoch,
                            seq,
                            state: h.state.clone(),
                            reason: h.reason.clone(),
                            expires_in_sec: None,
                        });
                    }
                }
            }
        }
    }

    fn clear_stream2_tracking(&mut self) {
        self.stream2_gen = self.stream2_gen.wrapping_add(1);
        self.stream2_unsubmitted_bytes = 0;
        self.stream2_daemon_tids.clear();
    }

    fn retire_unfinished_transfers(&mut self, dir: Option<TransferDir>, reason: &str) {
        for item in self.transfers.iter_mut() {
            if dir.as_ref().is_some_and(|d| item.dir != *d) {
                continue;
            }
            if !item.done && item.error.is_none() {
                item.done = true;
                item.completed_utc.get_or_insert_with(Utc::now);
                item.sha_ok = None;
                item.error = Some(reason.to_owned());
            }
        }
    }

    pub fn on_modem_disconnected(&mut self, reason: &str, clear_link_status: bool) {
        self.conn_epoch += 1;
        self.stream1_queued_bytes = 0;
        self.clear_stream2_tracking();
        self.retire_unfinished_transfers(None, reason);
        self.waterfall.state_flags = 0;
        self.pending_qsy = None;
        self.pending_qsy_confirm = None;
        for m in &mut self.chat {
            let next = match &m.tx_status {
                Some(ChatTxStatus::Submitting { .. }) => Some(ChatTxStatus::Terminal {
                    seq: m.tx_seq,
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                Some(ChatTxStatus::Dgram { seq, .. }) => Some(ChatTxStatus::Terminal {
                    seq: Some(*seq),
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                Some(ChatTxStatus::Stream { .. }) => Some(ChatTxStatus::Terminal {
                    seq: None,
                    state: "canceled".into(),
                    reason: reason.to_owned(),
                }),
                _ => None,
            };
            if let Some(term) = next {
                m.tx_status = Some(term);
            }
        }
        if self.auto_cq.active {
            self.auto_cq.stop(reason);
            self.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
        }
        if self.ohfd_repeat.active {
            self.ohfd_repeat.stop(reason);
        }
        if self.ohfd_hop.active {
            self.ohfd_hop.stop(reason);
            self.pending_ohfd_hop_gen_bump = true;
        }
        if let Some(active) = &mut self.pota_qso.active {
            if matches!(
                active.phase,
                crate::pota_qso::FastQsoAckPhase::Submitting
                    | crate::pota_qso::FastQsoAckPhase::Queued { .. }
                    | crate::pota_qso::FastQsoAckPhase::Transmitting { .. }
                    | crate::pota_qso::FastQsoAckPhase::WaitingAck { .. }
            ) {
                active.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                    reason: reason.to_owned(),
                };
            }
        }
        self.pota_qso.clear_hunter_standby();
        self.pota_qso.activator_cooldown_until = None;
        self.active_tnc_ports = None;
        self.launched_config = None;
        self.recent_daemon_audio_alerts.clear();
        self.recent_link_audio_alerts.clear();
        if clear_link_status {
            self.link_status = None;
        } else if let Some(ls) = &mut self.link_status {
            ls.tx_pending.clear();
            ls.pending_dgrams = 0;
            ls.tx_hold = false;
            ls.channel_busy = false;
            ls.tx_waiting_busy = false;
            ls.qsy_state = "idle".into();
            ls.qsy_qid = None;
            ls.qsy_target_hz = None;
            ls.qsy_old_hz = None;
            ls.qsy_remaining_sec = 0.0;
            ls.nav_remaining_sec = 0.0;
            ls.nav_source = None;
            ls.csma_backoff_sec = 0.0;
            ls.bandplan_advisory = None;
            ls.ohfd_tx_active = false;
            ls.rx_audio_stalled = false;
            ls.rx_audio_silent = false;
            ls.rx_audio_stalls = 0;
            ls.tx_audio_errors = 0;
            ls.last_tx_audio_error = None;
        }
        let disc_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        for rec in &mut self.ohfd_tx_log {
            if rec.state == "sending" {
                rec.state = "aborted".to_owned();
                rec.completed_utc = Some(disc_utc.clone());
                if rec.reason.is_none() {
                    rec.reason = Some("Disconnected from daemon".to_owned());
                }
            }
        }
    }

    /// Insert or update an `OhfdTxRecord` in `ohfd_tx_log` (bounded at 200 entries).
    /// Matches by `(conn_epoch, tx_id)` when `tx_id != 0`, preserves any locally attached `source`
    /// label, never regresses a terminal state (`sent`/`aborted`/`failed`) back to `sending`, and
    /// never clobbers already-populated daemon fields during a `sending -> sending` RPC merge.
    pub(crate) fn upsert_ohfd_tx(&mut self, rec: OhfdTxRecord) {
        if rec.tx_id != 0 {
            if let Some(existing) = self
                .ohfd_tx_log
                .iter_mut()
                .rev()
                .find(|e| e.conn_epoch == rec.conn_epoch && e.tx_id == rec.tx_id)
            {
                if existing.source.is_none() && rec.source.is_some() {
                    existing.source = rec.source.clone();
                }
                let existing_terminal = existing.state != "sending";
                let incoming_sending = rec.state == "sending";
                if !(existing_terminal && incoming_sending) {
                    if incoming_sending && existing.state == "sending" {
                        // Local RPC reply merging onto an existing daemon `sending` event:
                        // only fill in missing fields without overwriting daemon ground truth.
                        if existing.tone0_hz <= 0.0 && rec.tone0_hz > 0.0 {
                            existing.tone0_hz = rec.tone0_hz;
                        }
                        if existing.dial_freq_hz.is_none() {
                            existing.dial_freq_hz = rec.dial_freq_hz;
                        }
                        if existing.rf_freq_hz.is_none() {
                            existing.rf_freq_hz = rec.rf_freq_hz;
                        }
                        if existing.duration_sec <= 0.0 && rec.duration_sec > 0.0 {
                            existing.duration_sec = rec.duration_sec;
                        }
                        if existing.seq == 0 && rec.seq != 0 {
                            existing.seq = rec.seq;
                        }
                    } else {
                        existing.state = rec.state;
                        if rec.completed_utc.is_some() {
                            existing.completed_utc = rec.completed_utc;
                        }
                        existing.duration_sec = rec.duration_sec;
                        if rec.reason.is_some() {
                            existing.reason = rec.reason;
                        }
                        if rec.tone0_hz > 0.0 {
                            existing.tone0_hz = rec.tone0_hz;
                        }
                        if rec.dial_freq_hz.is_some() {
                            existing.dial_freq_hz = rec.dial_freq_hz;
                        }
                        if rec.rf_freq_hz.is_some() {
                            existing.rf_freq_hz = rec.rf_freq_hz;
                        }
                        existing.seq = rec.seq;
                    }
                }
                return;
            }
        } else if rec.state == "sending" {
            // Legacy daemons without `tx_id` (tx_id == 0) have a single OHFD TX slot; if a new
            // legacy `sending` reply arrives while an earlier `tx_id == 0` row is still open in
            // the same epoch (e.g., missed LinkStatus between transmissions), finalize the older
            // row so it cannot stay stuck in `SENDING`.
            for prev in self.ohfd_tx_log.iter_mut() {
                if prev.conn_epoch == rec.conn_epoch
                    && prev.tx_id == 0
                    && prev.state == "sending"
                {
                    prev.state = "sent".to_owned();
                    prev.completed_utc.get_or_insert_with(|| rec.ts_utc.clone());
                }
            }
        }
        if self.ohfd_tx_log.len() >= 200 {
            self.ohfd_tx_log.pop_front();
        }
        self.ohfd_tx_log.push_back(rec);
    }

    /// Record the outcome of an `OHFD_TX` RPC reply so local trigger source (`Single`, `Repeat`,
    /// `Hop`), rejected transmissions, and older daemons without `ServerEvent::OhfdTx` all appear
    /// accurately in `ohfd_tx_log`.
    pub(crate) fn record_ohfd_tx_reply(
        &mut self,
        cmd: &ControlCmd,
        resp: &ohf_proto::ControlResp,
        source: &str,
        record_rejection: bool,
        conn_epoch: u64,
    ) {
        if conn_epoch != self.conn_epoch {
            // Late RPC reply from a retired daemon connection: never insert a new `sending` or
            // `failed` row after disconnect (only backfill `source` on `resp.ok` if a row for
            // `(conn_epoch, tx_id)` was already recorded before the disconnect).
            if resp.ok {
                if let Some(tx_id) = resp
                    .extra
                    .get("tx_id")
                    .and_then(|v| v.as_u64())
                    .filter(|&id| id != 0)
                {
                    if let Some(existing) = self
                        .ohfd_tx_log
                        .iter_mut()
                        .rev()
                        .find(|e| e.conn_epoch == conn_epoch && e.tx_id == tx_id)
                    {
                        if existing.source.is_none() {
                            existing.source = Some(source.to_owned());
                        }
                    }
                }
            }
            return;
        }
        let ControlCmd::OhfdTx {
            tier,
            callsign,
            ssid,
            grid,
            power_dbm,
            seq,
            schema,
            payload,
            offset_hz,
            tx_backoff_db,
        } = cmd
        else {
            return;
        };
        if !resp.ok && !record_rejection {
            return;
        }
        let now_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let base_call = callsign
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.config.callsign.trim().to_ascii_uppercase());
        let full_callsign = if *ssid == 0 || base_call.contains('-') {
            base_call
        } else {
            format!("{base_call}-{ssid}")
        };
        let dial_freq_hz = self.link_status.as_ref().and_then(|l| l.dial_freq_hz);
        let center_hz = self
            .link_status
            .as_ref()
            .and_then(|l| l.ohfd_center_hz)
            .unwrap_or(self.config.ohfd_center_hz);
        let tone0_hz = resp
            .extra
            .get("tone0_hz")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32)
            .unwrap_or_else(|| center_hz + offset_hz.unwrap_or(0.0));
        let rf_freq_hz = dial_freq_hz.map(|d| d + tone0_hz as f64);
        let duration_sec = resp
            .extra
            .get("duration_sec")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32)
            .unwrap_or_else(|| crate::ohfd_seq::ohfd_tier_duration_sec(tier) as f32);
        let seq_val = resp
            .extra
            .get("seq")
            .and_then(|v| v.as_u64())
            .map(|v| (v & 0x07) as u8)
            .or(*seq)
            .unwrap_or(0);
        let tx_id = resp
            .extra
            .get("tx_id")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let (state, completed_utc, reason) = if resp.ok {
            ("sending".to_owned(), None, None)
        } else {
            (
                "failed".to_owned(),
                Some(now_utc.clone()),
                Some(
                    resp.error
                        .clone()
                        .unwrap_or_else(|| "OHFD_TX refused".to_owned()),
                ),
            )
        };
        self.upsert_ohfd_tx(OhfdTxRecord {
            conn_epoch,
            tx_id,
            state,
            ts_utc: now_utc,
            completed_utc,
            tier: tier.clone(),
            full_callsign,
            grid: grid.clone(),
            power_dbm: *power_dbm,
            tx_backoff_db: tx_backoff_db.unwrap_or(0.0),
            seq: seq_val,
            schema: *schema,
            payload: payload.clone(),
            tone0_hz,
            dial_freq_hz,
            rf_freq_hz,
            duration_sec: if resp.ok { duration_sec } else { 0.0 },
            reason,
            source: Some(source.to_owned()),
        });
    }

    fn flush_chat_utf8(&mut self, peer: String) {
        let session_rf_hz = self.link_status.as_ref().and_then(|s| {
            s.dial_freq_hz
                .filter(|d| d.is_finite() && *d >= 100_000.0)
                .map(|d| d + s.session_carrier_hz as f64)
        });
        while !self.chat_rx_utf8_buf.is_empty() {
            match std::str::from_utf8(&self.chat_rx_utf8_buf) {
                Ok(valid) => {
                    let text = valid.to_owned();
                    self.chat_rx_utf8_buf.clear();
                    for line in text.split('\n') {
                        let clean = line.trim_end_matches('\r');
                        if !clean.is_empty() {
                            self.push_chat(peer.clone(), clean.to_owned(), false, false);
                            if let Some(last) = self.chat.back_mut() {
                                last.rf_freq_hz = session_rf_hz;
                            }
                        }
                    }
                    break;
                }
                Err(e) => {
                    let valid_up_to = e.valid_up_to();
                    if valid_up_to > 0 {
                        let valid = String::from_utf8_lossy(&self.chat_rx_utf8_buf[..valid_up_to]).into_owned();
                        self.chat_rx_utf8_buf.drain(..valid_up_to);
                        for line in valid.split('\n') {
                            let clean = line.trim_end_matches('\r');
                            if !clean.is_empty() {
                                self.push_chat(peer.clone(), clean.to_owned(), false, false);
                                if let Some(last) = self.chat.back_mut() {
                                    last.rf_freq_hz = session_rf_hz;
                                }
                            }
                        }
                    }
                    if e.error_len().is_none() {
                        // Incomplete multi-byte UTF-8 sequence split across HF stream chunks: wait!
                        break;
                    }
                    // Invalid byte: skip 1 byte to recover cleanly
                    self.chat_rx_utf8_buf.drain(..1);
                }
            }
        }
    }

    pub fn apply_event(&mut self, ev: ServerEvent) {
        match ev {
            ServerEvent::LinkStatus(st) => {
                // Update outgoing file transfer ack progress from Stream #2 counters in FIFO order
                // only while CONNECTED (#133). Accounting for `stream2_unsubmitted_bytes` prevents
                // stale pre-RPC `acked`/`unacked` snapshots from prematurely completing newly
                // queued files, and comparing `total_unacked <= remaining_after_first` handles
                // 1-burst completions and back-to-back promotions without deadlocking.
                if st.state == "CONNECTED" && st.stream_tx_unacked.contains_key("2") {
                    let unacked = st.stream_tx_unacked.get("2").copied().unwrap_or(0);
                    let total_unacked = unacked.saturating_add(self.stream2_unsubmitted_bytes);
                    loop {
                        let mut first_idx = None;
                        let mut remaining_after_first: u64 = 0;
                        for (i, t) in self.transfers.iter().enumerate() {
                            if t.dir == TransferDir::Outgoing && !t.done && t.error.is_none() {
                                if first_idx.is_none() {
                                    first_idx = Some(i);
                                } else {
                                    remaining_after_first =
                                        remaining_after_first.saturating_add(t.size);
                                }
                            }
                        }
                        let Some(idx) = first_idx else {
                            break;
                        };
                        if total_unacked <= remaining_after_first {
                            let done_id = self.transfers[idx].id;
                            self.transfers[idx].bytes_done = self.transfers[idx].size;
                            self.transfers[idx].done = true;
                            self.transfers[idx].completed_utc.get_or_insert_with(Utc::now);
                            self.stream2_daemon_tids.retain(|_, &mut v| v != done_id);
                            continue;
                        }
                        let tx = &mut self.transfers[idx];
                        let active_remaining = total_unacked.saturating_sub(remaining_after_first);
                        tx.bytes_done = tx.size.saturating_sub(active_remaining).min(tx.size);
                        break;
                    }
                }
                // Reconcile local Chat TX badges (DGRAM + reliable ARQ Stream #1) and latch terminal states.
                let cur_epoch = self.conn_epoch;
                let acked1 = st.stream_tx_acked.get("1").copied().unwrap_or(0);
                let unacked1 = st.stream_tx_unacked.get("1").copied().unwrap_or(0);
                let sess_live = matches!(st.state.as_str(), "CONNECTED" | "CONNECTING");
                if !sess_live {
                    self.stream1_queued_bytes = 0;
                } else if acked1 + unacked1 > self.stream1_queued_bytes {
                    self.stream1_queued_bytes = acked1 + unacked1;
                }
                let is_ptt = (self.waterfall.state_flags & state_flags::PTT) != 0;
                for m in &mut self.chat {
                    let next = match &m.tx_status {
                        Some(ChatTxStatus::Dgram { epoch, seq, .. }) if *epoch == cur_epoch => {
                            let s = *seq;
                            if let Some(p) = st.tx_pending.iter().find(|p| p.seq == s && p.kind.starts_with("DGRAM")) {
                                Some(ChatTxStatus::Dgram {
                                    epoch: cur_epoch,
                                    seq: s,
                                    state: p.state.clone(),
                                    reason: p.reason.clone(),
                                    expires_in_sec: p.expires_in_sec,
                                })
                            } else if let Some(h) = st.tx_history.iter().rev().find(|h| h.seq == s && h.kind.starts_with("DGRAM")) {
                                if matches!(h.state.as_str(), "sent" | "expired" | "canceled" | "failed") {
                                    Some(ChatTxStatus::Terminal {
                                        seq: Some(s),
                                        state: h.state.clone(),
                                        reason: h.reason.clone(),
                                    })
                                } else {
                                    Some(ChatTxStatus::Dgram {
                                        epoch: cur_epoch,
                                        seq: s,
                                        state: h.state.clone(),
                                        reason: h.reason.clone(),
                                        expires_in_sec: None,
                                    })
                                }
                            } else {
                                None
                            }
                        }
                        Some(ChatTxStatus::Stream { epoch, end_offset, .. }) if *epoch == cur_epoch => {
                            let end = *end_offset;
                            if acked1 >= end {
                                Some(ChatTxStatus::Terminal {
                                    seq: None,
                                    state: "sent".into(),
                                    reason: "ACKed by peer".into(),
                                })
                            } else if !sess_live {
                                Some(ChatTxStatus::Terminal {
                                    seq: None,
                                    state: "canceled".into(),
                                    reason: "session ended before ACK".into(),
                                })
                            } else {
                                let (st_s, rsn) = if st.tx_hold {
                                    ("waiting".into(), "TX Hold".into())
                                } else if st.channel_busy && !st.ignore_busy {
                                    ("waiting".into(), "channel busy".into())
                                } else if is_ptt {
                                    ("sending".into(), String::new())
                                } else {
                                    ("queued".into(), String::new())
                                };
                                Some(ChatTxStatus::Stream {
                                    epoch: cur_epoch,
                                    end_offset: end,
                                    state: st_s,
                                    reason: rsn,
                                })
                            }
                        }
                        _ => None,
                    };
                    if let Some(updated) = next {
                        m.tx_status = Some(updated);
                    }
                }
                self.reconcile_active_fast_qso_from_status(&st, cur_epoch);
                if let Some(summary) = self.coaching.on_link_status(&st, Instant::now()) {
                    self.push_chat("SYSTEM", summary.one_line_summary(), false, true);
                }
                let prev_cat_live = self.link_status.as_ref().and_then(|p| p.cat_live);
                if st.cat_live == Some(false) && prev_cat_live != Some(false) {
                    let msg = "CAT offline — rigctld/transceiver is not answering. Check CAT connection or Settings.";
                    self.set_last_notice(msg);
                    if prev_cat_live == Some(true) {
                        self.push_chat("CAT", msg, false, true);
                    }
                } else if st.cat_live == Some(true) && prev_cat_live == Some(false) {
                    self.set_last_notice("CAT reconnected.");
                    self.push_chat("CAT", "CAT reconnected.", false, true);
                }
                if let Some(freq_hz) = st.dial_freq_hz {
                    let band = crate::adif::freq_to_band(freq_hz);
                    if let Some(norm) = ClientConfig::normalize_tx_gain_band(band) {
                        if self.last_applied_tx_gain_band.as_deref() != Some(norm.as_str()) {
                            self.last_applied_tx_gain_band = Some(norm.clone());
                            if let Some(saved_gain) = self.config.saved_tx_gain_for_band(&norm) {
                                self.config.tx_gain = saved_gain;
                                let diff = st
                                    .tx_gain
                                    .map(|cur| (cur - saved_gain).abs() > 0.004)
                                    .unwrap_or(true);
                                if diff {
                                    self.pending_band_tx_gain = Some((norm, saved_gain));
                                }
                            }
                        }
                    }
                }
                let prev_rx_stalled = self.link_status.as_ref().is_some_and(|p| p.rx_audio_stalled);
                let prev_rx_silent = self.link_status.as_ref().is_some_and(|p| p.rx_audio_silent);
                let prev_tx_err_count = self
                    .link_status
                    .as_ref()
                    .map(|p| p.tx_audio_errors)
                    .unwrap_or(0);
                let now_alert = Instant::now();
                let take_recent_alert = |map: &mut BTreeMap<String, Instant>, code: &str| {
                    if map
                        .get(code)
                        .is_some_and(|&t| now_alert.saturating_duration_since(t) < Duration::from_secs(5))
                    {
                        map.remove(code);
                        true
                    } else {
                        false
                    }
                };
                if st.rx_audio_stalled && !prev_rx_stalled {
                    if !take_recent_alert(&mut self.recent_daemon_audio_alerts, "rx_audio_stall") {
                        let msg = if st.rx_audio_stalls > 1 {
                            "RX audio still stalled after reopen — no input callbacks received. Check your audio input or virtual audio routing."
                        } else {
                            "RX audio stalled — no input callbacks received; attempting automatic reopen. Check your audio input or virtual audio routing."
                        };
                        self.recent_link_audio_alerts
                            .insert("rx_audio_stall".into(), now_alert);
                        self.set_last_notice(msg);
                        self.push_chat("AUDIO", msg, false, true);
                    }
                } else if st.rx_audio_silent && !prev_rx_silent {
                    if !take_recent_alert(&mut self.recent_daemon_audio_alerts, "rx_audio_silent") {
                        let msg = "RX audio is flat silent (< -100 dBFS) — check your audio input mute/routing or rig USB AF output level.";
                        self.recent_link_audio_alerts
                            .insert("rx_audio_silent".into(), now_alert);
                        self.set_last_notice(msg);
                        self.push_chat("AUDIO", msg, false, true);
                    }
                } else if !st.rx_audio_stalled && prev_rx_stalled {
                    self.set_last_notice("RX audio stream recovered.");
                    self.push_chat("AUDIO", "RX audio stream recovered.", false, true);
                }
                if st.tx_audio_errors > prev_tx_err_count {
                    if let Some(ref err) = st.last_tx_audio_error {
                        if !take_recent_alert(&mut self.recent_daemon_audio_alerts, "tx_audio_error")
                        {
                            let msg = format!(
                                "TX audio error: {err} — check your TX audio output device or virtual audio routing."
                            );
                            self.recent_link_audio_alerts
                                .insert("tx_audio_error".into(), now_alert);
                            self.set_last_notice(msg.clone());
                            self.push_chat("AUDIO", msg, false, true);
                        }
                    }
                }
                if self.ohfd_hop.active {
                    if let Some(d) = st.dial_freq_hz {
                        if self.ohfd_hop.is_manual_qsy(d, Instant::now()) {
                            let h = self.ohfd_hop.hop_count;
                            let was_tx = self.ohfd_hop.phase
                                == crate::ohfd_hop::OhfdHopPhase::Transmitting
                                || st.ohfd_tx_active;
                            self.ohfd_hop.stop(format!("Manual VFO tune ({h} hops)"));
                            self.pending_ohfd_hop_gen_bump = true;
                            if was_tx {
                                self.pending_ohfd_hop_abort = true;
                            }
                            self.set_last_notice(if was_tx {
                                "OHFD band hopping stopped & TX aborted: manual VFO change detected."
                            } else {
                                "OHFD band hopping stopped: manual VFO change detected."
                            });
                        }
                    }
                }
                // Legacy daemon fallback: reconcile any open local `tx_id == 0` sending entries
                // when `ohfd_tx_count` advances or `ohfd_tx_active` clears relative to prior status.
                if let Some(prev) = self.link_status.as_ref() {
                    if st.ohfd_tx_count > prev.ohfd_tx_count
                        || (prev.ohfd_tx_active && !st.ohfd_tx_active)
                    {
                        let epoch_now = self.conn_epoch;
                        let done_utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                        for rec in self.ohfd_tx_log.iter_mut() {
                            if rec.conn_epoch == epoch_now
                                && rec.tx_id == 0
                                && rec.state == "sending"
                            {
                                rec.completed_utc = Some(done_utc.clone());
                                if st.ohfd_tx_count > prev.ohfd_tx_count {
                                    rec.state = "sent".to_owned();
                                } else {
                                    let err = st.ohfd_last_error.clone();
                                    let is_abort = err
                                        .as_deref()
                                        .is_some_and(|e| e.to_ascii_lowercase().contains("abort"));
                                    rec.state =
                                        if is_abort { "aborted" } else { "failed" }.to_owned();
                                    rec.reason = err;
                                }
                            }
                        }
                    }
                }
                self.link_status = Some(*st);
                self.narrow_auto_cq_gear_if_needed();
            }
            ServerEvent::State { state, peer } => {
                let p = peer.clone().unwrap_or_else(|| "none".into());
                self.push_chat("SYSTEM", format!("Link state -> {state} (peer: {p})"), false, true);
                if state != "CONNECTED" && state != "CONNECTING" {
                    self.stream1_queued_bytes = 0;
                    self.clear_stream2_tracking();
                    self.pending_qsy = None;
                    self.pending_qsy_confirm = None;
                    self.retire_unfinished_transfers(
                        Some(TransferDir::Outgoing),
                        "Link disconnected before delivery",
                    );
                    for m in &mut self.chat {
                        if matches!(m.tx_status, Some(ChatTxStatus::Stream { .. })) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "canceled".into(),
                                reason: "session ended before ACK".into(),
                            });
                        }
                    }
                } else if state == "CONNECTING" {
                    self.stream1_queued_bytes = 0;
                    self.clear_stream2_tracking();
                }
                if self.auto_cq.active && state != "IDLE" {
                    let reason = format!("Link active: {state} ({p})");
                    self.auto_cq.stop(reason.clone());
                    self.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
                    self.push_chat("AUTO-CQ", format!("Stopped automatically ({reason})"), false, true);
                    self.set_last_notice(format!("Auto-CQ stopped: {reason}"));
                }
                if self.ohfd_repeat.active && state != "IDLE" {
                    let reason = format!("Link active: {state} ({p})");
                    self.ohfd_repeat.stop(reason.clone());
                    self.set_last_notice(format!("OHFD repeat stopped: {reason}"));
                }
                if self.ohfd_hop.active && state != "IDLE" {
                    let reason = format!("Link active: {state} ({p})");
                    self.ohfd_hop.stop(reason.clone());
                    self.pending_ohfd_hop_gen_bump = true;
                    self.set_last_notice(format!("OHFD band hopping stopped: {reason}"));
                }
                if let Some(st) = &mut self.link_status {
                    st.state = state;
                    st.peer = peer;
                }
            }
            ServerEvent::StreamData {
                stream_id,
                data_b64,
                ..
            } => {
                if stream_id == StreamId::Chat as u8 {
                    if let Ok(bytes) = B64.decode(data_b64.as_bytes()) {
                        let peer = self
                            .link_status
                            .as_ref()
                            .and_then(|s| s.peer.clone())
                            .unwrap_or_else(|| "PEER".into());
                        self.chat_rx_utf8_buf.extend_from_slice(&bytes);
                        self.flush_chat_utf8(peer);
                    }
                }
            }
            ServerEvent::DgramRx {
                src,
                dst,
                addressed_to_us,
                stream_id,
                gear,
                snr_db,
                evm_db,
                carrier_hz,
                rf_freq_hz,
                data_b64,
                ..
            } => {
                let raw_bytes = B64.decode(data_b64.as_bytes()).unwrap_or_default();
                let is_qso_stream =
                    stream_id == StreamId::Qso as u8 || stream_id == StreamId::RawCq as u8;
                let decoded_qso = if is_qso_stream {
                    Some(crate::pota_qso::decode_qso_payload(&raw_bytes))
                } else {
                    None
                };
                let text = match &decoded_qso {
                    Some(crate::pota_qso::DecodedQsoPayload::Structured(msg)) => {
                        msg.format_human(&dst)
                    }
                    Some(crate::pota_qso::DecodedQsoPayload::PlainText(s)) => s.clone(),
                    None => String::from_utf8_lossy(&raw_bytes).into_owned(),
                };
                let (extracted_grid, extracted_sig, extracted_sig_info, qso_stage, qso_their_snr, qso_rec_gear, qso_tu_call) =
                    match &decoded_qso {
                        Some(crate::pota_qso::DecodedQsoPayload::Structured(msg)) => {
                            let grid = extract_maidenhead_grid(&msg.exchange)
                                .or_else(|| extract_maidenhead_grid(&msg.note))
                                .unwrap_or_default();
                            let (sig, sig_info) = if !msg.reference.is_empty() {
                                if let Some(inferred) = crate::pota_qso::infer_sig_from_ref(&msg.reference) {
                                    (inferred.to_owned(), msg.reference.clone())
                                } else if !self.config.pota_qso.mode.sig_tag().is_empty() {
                                    (
                                        self.config.pota_qso.mode.sig_tag().to_owned(),
                                        msg.reference.clone(),
                                    )
                                } else {
                                    (String::new(), String::new())
                                }
                            } else {
                                crate::pota_qso::extract_activity_ref(&msg.exchange)
                                    .or_else(|| crate::pota_qso::extract_activity_ref(&msg.note))
                                    .unwrap_or_default()
                            };
                            (
                                grid,
                                sig,
                                sig_info,
                                msg.stage.clone(),
                                msg.snr_db,
                                msg.rec_gear.clone(),
                                msg.tu_call.clone(),
                            )
                        }
                        Some(crate::pota_qso::DecodedQsoPayload::PlainText(s)) => {
                            let grid = extract_maidenhead_grid(s).unwrap_or_default();
                            let (sig, sig_info) =
                                crate::pota_qso::extract_activity_ref(s).unwrap_or_default();
                            let up = s.to_ascii_uppercase();
                            let stage = if dst.eq_ignore_ascii_case("CQ") || up.starts_with("CQ") {
                                "CQ".to_owned()
                            } else if up.contains("RRR") || up.contains("RR73") || up.starts_with("TU ") {
                                "TU".to_owned()
                            } else if addressed_to_us {
                                "EXCH".to_owned()
                            } else {
                                "TEXT".to_owned()
                            };
                            (grid, sig, sig_info, stage, None, String::new(), String::new())
                        }
                        None => (
                            String::new(),
                            String::new(),
                            String::new(),
                            String::new(),
                            None,
                            String::new(),
                            String::new(),
                        ),
                    };
                self.upsert_heard(
                    &src,
                    snr_db.unwrap_or(0.0),
                    evm_db.unwrap_or(0.0),
                    carrier_hz.unwrap_or(1500.0),
                    rf_freq_hz,
                    &gear,
                    &extracted_grid,
                    &[],
                    "DGRAM",
                );
                // Bulletin blocks and relay envelopes are binary CBOR surfaced through BULLETIN_RX /
                // TALKGROUP_RX; `#TALKGROUP` chat is shown in the Roundtable feed (TALKGROUP_RX), so
                // none of these belong in the main chat or the Rapid QSO feed.
                let eff_carrier = carrier_hz.unwrap_or(1500.0);
                let eff_rf_hz = rf_freq_hz
                    .filter(|f| f.is_finite() && *f >= 100_000.0)
                    .or_else(|| {
                        self.link_status.as_ref().and_then(|s| {
                            s.dial_freq_hz
                                .filter(|d| d.is_finite() && *d >= 100_000.0)
                                .map(|d| d + eff_carrier as f64)
                        })
                    });
                let shared_channel_only = stream_id == StreamId::Bulletin as u8
                    || stream_id == StreamId::Relay as u8;
                let talkgroup_chat = stream_id == StreamId::Chat as u8 && dst.starts_with('#');
                if !shared_channel_only
                    && !talkgroup_chat
                    && (stream_id == StreamId::RawCq as u8 || stream_id == StreamId::Chat as u8)
                {
                    self.push_chat(
                        format!("{src} -> {dst} ({gear})"),
                        text.clone(),
                        false,
                        false,
                    );
                    if let Some(last) = self.chat.back_mut() {
                        last.rf_freq_hz = eff_rf_hz;
                        if !src.trim().is_empty() {
                            last.reply_callsign = Some(src.clone());
                            last.reply_carrier_hz = carrier_hz;
                        }
                    }
                }
                if self.auto_cq.active && self.auto_cq.stop_on_reply && addressed_to_us {
                    let reason = format!("Reply received from {src}");
                    self.auto_cq.stop(reason.clone());
                    self.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
                    self.push_chat("AUTO-CQ", format!("Stopped automatically ({reason})"), false, true);
                    self.set_last_notice(format!("Auto-CQ stopped: {reason}"));
                }
                if is_qso_stream && !src.trim().is_empty() {
                    let my_call = self.config.callsign.trim().to_ascii_uppercase();
                    let not_self = my_call.is_empty()
                        || !crate::pota_qso::same_station_callsign(&src, &my_call);
                    let cur_rf_hz = eff_rf_hz.or_else(|| {
                        crate::adif::effective_rf_freq_hz(
                            self.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                            self.config.manual_freq_hz,
                            eff_carrier,
                        )
                    });
                    let cur_band = cur_rf_hz.map(crate::adif::freq_to_band).unwrap_or("");
                    let cur_my_ref = self.config.pota_qso.effective_my_sig_info();
                    let today = Utc::now().date_naive();
                    if not_self {
                        let eff_role = self.config.pota_qso.effective_role();
                        if eff_role == crate::pota_qso::FieldQsoRole::Activator {
                            // Clear classic 3-turn Activator cooldown when our active peer transmits anything.
                            if self
                                .pota_qso
                                .active
                                .as_ref()
                                .is_some_and(|a| crate::pota_qso::same_station_callsign(&a.peer_call, &src))
                            {
                                self.pota_qso.activator_cooldown_until = None;
                            }
                        }
                        if eff_role == crate::pota_qso::FieldQsoRole::Hunter
                            && !self.pota_qso.hunter_standby_peer.is_empty()
                            && crate::pota_qso::same_station_callsign(&src, &self.pota_qso.hunter_standby_peer)
                        {
                            let tunext_thanks_us_early = !qso_tu_call.is_empty()
                                && !my_call.is_empty()
                                && crate::pota_qso::same_station_callsign(&qso_tu_call, &my_call);
                            if addressed_to_us || tunext_thanks_us_early {
                                self.pota_qso.clear_hunter_standby();
                            } else if dst.eq_ignore_ascii_case("CQ") || qso_stage == "CQ" {
                                self.pota_qso.hunter_standby_until = None;
                                self.pota_qso.hunter_standby_working_other = None;
                                self.pota_qso.hunter_early_unlock_reason =
                                    Some(format!("{} called CQ again", src.to_ascii_uppercase()));
                            } else if !dst.trim().is_empty() {
                                self.pota_qso.hunter_standby_working_other = Some(dst.to_ascii_uppercase());
                            }
                        }
                        let enqueue = match eff_role {
                            crate::pota_qso::FieldQsoRole::Activator => {
                                addressed_to_us && !matches!(qso_stage.as_str(), "TU" | "QRL")
                            }
                            crate::pota_qso::FieldQsoRole::Hunter => {
                                addressed_to_us
                                    || dst.eq_ignore_ascii_case("CQ")
                                    || qso_stage == "CQ"
                            }
                        };
                        if enqueue {
                            let is_dupe = crate::pota_qso::is_dupe_qso_with_peer_ref(
                                &self.qso_log,
                                &src,
                                cur_band,
                                &cur_my_ref,
                                &extracted_sig_info,
                                today,
                            );
                            self.pota_qso.upsert_pileup(crate::pota_qso::PileupEntry {
                                call: src.to_ascii_uppercase(),
                                carrier_hz: eff_carrier,
                                snr_db: snr_db.unwrap_or(0.0),
                                their_snr_db: qso_their_snr,
                                grid: extracted_grid.clone(),
                                sig: extracted_sig.clone(),
                                sig_info: extracted_sig_info.clone(),
                                stage: qso_stage.clone(),
                                rec_gear: qso_rec_gear.clone(),
                                last_heard: Utc::now(),
                                addressed_to_us,
                                is_dupe,
                                message_preview: text.clone(),
                            });
                        }

                        // Hunter Turn-2 completion (or Activator receiving TU/TUNEXT tail-end):
                        let tunext_thanks_us = !qso_tu_call.is_empty()
                            && !my_call.is_empty()
                            && crate::pota_qso::same_station_callsign(&qso_tu_call, &my_call);
                        if addressed_to_us || tunext_thanks_us {
                            let already_logged_today = crate::pota_qso::is_dupe_qso_with_peer_ref(
                                &self.qso_log,
                                &src,
                                cur_band,
                                &cur_my_ref,
                                &extracted_sig_info,
                                today,
                            );
                            let qack_on = self.config.pota_qso.effective_quick_ack();
                            let mut log_entry: Option<QsoLogEntry> = None;
                            let mut completed_info: Option<(String, bool, bool)> = None;
                            let mut awaiting_rr73_peer: Option<String> = None;
                            if let Some(active) = &mut self.pota_qso.active {
                                if crate::pota_qso::same_station_callsign(&active.peer_call, &src) {
                                    if !extracted_grid.is_empty() {
                                        active.their_grid = extracted_grid.clone();
                                    }
                                    if !extracted_sig.is_empty() && !extracted_sig_info.is_empty() {
                                        active.their_sig = extracted_sig.clone();
                                        active.their_sig_info = extracted_sig_info.clone();
                                    }
                                    if let Some(s_rep) = qso_their_snr {
                                        active.rst_rcvd = format!("{s_rep:+}");
                                    }
                                    if active.rst_sent.is_empty() {
                                        if let Some(s_meas) = snr_db {
                                            active.rst_sent = format!("{s_meas:+.0}");
                                        }
                                    }
                                    let is_completion = tunext_thanks_us
                                        || matches!(qso_stage.as_str(), "REXCH" | "TU")
                                        || (qso_stage == "TUNEXT"
                                            && (eff_role == crate::pota_qso::FieldQsoRole::Activator
                                                || qack_on))
                                        || (eff_role == crate::pota_qso::FieldQsoRole::Hunter
                                            && qso_stage == "EXCH"
                                            && qack_on);
                                    if !qack_on
                                        && eff_role == crate::pota_qso::FieldQsoRole::Hunter
                                        && !tunext_thanks_us
                                        && matches!(qso_stage.as_str(), "EXCH" | "TUNEXT")
                                    {
                                        awaiting_rr73_peer = Some(active.peer_call.clone());
                                    }
                                    if is_completion
                                        && self.config.pota_qso.auto_log_on_ack
                                        && !active.auto_logged
                                        && !already_logged_today
                                    {
                                        active.auto_logged = true;
                                        let submode = if active.gear.starts_with('N')
                                            || active.gear.eq_ignore_ascii_case("G0")
                                            || gear.starts_with('N')
                                            || gear.eq_ignore_ascii_case("G0")
                                        {
                                            "OHF500".to_owned()
                                        } else {
                                            "OHF2800".to_owned()
                                        };
                                        let comment = if !active.their_sig_info.is_empty() {
                                            format!(
                                                "{} {} (Fast-QSO)",
                                                if active.their_sig.is_empty() {
                                                    "REF"
                                                } else {
                                                    active.their_sig.as_str()
                                                },
                                                active.their_sig_info
                                            )
                                        } else {
                                            "Fast-QSO".to_owned()
                                        };
                                        log_entry = Some(QsoLogEntry {
                                            call: active.peer_call.clone(),
                                            utc: Utc::now(),
                                            freq_hz: cur_rf_hz,
                                            submode,
                                            rst_sent: if active.rst_sent.is_empty() {
                                                snr_db
                                                    .map(|v| format!("{v:+.0}"))
                                                    .unwrap_or_else(|| "+00".into())
                                            } else {
                                                active.rst_sent.clone()
                                            },
                                            rst_rcvd: if active.rst_rcvd.is_empty() {
                                                "+00".into()
                                            } else {
                                                active.rst_rcvd.clone()
                                            },
                                            gridsquare: active.their_grid.clone(),
                                            comment,
                                            my_call: my_call.clone(),
                                            my_grid: self.config.grid.trim().to_owned(),
                                            my_sig: self.config.pota_qso.effective_my_sig(),
                                            my_sig_info: cur_my_ref.clone(),
                                            sig: if active.their_sig_info.is_empty() {
                                                String::new()
                                            } else {
                                                active.their_sig.clone()
                                            },
                                            sig_info: if active.their_sig.is_empty() {
                                                String::new()
                                            } else {
                                                active.their_sig_info.clone()
                                            },
                                        });
                                    }
                                    if is_completion {
                                        let skipped_dupe =
                                            already_logged_today && !active.auto_logged;
                                        completed_info = Some((
                                            active.peer_call.clone(),
                                            skipped_dupe,
                                            active.auto_logged,
                                        ));
                                    }
                                }
                            }
                            if let Some(peer_rr73) = awaiting_rr73_peer {
                                self.pota_qso.clear_hunter_standby();
                                self.pota_qso.hunter_awaiting_rr73_for = peer_rr73;
                            }
                            if let Some((comp_call, was_dupe, did_auto_log)) = completed_info {
                                self.pota_qso.clear_hunter_standby();
                                self.pota_qso.activator_cooldown_until = None;
                                self.pota_qso.last_completed_call = comp_call;
                                self.pota_qso.last_completed_was_dupe = was_dupe;
                                self.pota_qso.last_completed_auto_logged = did_auto_log;
                            }
                            if let Some(entry) = log_entry {
                                let logged_call = entry.call.clone();
                                self.qso_log.push(entry.clone());
                                self.pota_qso.last_auto_logged = Some(entry.clone());
                                self.pending_auto_logs.push(entry);
                                self.pota_qso.remove_from_pileup(&logged_call);
                                self.pota_qso
                                    .refresh_dupes(&self.qso_log, cur_band, &cur_my_ref, today);
                                let stats = crate::pota_qso::compute_activation_stats(
                                    &self.qso_log,
                                    &self.config.pota_qso,
                                    today,
                                );
                                let prog = if stats.target_qsos > 0 {
                                    format!(" ({}/{})", stats.unique_calls_today, stats.target_qsos)
                                } else {
                                    String::new()
                                };
                                self.set_last_notice(format!(
                                    "Auto-logged QSO with {logged_call}{prog} — click Undo to remove."
                                ));
                            }
                        }
                    }
                }
                if !shared_channel_only && !talkgroup_chat {
                    if self.qso_feed.len() >= MAX_QSO_FEED {
                        self.qso_feed.pop_front();
                    }
                    self.qso_feed.push_back(QsoFeedItem {
                        utc: Utc::now(),
                        src,
                        dst,
                        carrier_hz: eff_carrier,
                        rf_freq_hz: eff_rf_hz,
                        gear,
                        snr_db,
                        text,
                        addressed_to_us,
                    });
                }
            }
            ServerEvent::BeaconRx {
                src,
                grid,
                pwr_dbm,
                caps_names,
                gear,
                snr_db,
                evm_db,
                carrier_hz,
                rf_freq_hz,
                ..
            } => {
                self.upsert_heard(
                    &src,
                    snr_db.unwrap_or(0.0),
                    evm_db.unwrap_or(0.0),
                    carrier_hz.unwrap_or(1500.0),
                    rf_freq_hz,
                    &gear,
                    &grid,
                    &caps_names,
                    "BEACON",
                );
                if self.qso_feed.len() >= MAX_QSO_FEED {
                    self.qso_feed.pop_front();
                }
                let bw_lbl = if gear.eq_ignore_ascii_case("G0") {
                    "500 Hz"
                } else {
                    "Wide"
                };
                let grid_s = if grid.is_empty() {
                    String::new()
                } else {
                    format!(" {grid}")
                };
                let caps_s = if caps_names.is_empty() {
                    String::new()
                } else {
                    format!(" · caps: {}", caps_names.join(","))
                };
                let bcn_carrier = carrier_hz.unwrap_or(1500.0);
                let bcn_rf_hz = rf_freq_hz
                    .filter(|f| f.is_finite() && *f >= 100_000.0)
                    .or_else(|| {
                        self.link_status.as_ref().and_then(|s| {
                            s.dial_freq_hz
                                .filter(|d| d.is_finite() && *d >= 100_000.0)
                                .map(|d| d + bcn_carrier as f64)
                        })
                    });
                self.qso_feed.push_back(QsoFeedItem {
                    utc: Utc::now(),
                    src,
                    dst: "BEACON".into(),
                    carrier_hz: bcn_carrier,
                    rf_freq_hz: bcn_rf_hz,
                    gear,
                    snr_db,
                    text: format!(
                        "Beacon ({bw_lbl}){grid_s} {} dBm{caps_s}",
                        pwr_dbm.unwrap_or(0),
                    ),
                    addressed_to_us: false,
                });
            }
            ServerEvent::FileRx {
                phase,
                name,
                size,
                sha256,
                bytes_rx,
                path,
                sha_ok,
                peer,
                error,
                ..
            } => {
                let fname = name.unwrap_or_else(|| "incoming.bin".into());
                let pstr = peer.unwrap_or_else(|| "PEER".into());
                if phase == "start" {
                    // Defense-in-depth if a prior incoming transfer was replaced without an
                    // explicit abort event (e.g. older daemon after a lost peer TX-abort frame).
                    for prev in self
                        .transfers
                        .iter_mut()
                        .filter(|t| t.dir == TransferDir::Incoming && !t.done)
                    {
                        prev.done = true;
                        prev.completed_utc.get_or_insert_with(Utc::now);
                        prev.sha_ok = None;
                        prev.error = Some("Replaced by new transfer".into());
                    }
                    let id = self.next_transfer_id;
                    self.next_transfer_id += 1;
                    self.transfers.push(FileTransferItem {
                        id,
                        dir: TransferDir::Incoming,
                        name: fname.clone(),
                        peer: pstr.clone(),
                        size: size.unwrap_or(0),
                        bytes_done: 0,
                        sha256: sha256.unwrap_or_default(),
                        sha_ok: None,
                        path: None,
                        done: false,
                        error: None,
                        started_utc: Utc::now(),
                        completed_utc: None,
                    });
                    self.push_chat(
                        "FILE",
                        format!("Incoming file '{fname}' ({} B) from {pstr}", size.unwrap_or(0)),
                        false,
                        true,
                    );
                } else if let Some(item) = self
                    .transfers
                    .iter_mut()
                    .rev()
                    .find(|t| t.dir == TransferDir::Incoming && !t.done)
                {
                    if let Some(b) = bytes_rx {
                        item.bytes_done = b;
                    }
                    if phase == "complete" {
                        item.bytes_done = item.size;
                        item.done = true;
                        item.completed_utc.get_or_insert_with(Utc::now);
                        item.sha_ok = sha_ok;
                        item.path = path.clone();
                        let tag = if sha_ok.unwrap_or(false) { "SHA-256 PASS" } else { "SHA-256 FAIL" };
                        self.push_chat(
                            "FILE",
                            format!("Received '{fname}' ({tag}) -> {}", path.unwrap_or_default()),
                            false,
                            true,
                        );
                    } else if phase == "error" {
                        item.done = true;
                        item.completed_utc.get_or_insert_with(Utc::now);
                        item.sha_ok = None;
                        let reason = error.unwrap_or_else(|| "File RX error".into());
                        item.error = Some(reason.clone());
                        self.push_chat(
                            "FILE",
                            format!("File RX error: {reason}"),
                            false,
                            true,
                        );
                    } else if phase == "aborted" {
                        item.done = true;
                        item.completed_utc.get_or_insert_with(Utc::now);
                        item.sha_ok = None;
                        let reason = error.unwrap_or_else(|| "Aborted".into());
                        item.error = Some(reason.clone());
                        self.push_chat(
                            "FILE",
                            format!("Aborted incoming file '{fname}' ({reason})"),
                            false,
                            true,
                        );
                    }
                }
            }
            ServerEvent::WinlinkStatus {
                client_connected,
                buffer_bytes,
                ..
            } => {
                self.winlink_connected = client_connected;
                self.winlink_buffer_bytes = buffer_bytes;
            }
            ServerEvent::DaemonAlert {
                level,
                code,
                message,
            } => {
                let now_alert = Instant::now();
                let is_audio_code = matches!(
                    code.as_str(),
                    "rx_audio_stall" | "rx_audio_silent" | "tx_audio_error"
                );
                if is_audio_code {
                    let already_emitted_by_status = self
                        .recent_link_audio_alerts
                        .get(&code)
                        .is_some_and(|&t| {
                            now_alert.saturating_duration_since(t) < Duration::from_secs(5)
                        });
                    if already_emitted_by_status {
                        self.recent_link_audio_alerts.remove(&code);
                        return;
                    }
                    self.recent_daemon_audio_alerts.insert(code, now_alert);
                }
                self.set_last_notice(format!("[{level}] {message}"));
                self.push_chat("ALERT", message, false, true);
            }
            ServerEvent::StreamResumeReq { stream_id, rx_offset } => {
                self.push_chat(
                    "SYSTEM",
                    format!("Peer requested STREAM_RESUME on stream #{stream_id} at offset {rx_offset} B"),
                    false,
                    true,
                );
            }
            ServerEvent::StreamTxDone {
                stream_id,
                transfer_id,
                ..
            } => {
                if stream_id == StreamId::File as u8 {
                    if let Some(card_id) = self.stream2_daemon_tids.remove(&transfer_id) {
                        if let Some(tx) = self
                            .transfers
                            .iter_mut()
                            .find(|t| t.id == card_id && t.dir == TransferDir::Outgoing && !t.done && t.error.is_none())
                        {
                            tx.bytes_done = tx.size;
                            tx.done = true;
                            tx.completed_utc.get_or_insert_with(Utc::now);
                        }
                    }
                }
            }
            ServerEvent::StreamAbort {
                stream_id,
                side,
                by,
            } => {
                if stream_id == StreamId::File as u8 {
                    let target_dir = if side.eq_ignore_ascii_case("rx") {
                        TransferDir::Incoming
                    } else {
                        TransferDir::Outgoing
                    };
                    let reason = if by.eq_ignore_ascii_case("peer") {
                        "Aborted by peer"
                    } else {
                        "Aborted by operator"
                    };
                    // The daemon drops the whole Stream #2 queue in that direction, so every
                    // unfinished card is aborted, not just one. (An incoming abort normally
                    // arrives first as `FILE_RX phase="aborted"`, leaving nothing to mark here.)
                    let mut names = Vec::new();
                    if target_dir == TransferDir::Outgoing {
                        self.clear_stream2_tracking();
                    }
                    for item in self
                        .transfers
                        .iter_mut()
                        .filter(|t| t.dir == target_dir && !t.done)
                    {
                        item.done = true;
                        item.completed_utc.get_or_insert_with(Utc::now);
                        item.sha_ok = None;
                        item.error = Some(reason.to_owned());
                        names.push(item.name.clone());
                    }
                    let dir_lbl = if target_dir == TransferDir::Outgoing {
                        "outgoing"
                    } else {
                        "incoming"
                    };
                    for name in names {
                        self.push_chat(
                            "FILE",
                            format!("Aborted {dir_lbl} file '{name}' ({reason})"),
                            target_dir == TransferDir::Outgoing,
                            true,
                        );
                    }
                }
            }
            ServerEvent::DgramAck {
                src,
                seq,
                ok,
                snr_db,
                evm_db,
                rec_gear,
            } => {
                if ok {
                    self.push_chat(
                        "ACK",
                        format!(
                            "Quick ACK from {src} (seq={seq}, SNR={:+.1} dB{})",
                            snr_db.unwrap_or(0.0),
                            rec_gear
                                .as_deref()
                                .map(|g| format!(", rec={g}"))
                                .unwrap_or_default()
                        ),
                        false,
                        true,
                    );
                } else {
                    self.push_chat(
                        "ACK",
                        format!("No ACK from {src} (seq={seq}) — not acknowledged or canceled"),
                        false,
                        true,
                    );
                }
                if self.recent_dgram_acks.len() >= 32 {
                    self.recent_dgram_acks.pop_front();
                }
                self.recent_dgram_acks.push_back(CachedDgramAck {
                    epoch: self.conn_epoch,
                    seq,
                    src: src.clone(),
                    ok,
                    snr_db,
                    evm_db,
                    rec_gear: rec_gear.clone(),
                });
                self.apply_dgram_ack_to_active(&src, seq, ok, snr_db, evm_db, rec_gear);
            }
            ServerEvent::SpotRx(_) => {}
            ServerEvent::TalkgroupRx {
                group,
                orig,
                via,
                hop,
                seq,
                gear,
                snr_db,
                carrier_hz,
                rf_freq_hz,
                text,
            } => {
                if self.talkgroup_feed.len() >= MAX_TALKGROUP_HISTORY {
                    self.talkgroup_feed.pop_front();
                }
                self.talkgroup_feed.push_back(TalkgroupMessage {
                    ts: Utc::now(),
                    group: group.clone(),
                    orig: orig.clone(),
                    via: via.clone(),
                    hop,
                    seq,
                    gear: gear.clone(),
                    snr_db,
                    outgoing: false,
                    text: text.clone(),
                });
                let heard_call = via.as_deref().unwrap_or(&orig);
                self.upsert_heard(
                    heard_call,
                    snr_db.unwrap_or(0.0),
                    0.0,
                    carrier_hz.unwrap_or(1_500.0),
                    rf_freq_hz,
                    &gear,
                    "",
                    &[],
                    if hop > 0 { "RELAY" } else { "GROUP" },
                );
            }
            ServerEvent::BulletinRx {
                phase,
                bid,
                orig,
                dst,
                title,
                total_blocks,
                received_blocks,
                missing_blocks,
                want_header,
                total_bytes,
                sha256_hex,
                sha_ok,
                data_b64,
                requester,
                snr_db,
                error,
            } => {
                self.apply_bulletin_event(
                    phase,
                    bid,
                    orig,
                    dst,
                    title,
                    total_blocks,
                    received_blocks,
                    missing_blocks,
                    want_header,
                    total_bytes,
                    sha256_hex,
                    sha_ok,
                    data_b64,
                    requester,
                    snr_db,
                    error,
                );
            }
            ServerEvent::QsyState {
                phase,
                qid,
                peer,
                from_hz,
                to_hz,
                from_band,
                to_band,
                is_cross_band,
                narrow,
                fallback_sec,
                requires_confirm,
                advisory,
                reason,
            } => {
                let mode_tag = if narrow { "500 Hz Narrow" } else { "Wide" };
                let msg = match phase.as_str() {
                    "incoming_request" => {
                        if requires_confirm {
                            self.pending_qsy = Some(PendingQsyPrompt {
                                qid,
                                peer: peer.clone(),
                                from_hz,
                                to_hz,
                                from_band: from_band.clone(),
                                to_band: to_band.clone(),
                                is_cross_band,
                                narrow,
                                fallback_sec,
                                advisory: advisory.clone(),
                                reason: reason.clone(),
                            });
                        }
                        let xb = if is_cross_band { " [CROSS-BAND]" } else { "" };
                        format!(
                            "Incoming QSY from {peer}: {:.4} -> {:.4} MHz ({mode_tag}){xb} — accept or decline.",
                            from_hz / 1e6,
                            to_hz / 1e6
                        )
                    }
                    "proposed" => format!(
                        "Proposed QSY to {peer}: {:.4} -> {:.4} MHz ({mode_tag}, fallback {fallback_sec}s)",
                        from_hz / 1e6,
                        to_hz / 1e6
                    ),
                    "accepted" => {
                        self.pending_qsy = None;
                        format!(
                            "Accepted QSY with {peer}: tuning {:.4} -> {:.4} MHz...",
                            from_hz / 1e6,
                            to_hz / 1e6
                        )
                    }
                    "probing" => {
                        self.pending_qsy = None;
                        format!(
                            "Probing {peer} on {:.4} MHz (rollback to {:.4} MHz in {fallback_sec}s if no reply)...",
                            to_hz / 1e6,
                            from_hz / 1e6
                        )
                    }
                    "committed" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY committed with {peer} on {:.4} MHz!",
                            to_hz / 1e6
                        )
                    }
                    "rolled_back" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY rolled back to {:.4} MHz ({}).",
                            from_hz / 1e6,
                            reason.as_deref().unwrap_or("fallback")
                        )
                    }
                    "rejected" => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY to {:.4} MHz rejected ({}).",
                            to_hz / 1e6,
                            reason.as_deref().unwrap_or("declined")
                        )
                    }
                    "cancelled" => {
                        self.pending_qsy = None;
                        format!("Coordinated QSY to {:.4} MHz cancelled.", to_hz / 1e6)
                    }
                    _ => {
                        self.pending_qsy = None;
                        format!(
                            "Coordinated QSY failed ({}).",
                            reason.as_deref().unwrap_or("error")
                        )
                    }
                };
                self.set_last_notice(msg.clone());
                self.push_chat("QSY", msg, false, true);
            }
            ServerEvent::OhfdRx {
                ts_utc,
                tier,
                full_callsign,
                grid,
                power_dbm,
                seq,
                schema,
                payload,
                carrier_hz,
                rf_freq_hz,
                snr_2500_db,
                drift_hz_per_min,
                decoder_stage,
                raw_hex,
                ..
            } => {
                let rec = OhfdRxRecord {
                    ts_utc,
                    tier,
                    full_callsign,
                    grid,
                    power_dbm,
                    seq,
                    schema,
                    payload,
                    carrier_hz,
                    rf_freq_hz,
                    snr_2500_db,
                    drift_hz_per_min,
                    decoder_stage,
                    raw_hex,
                };
                let bw = match rec.tier.as_str() {
                    "OHFD30" => 50.0,
                    "OHFD60" => 25.0,
                    _ => 12.5,
                };
                self.ohfd_waterfall.push_tag(
                    rec.carrier_hz,
                    bw,
                    format!("{} {} {:+.0}dB", rec.tier, rec.full_callsign, rec.snr_2500_db),
                );
                let summary = format!("OHFD RX: {}", rec.short_summary());
                if self.ohfd_rx_log.len() >= 200 {
                    self.ohfd_rx_log.pop_front();
                }
                if self.ohfd_hop.active
                    && self.ohfd_hop.phase != crate::ohfd_hop::OhfdHopPhase::Settling
                {
                    let rx_band = rec
                        .rf_freq_hz
                        .map(crate::adif::freq_to_band)
                        .filter(|b| !b.is_empty());
                    if let (Some(rb), Some(cb)) = (rx_band, self.ohfd_hop.current_band.as_deref()) {
                        if rb.eq_ignore_ascii_case(cb) {
                            self.ohfd_hop.rx_decodes_this_dwell =
                                self.ohfd_hop.rx_decodes_this_dwell.saturating_add(1);
                        }
                    }
                }
                self.ohfd_rx_log.push_back(rec);
                self.set_last_notice(summary);
            }
            ServerEvent::OhfdTx {
                tx_id,
                phase,
                ts_utc,
                completed_utc,
                tier,
                full_callsign,
                grid,
                power_dbm,
                tx_backoff_db,
                seq,
                schema,
                payload,
                tone0_hz,
                dial_freq_hz,
                rf_freq_hz,
                duration_sec,
                reason,
            } => {
                self.upsert_ohfd_tx(OhfdTxRecord {
                    conn_epoch: self.conn_epoch,
                    tx_id,
                    state: phase,
                    ts_utc,
                    completed_utc,
                    tier,
                    full_callsign,
                    grid,
                    power_dbm,
                    tx_backoff_db,
                    seq,
                    schema,
                    payload,
                    tone0_hz,
                    dial_freq_hz,
                    rf_freq_hz,
                    duration_sec,
                    reason,
                    source: None,
                });
            }
            ServerEvent::OhfdWaterfallRow {
                center_hz,
                span_hz,
                row_sec,
                bins_u8,
            } => {
                self.ohfd_waterfall
                    .push_row(center_hz, span_hz, row_sec, &bins_u8);
            }
        }
    }

    /// Destination group of a known bulletin from `orig` (for default fill-request targets).
    pub fn bulletin_dst(&self, orig: &str, bid: u16) -> Option<String> {
        let o = orig.trim().to_ascii_uppercase();
        self.bulletins
            .iter()
            .rev()
            .find(|b| b.bid == bid && b.orig == o && !b.dst.trim().is_empty())
            .map(|b| b.dst.clone())
    }

    /// Originator of the bulletin with `bid`, if exactly one known bulletin has that bid.
    /// Return human-readable names of any startup-only Setup settings modified since the
    /// currently running managed `ohf-modemd` daemon was started (empty when offline, remote,
    /// or only live-applied settings were changed).
    pub fn pending_restart_settings(&self) -> Vec<&'static str> {
        if !matches!(
            self.conn_state,
            ConnectionState::Connected { managed: true, .. }
        ) {
            return Vec::new();
        }
        let Some(launched) = &self.launched_config else {
            return Vec::new();
        };
        crate::config::restart_required_settings_diff(launched, &self.config)
    }

    /// Look up heard peer `SIG` / `SIG_INFO` from Fast-QSO pileup or active QSO state (matching
    /// by station callsign) so TUI manual logging (`l` / `/log`) records P2P / S2S refs like GUI.
    pub fn heard_fast_qso_sig_for_call(&self, call: &str) -> (String, String) {
        if let Some(pe) = self
            .pota_qso
            .pileup
            .iter()
            .find(|p| crate::pota_qso::same_station_callsign(&p.call, call) && !p.sig_info.trim().is_empty())
        {
            let sig = if pe.sig.trim().is_empty() {
                crate::pota_qso::infer_sig_from_ref(&pe.sig_info)
                    .unwrap_or("")
                    .to_owned()
            } else {
                pe.sig.trim().to_ascii_uppercase()
            };
            if !sig.is_empty() {
                return (sig, pe.sig_info.trim().to_ascii_uppercase());
            }
        }
        if let Some(a) = &self.pota_qso.active {
            if crate::pota_qso::same_station_callsign(&a.peer_call, call)
                && !a.their_sig_info.trim().is_empty()
            {
                let sig = if a.their_sig.trim().is_empty() {
                    crate::pota_qso::infer_sig_from_ref(&a.their_sig_info)
                        .unwrap_or("")
                        .to_owned()
                } else {
                    a.their_sig.trim().to_ascii_uppercase()
                };
                if !sig.is_empty() {
                    return (sig, a.their_sig_info.trim().to_ascii_uppercase());
                }
            }
        }
        (String::new(), String::new())
    }

    /// Reconcile `pota_qso.active.phase` against a `LinkStatus` snapshot (only transitioning to
    /// `Failed` on genuine terminal failure states, never on intermediate `tx_history` rows).
    pub(crate) fn reconcile_active_fast_qso_from_status(&mut self, st: &LinkStatus, cur_epoch: u64) {
        let Some(active) = &mut self.pota_qso.active else {
            return;
        };
        if active.submit_epoch != cur_epoch {
            return;
        }
        let Some(seq) = active.tx_seq else {
            return;
        };
        if matches!(
            active.phase,
            crate::pota_qso::FastQsoAckPhase::Acked { .. }
                | crate::pota_qso::FastQsoAckPhase::NoAck { .. }
                | crate::pota_qso::FastQsoAckPhase::Failed { .. }
        ) {
            return;
        }
        if let Some(p) = st
            .tx_pending
            .iter()
            .find(|p| p.seq == seq && p.kind.starts_with("DGRAM"))
        {
            if p.state == "sending" {
                active.phase = crate::pota_qso::FastQsoAckPhase::Transmitting { seq };
            } else if !matches!(
                active.phase,
                crate::pota_qso::FastQsoAckPhase::WaitingAck { .. }
            ) {
                active.phase = crate::pota_qso::FastQsoAckPhase::Queued { seq };
            }
            return;
        }
        let max_attempts = active.max_retries.saturating_add(1);
        let sent_cnt = st
            .tx_history
            .iter()
            .filter(|x| {
                x.seq == seq
                    && x.kind.starts_with("DGRAM")
                    && matches!(x.state.as_str(), "sent" | "done")
            })
            .count();
        let mut clear_cooldowns_on_fail = false;
        if let Some(h) = st
            .tx_history
            .iter()
            .rev()
            .find(|h| h.seq == seq && h.kind.starts_with("DGRAM"))
        {
            if matches!(h.state.as_str(), "sent" | "done") {
                if active.ack_requested {
                    let attempt = sent_cnt.clamp(1, max_attempts as usize) as u8;
                    active.phase = crate::pota_qso::FastQsoAckPhase::WaitingAck {
                        seq,
                        attempt,
                        max_attempts,
                    };
                } else {
                    active.phase = crate::pota_qso::FastQsoAckPhase::Idle;
                }
            } else if matches!(
                h.state.as_str(),
                "expired" | "canceled" | "failed" | "blocked" | "aborted"
            ) {
                active.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                    reason: if h.reason.is_empty() {
                        h.state.clone()
                    } else {
                        h.reason.clone()
                    },
                };
                clear_cooldowns_on_fail = true;
            }
            // Intermediate history entries ("queued", "waiting", "sending") are non-terminal:
            // keep current phase until the burst reaches "sent" or a genuine terminal failure.
        }
        if clear_cooldowns_on_fail {
            self.pota_qso.clear_hunter_standby();
            self.pota_qso.activator_cooldown_until = None;
        }
    }

    /// Apply a `DGRAM_ACK` event (live or replayed from `recent_dgram_acks`) to `pota_qso.active`,
    /// using base-callsign matching (ignoring `-SSID` differences such as `-0`) and guarded
    /// against duplicate auto-ADIF entries.
    pub(crate) fn apply_dgram_ack_to_active(
        &mut self,
        src: &str,
        seq: u16,
        ok: bool,
        snr_db: Option<f32>,
        evm_db: Option<f32>,
        rec_gear: Option<String>,
    ) {
        let mut auto_entry: Option<QsoLogEntry> = None;
        let mut notice_msg: Option<String> = None;
        let dial_hz = self.link_status.as_ref().and_then(|s| s.dial_freq_hz);
        let manual_hz = self.config.manual_freq_hz;
        let cur_my_sig = self.config.pota_qso.effective_my_sig();
        let cur_my_ref = self.config.pota_qso.effective_my_sig_info();
        let today = Utc::now().date_naive();

        let existing_dupe = self.pota_qso.active.as_ref().is_some_and(|a| {
            let rf = crate::adif::effective_rf_freq_hz(dial_hz, manual_hz, a.carrier_hz);
            let band = rf.map(crate::adif::freq_to_band).unwrap_or("");
            crate::pota_qso::is_dupe_qso_with_peer_ref(
                &self.qso_log,
                &a.peer_call,
                band,
                &cur_my_ref,
                &a.their_sig_info,
                today,
            )
        });
        let mut start_hunter_standby_for: Option<String> = None;
        let mut completed_after_ack: Option<(String, bool, bool)> = None;
        let mut clear_standby_on_no_ack = false;
        let eff_role = self.config.pota_qso.effective_role();

        if let Some(active) = &mut self.pota_qso.active {
            let seq_matches = active.tx_seq == Some(seq);
            let peer_matches = src.is_empty()
                || crate::pota_qso::same_base_callsign(&active.peer_call, src);
            if seq_matches && peer_matches {
                if ok {
                    active.phase = crate::pota_qso::FastQsoAckPhase::Acked {
                        seq,
                        snr_db,
                        evm_db,
                        rec_gear,
                    };
                    if active.rst_rcvd.is_empty() {
                        if let Some(s_rep) = snr_db {
                            active.rst_rcvd = format!("{s_rep:+.0}");
                        }
                    }
                    let is_final_turn = match eff_role {
                        crate::pota_qso::FieldQsoRole::Activator => {
                            matches!(active.stage.as_str(), "EXCH" | "REXCH" | "TU" | "TUNEXT")
                        }
                        crate::pota_qso::FieldQsoRole::Hunter => {
                            matches!(active.stage.as_str(), "REXCH" | "TU" | "TUNEXT")
                        }
                    };
                    if !is_final_turn && eff_role == crate::pota_qso::FieldQsoRole::Hunter {
                        start_hunter_standby_for = Some(active.peer_call.clone());
                    }
                    if is_final_turn
                        && self.config.pota_qso.auto_log_on_ack
                        && !active.auto_logged
                        && !existing_dupe
                    {
                        active.auto_logged = true;
                        let rf_hz = crate::adif::effective_rf_freq_hz(
                            dial_hz,
                            manual_hz,
                            active.carrier_hz,
                        );
                        let submode = if active.gear.starts_with('N')
                            || active.gear.eq_ignore_ascii_case("G0")
                        {
                            "OHF500".to_owned()
                        } else {
                            "OHF2800".to_owned()
                        };
                        let pair_sig = if !active.their_sig.is_empty()
                            && !active.their_sig_info.is_empty()
                        {
                            (active.their_sig.clone(), active.their_sig_info.clone())
                        } else {
                            (String::new(), String::new())
                        };
                        let comment = if !pair_sig.1.is_empty() {
                            format!("{} {} (Quick-ACK)", pair_sig.0, pair_sig.1)
                        } else if self.config.pota_qso.mode
                            == crate::pota_qso::FieldQsoMode::Contest
                            && !self.config.pota_qso.raw_my_ref().is_empty()
                        {
                            format!(
                                "Contest {} (Quick-ACK)",
                                self.config.pota_qso.raw_my_ref()
                            )
                        } else {
                            "Quick-ACK QSO".to_owned()
                        };
                        auto_entry = Some(QsoLogEntry {
                            call: active.peer_call.clone(),
                            utc: Utc::now(),
                            freq_hz: rf_hz,
                            submode,
                            rst_sent: if active.rst_sent.is_empty() {
                                "+00".into()
                            } else {
                                active.rst_sent.clone()
                            },
                            rst_rcvd: if active.rst_rcvd.is_empty() {
                                "+00".into()
                            } else {
                                active.rst_rcvd.clone()
                            },
                            gridsquare: active.their_grid.clone(),
                            comment,
                            my_call: self.config.callsign.trim().to_ascii_uppercase(),
                            my_grid: self.config.grid.trim().to_owned(),
                            my_sig: cur_my_sig.clone(),
                            my_sig_info: cur_my_ref.clone(),
                            sig: pair_sig.0,
                            sig_info: pair_sig.1,
                        });
                    } else {
                        notice_msg = Some(format!(
                            "Quick ACK from {} ({:+.0} dB){}",
                            active.peer_call,
                            snr_db.unwrap_or(0.0),
                            if !is_final_turn {
                                " — copied! Stand by in queue."
                            } else if active.auto_logged || existing_dupe {
                                " — QSO complete (dupe, already logged today)."
                            } else {
                                " — QSO complete (Auto-Log off)."
                            }
                        ));
                    }
                    if is_final_turn {
                        let skipped_dupe = existing_dupe && !active.auto_logged;
                        completed_after_ack = Some((
                            active.peer_call.clone(),
                            skipped_dupe,
                            active.auto_logged,
                        ));
                    }
                } else {
                    active.phase = crate::pota_qso::FastQsoAckPhase::NoAck { seq };
                    clear_standby_on_no_ack = true;
                    notice_msg = Some(format!(
                        "Turn to {} (seq={seq}) was not acknowledged or was canceled.",
                        active.peer_call
                    ));
                }
            }
        }
        if clear_standby_on_no_ack {
            self.pota_qso.clear_hunter_standby();
        }
        if let Some(peer) = start_hunter_standby_for {
            let now = Instant::now();
            self.pota_qso.hunter_standby_peer = peer;
            self.pota_qso.hunter_standby_started = Some(now);
            self.pota_qso.hunter_standby_until = Some(
                now + Duration::from_secs(crate::pota_qso::HUNTER_QACK_STANDBY_SECS),
            );
            self.pota_qso.hunter_standby_working_other = None;
            self.pota_qso.hunter_early_unlock_reason = None;
        }
        if let Some((comp_call, was_dupe, did_auto_log)) = completed_after_ack {
            self.pota_qso.clear_hunter_standby();
            self.pota_qso.activator_cooldown_until = None;
            self.pota_qso.last_completed_call = comp_call;
            self.pota_qso.last_completed_was_dupe = was_dupe;
            self.pota_qso.last_completed_auto_logged = did_auto_log;
        }
        if let Some(entry) = auto_entry {
            let logged_call = entry.call.clone();
            let band = entry
                .freq_hz
                .map(crate::adif::freq_to_band)
                .unwrap_or("");
            self.qso_log.push(entry.clone());
            self.pota_qso.last_auto_logged = Some(entry.clone());
            self.pending_auto_logs.push(entry);
            self.pota_qso.remove_from_pileup(&logged_call);
            self.pota_qso
                .refresh_dupes(&self.qso_log, band, &cur_my_ref, today);
            let stats = crate::pota_qso::compute_activation_stats(
                &self.qso_log,
                &self.config.pota_qso,
                today,
            );
            let prog = if stats.target_qsos > 0 {
                let done = if stats.activated { " ACTIVATED!" } else { "" };
                format!(" ({}/{}{done})", stats.unique_calls_today, stats.target_qsos)
            } else {
                String::new()
            };
            self.set_last_notice(format!(
                "ACKed & auto-logged {logged_call}{prog} — Undo available."
            ));
        } else if let Some(msg) = notice_msg {
            self.set_last_notice(msg);
        }
    }

    pub fn bulletin_unique_orig(&self, bid: u16) -> Option<String> {
        let mut origs: Vec<&str> = self
            .bulletins
            .iter()
            .filter(|b| b.bid == bid)
            .map(|b| b.orig.as_str())
            .collect();
        origs.sort_unstable();
        origs.dedup();
        match origs.as_slice() {
            [one] => Some((*one).to_owned()),
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_bulletin_event(
        &mut self,
        phase: String,
        bid: u16,
        orig: String,
        dst: String,
        title: String,
        total_blocks: u16,
        received_blocks: u16,
        missing_blocks: Vec<u16>,
        want_header: bool,
        total_bytes: u32,
        sha256_hex: Option<String>,
        sha_ok: Option<bool>,
        data_b64: Option<String>,
        requester: Option<String>,
        snr_db: Option<f32>,
        error: Option<String>,
    ) {
        let orig_up = orig.trim().to_ascii_uppercase();
        if phase == "fill_req" {
            let req_call = requester.clone().unwrap_or_else(|| "UNKNOWN".into());
            if let Some(item) = self
                .bulletins
                .iter_mut()
                .find(|b| b.bid == bid && (orig_up.is_empty() || b.orig == orig_up))
            {
                if !item.pending_fill_requesters.contains(&req_call) {
                    item.pending_fill_requesters.push(req_call.clone());
                }
                for m in &missing_blocks {
                    if !item.pending_fill_blocks.contains(m) {
                        item.pending_fill_blocks.push(*m);
                    }
                }
                item.pending_fill_blocks.sort_unstable();
                item.want_header |= want_header;
                item.updated_at = Utc::now();
            }
            self.set_last_notice(format!(
                "Bulletin fill request from {req_call} for bid={bid} ({} missing blk{})",
                missing_blocks.len(),
                if want_header { " + hdr" } else { "" }
            ));
            return;
        }

        let is_outgoing = phase == "tx_started";
        let mut saved_path: Option<String> = None;
        let mut preview_text: Option<String> = None;
        if phase == "complete" {
            if let Some(ref b64) = data_b64 {
                if let Ok(bytes) = B64.decode(b64) {
                    if let Ok(s) = std::str::from_utf8(&bytes) {
                        let snippet: String = s.chars().take(400).collect();
                        preview_text = Some(snippet);
                    }
                    if sha_ok != Some(false) {
                        let safe_orig: String = orig_up
                            .chars()
                            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
                            .collect();
                        let safe_title: String = if title.trim().is_empty() {
                            "bulletin.bin".into()
                        } else {
                            title
                                .trim()
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                                        c
                                    } else {
                                        '_'
                                    }
                                })
                                .take(48)
                                .collect()
                        };
                        let dir = PathBuf::from(&self.config.rx_dir).join("bulletins");
                        if fs::create_dir_all(&dir).is_ok() {
                            let fname = format!("{safe_orig}_{bid}_{safe_title}");
                            let path = dir.join(fname);
                            if fs::write(&path, &bytes).is_ok() {
                                saved_path = Some(path.to_string_lossy().into_owned());
                            }
                        }
                    }
                }
            }
            let tag = match sha_ok {
                Some(true) => "SHA OK",
                Some(false) => "SHA MISMATCH",
                None => "DONE",
            };
            self.set_last_notice(format!(
                "Bulletin '{title}' from {orig_up} complete ({tag}, {total_bytes} B)"
            ));
        } else if phase == "error" {
            self.set_last_notice(format!(
                "Bulletin bid={bid} error: {}",
                error.as_deref().unwrap_or("unknown")
            ));
        }

        if let Some(item) = self
            .bulletins
            .iter_mut()
            .find(|b| b.bid == bid && b.orig == orig_up)
        {
            item.phase = phase;
            if !dst.is_empty() {
                item.dst = dst;
            }
            if !title.is_empty() {
                item.title = title;
            }
            if total_blocks > 0 {
                item.total_blocks = total_blocks;
            }
            item.received_blocks = received_blocks;
            item.missing_blocks = missing_blocks;
            item.want_header = want_header;
            if total_bytes > 0 {
                item.total_bytes = total_bytes;
            }
            if sha256_hex.is_some() {
                item.sha256_hex = sha256_hex;
            }
            if sha_ok.is_some() {
                item.sha_ok = sha_ok;
            }
            if saved_path.is_some() {
                item.saved_path = saved_path;
            }
            if preview_text.is_some() {
                item.preview_text = preview_text;
            }
            if snr_db.is_some() {
                item.snr_db = snr_db;
            }
            item.error = error;
            item.updated_at = Utc::now();
        } else {
            if self.bulletins.len() >= MAX_BULLETIN_ITEMS {
                self.bulletins.remove(0);
            }
            self.bulletins.push(BulletinItem {
                bid,
                orig: orig_up,
                dst,
                title,
                outgoing: is_outgoing,
                phase,
                total_blocks,
                received_blocks,
                missing_blocks,
                want_header,
                total_bytes,
                sha256_hex,
                sha_ok,
                saved_path,
                preview_text,
                pending_fill_requesters: Vec::new(),
                pending_fill_blocks: Vec::new(),
                snr_db,
                error,
                updated_at: Utc::now(),
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn upsert_heard(
        &mut self,
        call: &str,
        snr_db: f32,
        evm_db: f32,
        carrier_hz: f32,
        rf_freq_hz: Option<f64>,
        gear: &str,
        grid: &str,
        caps: &[String],
        kind: &str,
    ) {
        let key = call.trim().to_ascii_uppercase();
        if key.is_empty() {
            return;
        }
        let entry = self.heard.entry(key.clone()).or_insert_with(|| HeardEntry {
            callsign: key,
            last_seen: Utc::now(),
            snr_db,
            evm_db,
            carrier_hz,
            rf_freq_hz,
            gear: gear.to_owned(),
            grid: grid.to_owned(),
            caps: caps.to_vec(),
            last_kind: kind.to_owned(),
            rx_count: 0,
        });
        entry.last_seen = Utc::now();
        entry.snr_db = snr_db;
        entry.evm_db = evm_db;
        entry.carrier_hz = carrier_hz;
        if rf_freq_hz.is_some() {
            entry.rf_freq_hz = rf_freq_hz;
        }
        if !gear.is_empty() {
            entry.gear = gear.to_owned();
        }
        if !grid.is_empty()
            && (entry.grid.is_empty()
                || grid.len() >= entry.grid.len()
                || !entry
                    .grid
                    .to_ascii_uppercase()
                    .starts_with(&grid.to_ascii_uppercase()))
        {
            entry.grid = grid.to_owned();
        }
        if !caps.is_empty() {
            entry.caps = caps.to_vec();
        }
        entry.last_kind = kind.to_owned();
        entry.rx_count += 1;
    }

    pub fn apply_telemetry(&mut self, frame: TelemetryFrame) {
        match frame {
            TelemetryFrame::FftRow(row) => {
                let alpha = self.config.spectrum_avg;
                self.waterfall.push_fft_row(&row, alpha);
            }
            TelemetryFrame::AudioMeter(m) => {
                self.waterfall.push_audio_meter(&m);
            }
            TelemetryFrame::Constellation(c) => {
                self.waterfall.push_constellation(c);
            }
            TelemetryFrame::WaterfallTag(t) => {
                self.waterfall.push_tag(t);
            }
            TelemetryFrame::ClientHello(_) => {}
        }
    }
}

/// Refuse files over `MAX_FILE_SIZE_BYTES`: receivers reject a header declaring more, so sending one would
/// only stall the transfer.
pub fn check_file_size_limit(size: u64) -> Result<(), std::io::Error> {
    if size > ohf_proto::MAX_FILE_SIZE_BYTES as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "file is {size} bytes, over the {} MiB file transfer limit",
                ohf_proto::MAX_FILE_SIZE_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}

/// Wire-compatible Profile 1 file stream payload packer (`[4B len][CBOR {name,size,sha256}][raw]`).
pub fn pack_file_bytes_payload(name: &str, raw: &[u8]) -> Result<(Vec<u8>, String, u64), std::io::Error> {
    check_file_size_limit(raw.len() as u64)?;
    #[derive(Serialize)]
    struct FileMeta<'a> {
        name: &'a str,
        size: u64,
        sha256: &'a str,
    }
    let mut hasher = Sha256::new();
    hasher.update(raw);
    let digest = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let meta = FileMeta {
        name,
        size: raw.len() as u64,
        sha256: &digest,
    };
    let mut cbor_buf = Vec::new();
    ciborium::into_writer(&meta, &mut cbor_buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let mut out = Vec::with_capacity(4 + cbor_buf.len() + raw.len());
    out.extend_from_slice(&(cbor_buf.len() as u32).to_be_bytes());
    out.extend_from_slice(&cbor_buf);
    out.extend_from_slice(raw);
    Ok((out, digest, raw.len() as u64))
}

pub fn pack_file_stream_payload(path: &Path) -> Result<(Vec<u8>, String, String, u64), std::io::Error> {
    check_file_size_limit(fs::metadata(path)?.len())?;
    let raw = fs::read(path)?;
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file.bin".into());
    let (out, digest, size) = pack_file_bytes_payload(&name, &raw)?;
    Ok((out, name, digest, size))
}

/// RAII guard resetting an `AtomicBool` to `false` on drop (even across panics).
struct AtomicBoolResetGuard<'a>(&'a AtomicBool);

impl Drop for AtomicBoolResetGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// RAII guard maintaining `lifecycle_busy` on both `AppController` and `AppState`.
struct LifecycleBusyGuard<'a> {
    ctrl: &'a AppController,
}

impl Drop for LifecycleBusyGuard<'_> {
    fn drop(&mut self) {
        self.ctrl.lifecycle_busy.store(false, Ordering::SeqCst);
        if let Ok(mut st) = self.ctrl.state.lock() {
            st.lifecycle_busy = false;
        }
        (self.ctrl.wake_ui)();
    }
}

/// Thread-safe application controller usable identically from `ohf-gui` (`egui`) and `ohf-tui` (`ratatui`).
pub struct AppController {
    pub state: Arc<Mutex<AppState>>,
    pub daemon_logs: Arc<Mutex<VecDeque<String>>>,
    /// Serializes `start_or_connect` and `stop_or_disconnect` so concurrent calls can never race
    /// or spawn competing `ohf-modemd` instances.
    lifecycle_mu: Mutex<()>,
    lifecycle_starting: AtomicBool,
    lifecycle_busy: AtomicBool,
    supervisor: Mutex<Option<SupervisedDaemon>>,
    conn: Mutex<Option<Arc<OhfConnection>>>,
    /// Serializes `set_freq_hz` and `select_calling_preset` RPC sequences so rapid clicks never
    /// interleave `SET_NARROW_ONLY`, `SET_FREQ`, and failure rollbacks.
    qsy_mu: Arc<Mutex<()>>,
    /// Monotonic generation bumped on every `set_freq_hz` / `select_calling_preset` call so
    /// superseded clicks skip queued RPCs cleanly.
    qsy_gen: Arc<AtomicU64>,
    /// Serialized FIFO worker queue for outgoing Stream #2 file transfer and resume RPCs (#136).
    stream2_queue: Arc<Stream2RpcQueue>,
    auto_cq_gen: Arc<AtomicU64>,
    ohfd_repeat_gen: Arc<AtomicU64>,
    ohfd_hop_gen: Arc<AtomicU64>,
    wake_ui: Arc<dyn Fn() + Send + Sync>,
    /// Whether an applied update restarts this program automatically (true for `ohf-gui`).
    /// Terminal frontends turn it off: a detached helper can't hand the user's terminal back.
    update_relaunch: AtomicBool,
}

impl AppController {
    pub fn new(config: ClientConfig, wake_ui: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self::with_profile(config, None, wake_ui)
    }

    pub fn with_profile(
        config: ClientConfig,
        profile_name: Option<String>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::with_config_location(config, profile_name, None, wake_ui)
    }

    pub fn with_config_location(
        config: ClientConfig,
        profile_name: Option<String>,
        portable_dir: Option<PathBuf>,
        wake_ui: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let app_state = AppState::with_location(config, profile_name, portable_dir);
        let auto_cq_gen = Arc::clone(&app_state.auto_cq_gen);
        Self {
            state: Arc::new(Mutex::new(app_state)),
            daemon_logs: Arc::new(Mutex::new(VecDeque::with_capacity(400))),
            lifecycle_mu: Mutex::new(()),
            lifecycle_starting: AtomicBool::new(false),
            lifecycle_busy: AtomicBool::new(false),
            supervisor: Mutex::new(None),
            conn: Mutex::new(None),
            qsy_mu: Arc::new(Mutex::new(())),
            qsy_gen: Arc::new(AtomicU64::new(0)),
            stream2_queue: Arc::new(Stream2RpcQueue::new()),
            auto_cq_gen,
            ohfd_repeat_gen: Arc::new(AtomicU64::new(0)),
            ohfd_hop_gen: Arc::new(AtomicU64::new(0)),
            update_relaunch: AtomicBool::new(true),
            wake_ui,
        }
    }

    /// True while a daemon start/connect or stop/disconnect transition is actively in progress.
    pub fn is_lifecycle_busy(&self) -> bool {
        self.lifecycle_busy.load(Ordering::SeqCst)
    }

    fn enter_lifecycle_busy(&self) -> LifecycleBusyGuard<'_> {
        self.lifecycle_busy.store(true, Ordering::SeqCst);
        if let Ok(mut st) = self.state.lock() {
            st.lifecycle_busy = true;
        }
        (self.wake_ui)();
        LifecycleBusyGuard { ctrl: self }
    }

    pub fn start_or_connect(&self) {
        self.start_or_connect_with_spawner(|cfg, logs, wake| {
            let sup = SupervisedDaemon::spawn(&cfg, logs, wake)?;
            let api_p = sup.ready.api_port;
            let tel_p = sup.ready.telemetry_port;
            Ok((Some(sup), "127.0.0.1".to_owned(), api_p, tel_p))
        });
    }

    fn start_or_connect_with_spawner<F>(&self, spawn_fn: F)
    where
        F: FnOnce(
            ClientConfig,
            Arc<Mutex<VecDeque<String>>>,
            Arc<dyn Fn() + Send + Sync>,
        ) -> Result<(Option<SupervisedDaemon>, String, u16, u16), crate::supervisor::SupervisorError>,
    {
        // Coalesce concurrent start/connect requests so double-clicks or auto-start + button
        // clicks can never queue a second redundant restart or spawn two daemons.
        if self
            .lifecycle_starting
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let _start_guard = AtomicBoolResetGuard(&self.lifecycle_starting);
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let _busy_guard = self.enter_lifecycle_busy();

        // Refuse managed local start/restart before tearing down any active session when enabled
        // local TNC/CAT bridge ports collide (a KISS bind failure exits `ohf-modemd`, PR #107).
        {
            let pre_cfg = self.state.lock().unwrap().config.clone();
            if pre_cfg.daemon_mode == DaemonMode::ManagedLocal {
                if let Some(conflict) = pre_cfg.tnc_port_conflict_warning() {
                    let mut st = self.state.lock().unwrap();
                    st.set_last_notice(format!("Cannot start modem — {conflict}"));
                    (self.wake_ui)();
                    return;
                }
            }
        }

        self.stop_or_disconnect_locked();
        let cfg = {
            let mut st = self.state.lock().unwrap();
            st.conn_state = ConnectionState::Connecting;
            st.last_notice = None;
            st.config.clone()
        };
        (self.wake_ui)();

        let (host, api_port, tel_port, managed, active_tnc, launched_cfg_opt) = match cfg.daemon_mode {
            DaemonMode::ManagedLocal => {
                let cfg = self.migrate_legacy_audio_before_launch(cfg.clone());
                let launched_snap = cfg.clone();
                match spawn_fn(
                    cfg,
                    Arc::clone(&self.daemon_logs),
                    Arc::clone(&self.wake_ui),
                ) {
                    Ok((sup_opt, host, api_p, tel_p)) => {
                        let tnc = sup_opt.as_ref().map(|sup| ActiveTncPorts {
                            winlink_ctrl_port: sup.ready.winlink_ctrl_port,
                            winlink_data_port: sup.ready.winlink_data_port,
                            kiss_port: sup.ready.kiss_port,
                        });
                        *self.supervisor.lock().unwrap() = sup_opt;
                        (host, api_p, tel_p, true, tnc, Some(launched_snap))
                    }
                    Err(e) => {
                        let mut st = self.state.lock().unwrap();
                        st.conn_state = ConnectionState::Error(e.to_string());
                        st.set_last_notice(e.to_string());
                        (self.wake_ui)();
                        return;
                    }
                }
            }
            DaemonMode::Remote => (
                cfg.remote_host.clone(),
                cfg.remote_api_port,
                cfg.remote_telemetry_port,
                false,
                None,
                None,
            ),
        };

        let st_ev = Arc::clone(&self.state);
        let conn_slot: Arc<Mutex<Option<Arc<OhfConnection>>>> = Arc::new(Mutex::new(None));
        let conn_ev = Arc::clone(&conn_slot);
        let wake_ev = Arc::clone(&self.wake_ui);
        let hop_gen_ev = Arc::clone(&self.ohfd_hop_gen);
        let on_event = Arc::new(move |ev: ServerEvent| {
            let (band_gain, hop_gen_bump, hop_abort) = if let Ok(mut s) = st_ev.lock() {
                s.apply_event(ev);
                (
                    s.pending_band_tx_gain.take(),
                    std::mem::take(&mut s.pending_ohfd_hop_gen_bump),
                    std::mem::take(&mut s.pending_ohfd_hop_abort),
                )
            } else {
                (None, false, false)
            };
            flush_pending_auto_logs_with(&st_ev, append_adif);
            if hop_gen_bump {
                hop_gen_ev.fetch_add(1, Ordering::SeqCst);
            }
            if hop_abort {
                let conn_c = Arc::clone(&conn_ev);
                std::thread::spawn(move || {
                    if let Some(c) = conn_c.lock().unwrap().clone() {
                        let _ = c.send_cmd(&ControlCmd::OhfdAbort);
                    }
                });
            }
            if let Some((band, gain)) = band_gain {
                let conn_c = Arc::clone(&conn_ev);
                let st_c = Arc::clone(&st_ev);
                let wake_c = Arc::clone(&wake_ev);
                std::thread::spawn(move || {
                    if let Some(c) = conn_c.lock().unwrap().clone() {
                        if let Ok(resp) = c.send_cmd(&ControlCmd::SetTxGain { gain }) {
                            if resp.ok {
                                if let Ok(mut s) = st_c.lock() {
                                    s.set_last_notice(format!(
                                        "TX gain for {band} restored to {gain:.2}."
                                    ));
                                }
                            }
                        }
                    }
                    wake_c();
                });
            }
            wake_ev();
        });

        let st_tel = Arc::clone(&self.state);
        let wake_tel = Arc::clone(&self.wake_ui);
        let tel_pacer = Arc::new(Mutex::new(TelemetryWakePacer::new()));
        let on_telemetry = Arc::new(move |frame: TelemetryFrame| {
            let urgent = matches!(
                frame,
                TelemetryFrame::Constellation(_) | TelemetryFrame::WaterfallTag(_)
            );
            let (fps, is_sw) = if let Ok(mut s) = st_tel.lock() {
                s.apply_telemetry(frame);
                (s.config.waterfall_fps, s.gpu_is_software)
            } else {
                (60, false)
            };
            let should_wake = if let Ok(mut pacer) = tel_pacer.lock() {
                pacer.should_wake(Instant::now(), fps, is_sw, urgent)
            } else {
                true
            };
            if should_wake {
                wake_tel();
            }
        });

        let st_dc = Arc::clone(&self.state);
        let wake_dc = Arc::clone(&self.wake_ui);
        let on_disconnect = Arc::new(move |reason: String| {
            if let Ok(mut s) = st_dc.lock() {
                s.on_modem_disconnected("modem disconnected", false);
                s.conn_state = ConnectionState::Error(reason.clone());
                s.set_last_notice(reason);
            }
            wake_dc();
        });

        match OhfConnection::connect(
            &host,
            api_port,
            tel_port,
            cfg.waterfall_fps,
            on_event,
            on_telemetry,
            on_disconnect,
        ) {
            Ok(c) => {
                let c_arc = Arc::new(c);
                *conn_slot.lock().unwrap() = Some(Arc::clone(&c_arc));
                *self.conn.lock().unwrap() = Some(c_arc);
                {
                    let mut st = self.state.lock().unwrap();
                    st.conn_epoch += 1;
                    st.stream1_queued_bytes = 0;
                    st.clear_stream2_tracking();
                    st.active_tnc_ports = active_tnc;
                    st.launched_config = launched_cfg_opt;
                    st.conn_state = ConnectionState::Connected {
                        host,
                        api_port,
                        telemetry_port: tel_port,
                        managed,
                    };
                }
                self.refresh_devices();
                if managed {
                    let (prof, enf) = {
                        let st = self.state.lock().unwrap();
                        (
                            st.active_bandplan().profile.clone(),
                            st.config.enforce_bandplan,
                        )
                    };
                    self.push_profile_to_daemon(prof, Some(enf));
                }
                (self.wake_ui)();
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.conn_state = ConnectionState::Error(e.to_string());
                st.set_last_notice(e.to_string());
                (self.wake_ui)();
            }
        }
    }

    /// fix10: an old numeric `audio_in` / `audio_out` (a PortAudio index such as `"66"`) is resolved to the
    /// device's name before the daemon opens audio, using the isolated device probe, and saved. Before, the
    /// first start after an update opened audio by the old index (which can point at a different or silent
    /// device) and the names were only filled in after the daemon was already running.
    fn migrate_legacy_audio_before_launch(&self, mut cfg: ClientConfig) -> ClientConfig {
        use crate::audio_select::{has_legacy_numeric_audio, is_numeric, migrate_legacy_audio};
        if !has_legacy_numeric_audio(&cfg.audio_in, &cfg.audio_out) {
            return cfg;
        }
        let (orig_in, orig_out) = (cfg.audio_in.clone(), cfg.audio_out.clone());
        let (inputs, outputs, _ports, probe_err) = probe_local_devices(&cfg);
        let changed = migrate_legacy_audio(&mut cfg.audio_in, &mut cfg.audio_out, &inputs, &outputs);
        let still_numeric: Vec<&str> = [("in", &cfg.audio_in), ("out", &cfg.audio_out)]
            .into_iter()
            .filter(|(_, v)| is_numeric(v))
            .map(|(k, _)| k)
            .collect();
        let mut st = self.state.lock().unwrap();
        // Only replace a field the user has not changed since this start began (the probe takes a moment).
        let mut applied = false;
        if cfg.audio_in != orig_in && st.config.audio_in == orig_in {
            st.config.audio_in = cfg.audio_in.clone();
            applied = true;
        }
        if cfg.audio_out != orig_out && st.config.audio_out == orig_out {
            st.config.audio_out = cfg.audio_out.clone();
            applied = true;
        }
        if st.audio_inputs.is_empty() && st.audio_outputs.is_empty() {
            st.audio_inputs = inputs;
            st.audio_outputs = outputs;
        }
        let mut notice = String::new();
        if changed && applied {
            // Saved under the state lock like every other profile save here, so saves cannot land out of order.
            notice = match st
                .config
                .save_to_location(st.profile_name.as_deref(), st.portable_dir.as_deref())
            {
                Ok(_) => format!(
                    "Audio devices saved by name: in \"{}\", out \"{}\"",
                    st.config.audio_in, st.config.audio_out
                ),
                Err(e) => format!("Config save failed: {e}"),
            };
        }
        if !still_numeric.is_empty() {
            let which = still_numeric.join(" and ");
            let why = probe_err.as_deref().map(|e| format!(" (device probe: {e})")).unwrap_or_default();
            let msg = format!(
                "Audio {which} is still an old device number that no longer matches a device{why}; pick it again in Settings"
            );
            notice = if notice.is_empty() { msg } else { format!("{notice}. {msg}") };
        }
        if !notice.is_empty() {
            st.set_last_notice(notice);
        }
        drop(st);
        (self.wake_ui)();
        cfg
    }

    /// fix10: on GUI exit, stop a managed daemon right away (Shutdown command, then close its stdin and wait)
    /// so it logs its shutdown event and closes the session log, instead of relying on `Drop`, which does not
    /// run while other threads still hold the controller. A remote daemon is left running.
    pub fn shutdown_managed_daemon_on_exit(&self) {
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let managed = self.supervisor.lock().map(|s| s.is_some()).unwrap_or(false);
        if managed {
            let _busy_guard = self.enter_lifecycle_busy();
            self.stop_or_disconnect_locked();
        }
    }

    pub fn stop_or_disconnect(&self) {
        let _lifecycle_lock = self.lifecycle_mu.lock().unwrap_or_else(|e| e.into_inner());
        let _busy_guard = self.enter_lifecycle_busy();
        self.stop_or_disconnect_locked();
    }

    fn stop_or_disconnect_locked(&self) {
        self.stop_auto_cq("Modem disconnected");
        self.stop_ohfd_repeat("Modem disconnected", false);
        self.stop_ohfd_hop("Modem disconnected", false);
        let is_cal = self
            .state
            .lock()
            .ok()
            .and_then(|s| s.link_status.as_ref().map(|ls| ls.calibrating_tx))
            .unwrap_or(false);
        // Only a daemon this client spawned is ours to shut down. A remote attach (e.g. a
        // headless systemd ohf-modemd on a Pi) must survive the client exiting, saving
        // settings and reconnecting, or applying an update.
        let we_spawned_daemon = self.supervisor.lock().map(|s| s.is_some()).unwrap_or(false);
        if let Some(c) = self.conn.lock().unwrap().take() {
            if is_cal {
                let _ = c.send_cmd(&ControlCmd::CalibrateTx {
                    mode: CalibrateMode::Stop,
                    duration_sec: None,
                    gain: None,
                });
            }
            if we_spawned_daemon {
                let _ = c.send_cmd(&ControlCmd::Shutdown);
            }
            c.close();
        }
        if let Some(mut sup) = self.supervisor.lock().unwrap().take() {
            sup.stop();
        }
        if let Ok(mut st) = self.state.lock() {
            st.on_modem_disconnected("modem stopped", true);
            st.conn_state = ConnectionState::Disconnected;
        }
        (self.wake_ui)();
    }

    pub fn send_cmd_async(&self, cmd: ControlCmd) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice(
                        "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                    );
                }
                wake();
                return;
            };
            let is_ptt_test = matches!(cmd, ControlCmd::PttTest { .. });
            match c.send_cmd(&cmd) {
                Ok(resp) if !resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(
                            resp.error
                                .unwrap_or_else(|| "Daemon rejected command".into()),
                        );
                    }
                    wake();
                }
                Ok(_) if is_ptt_test => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice("PTT test OK — transceiver keyed and released.");
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(e.to_string());
                    }
                    wake();
                }
                _ => {}
            }
        });
    }

    pub fn refresh_devices(&self) {
        let conn = self.conn.lock().unwrap().clone();
        let cfg = {
            let mut st = self.state.lock().unwrap();
            st.devices_probing = true;
            st.device_probe_error = None;
            st.config.clone()
        };
        (self.wake_ui)();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            if let Some(c) = conn {
                let mut probe_err: Option<String> = None;
                match c.send_cmd(&ControlCmd::ListAudio) {
                    Ok(resp) if resp.ok => {
                        let inputs = resp
                            .extra
                            .get("inputs")
                            .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        let outputs = resp
                            .extra
                            .get("outputs")
                            .and_then(|v| serde_json::from_value::<Vec<AudioDeviceInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        if let Ok(mut s) = st_c.lock() {
                            s.audio_inputs = inputs;
                            s.audio_outputs = outputs;
                            migrate_saved_audio_devices(&mut s);
                        }
                    }
                    Ok(resp) => {
                        probe_err = Some(
                            resp.error
                                .unwrap_or_else(|| "Daemon failed to list audio devices".into()),
                        );
                    }
                    Err(e) => {
                        probe_err = Some(format!("Audio device query failed: {e}"));
                    }
                }
                if let Ok(resp) = c.send_cmd(&ControlCmd::ListSerial) {
                    if resp.ok {
                        let ports = resp
                            .extra
                            .get("ports")
                            .and_then(|v| serde_json::from_value::<Vec<SerialPortInfo>>(v.clone()).ok())
                            .unwrap_or_default();
                        if let Ok(mut s) = st_c.lock() {
                            s.serial_ports = ports;
                        }
                    }
                }
                if let Ok(mut s) = st_c.lock() {
                    s.devices_probing = false;
                    s.device_probe_error = probe_err;
                }
            } else {
                // Offline / first-run Setup Wizard: probe local audio & serial devices directly!
                let (inputs, outputs, ports, probe_err) = probe_local_devices(&cfg);
                if let Ok(mut s) = st_c.lock() {
                    s.audio_inputs = inputs;
                    s.audio_outputs = outputs;
                    s.serial_ports = ports;
                    s.devices_probing = false;
                    s.device_probe_error = probe_err;
                    migrate_saved_audio_devices(&mut s);
                }
            }
            wake();
        });
    }

    /// Returns `Some(reason)` (and posts a UI notice) if a Fast-QSO burst / Chase `rv=3` ACK wait
    /// is currently in-flight, preventing unrelated TX paths from keying over it.
    fn reject_if_fast_qso_in_flight(&self, action: &str) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        let peer = st.pota_qso.in_flight_peer()?.to_owned();
        let msg = format!(
            "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX before {action}."
        );
        st.set_last_notice(msg.clone());
        drop(st);
        (self.wake_ui)();
        Some(msg)
    }

    pub fn connect_peer(&self, peer: String, gear: Option<String>, carrier_hz: Option<f32>) {
        if self
            .reject_if_fast_qso_in_flight("connecting to a peer")
            .is_some()
        {
            return;
        }
        self.stop_auto_cq("Connecting to peer");
        self.stop_ohfd_repeat("Connecting to peer", false);
        self.stop_ohfd_hop("Connecting to peer", false);
        self.send_cmd_async(ControlCmd::Connect {
            peer: peer.trim().to_ascii_uppercase(),
            gear,
            carrier_hz,
        });
    }

    pub fn disconnect_peer(&self) {
        self.send_cmd_async(ControlCmd::Disconnect);
    }

    pub fn abort_link(&self) {
        self.stop_auto_cq("Aborted by operator");
        let send_ohfd_abort = {
            let st = self.state.lock().unwrap();
            st.ohfd_repeat.active
                || st.ohfd_hop.active
                || st.link_status.as_ref().is_some_and(|l| l.ohfd_tx_active)
        };
        self.stop_ohfd_repeat("Aborted by operator", false);
        self.stop_ohfd_hop("Aborted by operator", false);
        if send_ohfd_abort {
            self.send_cmd_async(ControlCmd::OhfdAbort);
        }
        {
            let mut st = self.state.lock().unwrap();
            if let Some(a) = &mut st.pota_qso.active {
                if matches!(
                    a.phase,
                    crate::pota_qso::FastQsoAckPhase::Submitting
                        | crate::pota_qso::FastQsoAckPhase::Queued { .. }
                        | crate::pota_qso::FastQsoAckPhase::Transmitting { .. }
                        | crate::pota_qso::FastQsoAckPhase::WaitingAck { .. }
                ) {
                    a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                        reason: "aborted".into(),
                    };
                }
            }
            st.set_last_notice("Aborted active session / TX queue.");
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::Abort);
    }

    pub fn send_chat(&self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let payload = format!("{trimmed}\n");
        let payload_len = payload.len() as u64;
        let (chat_id, chat_epoch) = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice(
                    "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                );
                drop(st);
                (self.wake_ui)();
                return;
            }
            let is_session = st
                .link_status
                .as_ref()
                .map(|s| matches!(s.state.as_str(), "CONNECTED" | "CONNECTING"))
                .unwrap_or(false);
            if !is_session {
                st.set_last_notice(
                    "Connect to a peer first for reliable Stream #1 chat (or use Send CQ / Rapid QSO for datagrams).",
                );
                drop(st);
                (self.wake_ui)();
                return;
            }
            if let Some(peer) = st.pota_qso.in_flight_peer().map(str::to_owned) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX first."
                ));
                drop(st);
                (self.wake_ui)();
                return;
            }
            let mc = st
                .link_status
                .as_ref()
                .map(|s| s.callsign.clone())
                .unwrap_or_else(|| st.config.callsign.clone());
            let base = st
                .link_status
                .as_ref()
                .map(|ls| {
                    ls.stream_tx_acked.get("1").copied().unwrap_or(0)
                        + ls.stream_tx_unacked.get("1").copied().unwrap_or(0)
                })
                .unwrap_or(0);
            let end_offset = st.stream1_queued_bytes.max(base) + payload.len() as u64;
            st.stream1_queued_bytes = end_offset;
            let (init_state, init_reason) = st
                .link_status
                .as_ref()
                .map(|ls| {
                    if ls.tx_hold {
                        ("waiting".into(), "TX Hold".into())
                    } else if ls.channel_busy && !ls.ignore_busy {
                        ("waiting".into(), "channel busy".into())
                    } else {
                        ("queued".into(), String::new())
                    }
                })
                .unwrap_or_else(|| ("queued".into(), String::new()));
            let epoch = st.conn_epoch;
            let tx_rf_hz = st.link_status.as_ref().and_then(|s| {
                s.dial_freq_hz
                    .filter(|d| d.is_finite() && *d >= 100_000.0)
                    .map(|d| d + s.session_carrier_hz as f64)
            });
            let id = st.push_chat_with_status(
                mc,
                trimmed.to_owned(),
                true,
                false,
                Some(ChatTxStatus::Stream {
                    epoch,
                    end_offset,
                    state: init_state,
                    reason: init_reason,
                }),
            );
            if let Some(m) = st.chat_mut_by_id(id) {
                m.rf_freq_hz = tx_rf_hz;
            }
            (id, epoch)
        };
        (self.wake_ui)();
        let cmd = ControlCmd::StreamData {
            stream_id: StreamId::Chat as u8,
            data_b64: B64.encode(payload.as_bytes()),
            fin: false,
            urgent: Some(true),
            compressible: Some(true),
        };
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                    if let Some(m) = s.chat_mut_by_id(chat_id) {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: None,
                            state: "failed".into(),
                            reason: "modem offline".into(),
                        });
                    }
                    s.set_last_notice("Modem is offline — message not sent.");
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) if !resp.ok => {
                    let err = resp.error.unwrap_or_else(|| "Daemon rejected command".into());
                    if let Ok(mut s) = st_c.lock() {
                        s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                    wake();
                }
                Err(e) => {
                    let err = e.to_string();
                    if let Ok(mut s) = st_c.lock() {
                        s.rollback_stream1_send(chat_epoch, chat_id, payload_len);
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                    wake();
                }
                Ok(_) => {}
            }
        });
    }

    pub fn send_dgram(&self, dst: &str, text: &str, stream_id: u8, gear: Option<String>, carrier_hz: Option<f32>) {
        self.send_dgram_inner(dst, text, stream_id, gear, carrier_hz, None);
    }

    pub(crate) fn send_dgram_inner(
        &self,
        dst: &str,
        text: &str,
        stream_id: u8,
        gear: Option<String>,
        carrier_hz: Option<f32>,
        required_auto_cq_gen: Option<u64>,
    ) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        let dst_norm = dst.trim().to_ascii_uppercase();
        let (chat_id, submit_epoch) = {
            let mut st = self.state.lock().unwrap();
            if let Some(req_gen) = required_auto_cq_gen {
                if self.auto_cq_gen.load(Ordering::SeqCst) != req_gen || !st.auto_cq.active {
                    return false;
                }
            }
            if let Some(peer) = st.pota_qso.in_flight_peer().map(str::to_owned) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX first."
                ));
                drop(st);
                (self.wake_ui)();
                return false;
            }
            let mc = st.config.callsign.clone();
            let epoch = st.conn_epoch;
            // Match `engine.rs` send_datagram carrier selection: narrow gears honor explicit
            // `carrier_hz` (falling back to 1500 Hz); wide gears always transmit at 1500 Hz.
            let is_narrow_gear = gear
                .as_deref()
                .and_then(ohf_proto::GearId::from_str_id)
                .map(ohf_proto::GearId::is_narrow)
                .unwrap_or_else(|| {
                    st.link_status
                        .as_ref()
                        .map(|s| s.narrow_only)
                        .unwrap_or(false)
                });
            let eff_carrier = match (is_narrow_gear, carrier_hz) {
                (true, Some(hz)) => hz,
                _ => 1500.0,
            };
            let tx_rf_hz = st.link_status.as_ref().and_then(|s| {
                s.dial_freq_hz
                    .filter(|d| d.is_finite() && *d >= 100_000.0)
                    .map(|d| d + eff_carrier as f64)
            });
            let id = st.push_chat_with_status(
                format!("{mc} -> {dst_norm}"),
                trimmed.to_owned(),
                true,
                false,
                Some(ChatTxStatus::Submitting { epoch }),
            );
            if let Some(m) = st.chat_mut_by_id(id) {
                m.rf_freq_hz = tx_rf_hz;
            }
            (id, epoch)
        };
        (self.wake_ui)();
        let cmd = ControlCmd::DgramTx {
            dst: dst_norm,
            data_b64: B64.encode(trimmed.as_bytes()),
            gear,
            stream_id,
            seq: None,
            rv: 0,
            ack_req: false,
            carrier_hz,
            backoff_ms: 0.0,
            max_retries: None,
            retry_timeout_sec: None,
        };
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let acq_gen = Arc::clone(&self.auto_cq_gen);
        thread::spawn(move || {
            if let Some(req_gen) = required_auto_cq_gen {
                if acq_gen.load(Ordering::SeqCst) != req_gen {
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "canceled".into(),
                                reason: "Auto-CQ stopped".into(),
                            });
                        }
                    }
                    wake();
                    return;
                }
            }
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    if let Some(m) = s.chat_mut_by_id(chat_id) {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: None,
                            state: "failed".into(),
                            reason: "modem offline".into(),
                        });
                    }
                    s.set_last_notice("Modem is offline — message not sent.");
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    let seq = resp.extra.get("seq").and_then(|v| v.as_u64()).map(|v| v as u16);
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            if let Some(seq) = seq {
                                let cur_epoch = s.conn_epoch;
                                if let Some(m) = s.chat_mut_by_id(chat_id) {
                                    m.tx_seq = Some(seq);
                                    if cur_epoch == submit_epoch {
                                        m.tx_status = Some(ChatTxStatus::Dgram {
                                            epoch: submit_epoch,
                                            seq,
                                            state: "queued".into(),
                                            reason: String::new(),
                                            expires_in_sec: None,
                                        });
                                    } else {
                                        m.tx_status = Some(ChatTxStatus::Terminal {
                                            seq: Some(seq),
                                            state: "canceled".into(),
                                            reason: "modem disconnected".into(),
                                        });
                                    }
                                }
                                if cur_epoch == submit_epoch {
                                    s.reconcile_dgram_status_for_msg(chat_id);
                                }
                            }
                        } else {
                            let err = resp.error.unwrap_or_else(|| "Modem rejected the message".into());
                            if let Some(m) = s.chat_mut_by_id(chat_id) {
                                m.tx_seq = seq;
                                m.tx_status = Some(ChatTxStatus::Terminal {
                                    seq,
                                    state: "failed".into(),
                                    reason: err.clone(),
                                });
                            }
                            s.set_last_notice(err);
                        }
                    }
                }
                Err(e) => {
                    let err = e.to_string();
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        s.set_last_notice(err);
                    }
                }
            }
            wake();
        });
        true
    }

    /// Update and persist the Field / POTA / SOTA Fast-QSO configuration.
    pub fn set_pota_qso_config(&self, mut cfg: crate::pota_qso::PotaQsoConfig) {
        cfg.sanitize();
        let switched_to_hunter = {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            let old_role = st.config.pota_qso.effective_role();
            let new_role = cfg.effective_role();
            let old_qack = st.config.pota_qso.effective_quick_ack();
            let new_qack = cfg.effective_quick_ack();
            if old_role != new_role {
                st.pota_qso.clear_hunter_standby();
                st.pota_qso.activator_cooldown_until = None;
                st.pota_qso.clear_completed();
                if st.pota_qso.active.as_ref().is_some_and(|a| {
                    matches!(
                        a.phase,
                        crate::pota_qso::FastQsoAckPhase::Idle
                            | crate::pota_qso::FastQsoAckPhase::Acked { .. }
                            | crate::pota_qso::FastQsoAckPhase::NoAck { .. }
                            | crate::pota_qso::FastQsoAckPhase::Failed { .. }
                    )
                }) {
                    st.pota_qso.active = None;
                }
            }
            if old_qack != new_qack {
                st.pota_qso.hunter_awaiting_rr73_for.clear();
            }
            let rf = crate::adif::effective_rf_freq_hz(
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.config.manual_freq_hz,
                st.active_slot_hz,
            );
            let band = rf.map(crate::adif::freq_to_band).unwrap_or("");
            let my_ref = cfg.effective_my_sig_info();
            st.config.pota_qso = cfg;
            st.pota_qso
                .refresh_dupes(&st.qso_log, band, &my_ref, Utc::now().date_naive());
            new_role == crate::pota_qso::FieldQsoRole::Hunter
        };
        if switched_to_hunter {
            self.stop_auto_cq("Switched to Hunter role");
        }
        self.save_config();
        (self.wake_ui)();
    }

    pub fn clear_pota_pileup(&self) {
        self.state.lock().unwrap().pota_qso.pileup.clear();
        (self.wake_ui)();
    }

    /// Dismiss a single caller/activator row from the Narrow Pileup Queue / Heard Activators list
    /// (e.g., to skip a persistent dupe without clearing the whole queue).
    pub fn dismiss_pota_pileup_call(&self, call: &str) {
        let mut st = self.state.lock().unwrap();
        st.pota_qso.remove_from_pileup(call);
        if !st.pota_qso.hunter_standby_peer.is_empty()
            && crate::pota_qso::same_station_callsign(&st.pota_qso.hunter_standby_peer, call)
        {
            st.pota_qso.clear_hunter_standby();
        }
        if st
            .pota_qso
            .active
            .as_ref()
            .is_some_and(|a| {
                crate::pota_qso::same_station_callsign(&a.peer_call, call)
                    && matches!(
                        a.phase,
                        crate::pota_qso::FastQsoAckPhase::Idle
                            | crate::pota_qso::FastQsoAckPhase::NoAck { .. }
                            | crate::pota_qso::FastQsoAckPhase::Failed { .. }
                    )
            })
        {
            st.pota_qso.active = None;
        }
        (self.wake_ui)();
    }

    /// Clear non-in-flight Fast-QSO state (completed pills, standby cooldowns, and idle/terminal
    /// active status). Never drops an in-flight Chase ACK wait without canceling the daemon burst;
    /// when an in-flight TX is active, returns `Err(reason)` without mutating any Fast-QSO state
    /// (preserving RR73 prompts and active tracking).
    pub fn clear_active_fast_qso(&self) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        let in_flight = st
            .pota_qso
            .active
            .as_ref()
            .filter(|a| a.phase.is_in_flight())
            .map(|a| (a.peer_call.clone(), a.tx_seq));
        let res = if let Some((peer, seq)) = in_flight {
            let cancel_hint = match seq {
                Some(s) => format!("cancel TX #{s} (/cancel {s})"),
                None => "cancel TX (/cancel all)".into(),
            };
            let msg = format!(
                "Fast-QSO TX to {peer} is still in progress — wait for ACK/timeout or {cancel_hint}."
            );
            st.set_last_notice(msg.clone());
            Err(msg)
        } else {
            st.pota_qso.active = None;
            st.pota_qso.clear_hunter_standby();
            st.pota_qso.activator_cooldown_until = None;
            st.pota_qso.clear_completed();
            Ok(())
        };
        drop(st);
        (self.wake_ui)();
        res
    }

    /// Send a Rapid / Field QSO `CQ` burst on `StreamId::Qso` (compact CBOR in Field mode when
    /// enabled, or formatted text in Casual mode), honoring explicit narrow gear selection or
    /// auto-selecting `N1` on narrow slots.
    pub fn send_fast_qso_cq(&self, carrier_hz: Option<f32>) {
        self.send_fast_qso_cq_inner(carrier_hz, None);
    }

    /// Send a Rapid / Field QSO `CQ` burst, optionally gated on an active `Auto-CQ` generation
    /// counter so a worker tick invalidated by stop-on-reply or a newly started QSO can never
    /// transmit or clear active QSO state.
    pub(crate) fn send_fast_qso_cq_inner(
        &self,
        carrier_hz: Option<f32>,
        required_auto_cq_gen: Option<u64>,
    ) -> bool {
        let (my_call, my_grid, cfg, casual_tmpl, eff_slot, narrow_only) = {
            let mut st = self.state.lock().unwrap();
            if let Some(req_gen) = required_auto_cq_gen {
                if self.auto_cq_gen.load(Ordering::SeqCst) != req_gen
                    || !st.auto_cq.active
                    || st.pota_qso.active.is_some()
                {
                    return false;
                }
            }
            if let Some(peer) = st.pota_qso.in_flight_peer().map(str::to_owned) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX first."
                ));
                drop(st);
                (self.wake_ui)();
                return false;
            }
            // Starting a fresh CQ begins a new cycle: clear any previous completed/active QSO
            // state so the guided progression resets cleanly to Step 1.
            st.pota_qso.active = None;
            st.pota_qso.clear_completed();
            st.pota_qso.activator_cooldown_until = None;
            (
                st.config.callsign.trim().to_ascii_uppercase(),
                st.config.grid.trim().to_ascii_uppercase(),
                st.config.pota_qso.clone(),
                st.config.rapid_qso_cq.clone(),
                carrier_hz.unwrap_or(st.active_slot_hz),
                st.effective_narrow_only(),
            )
        };
        if my_call.is_empty() || my_call == "N0CALL" {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Set your callsign in Setup before transmitting CQ.");
            (self.wake_ui)();
            return false;
        }
        // Prevent any running OHFD repeat / band-hop sequence from contending with a Rapid QSO CQ.
        if required_auto_cq_gen.is_none() {
            self.stop_ohfd_repeat("Fast-QSO CQ started", false);
            self.stop_ohfd_hop("Fast-QSO CQ started", false);
        }
        let explicit_narrow = cfg.narrow_gear != crate::pota_qso::NarrowQsoGear::Auto;
        let is_narrow = explicit_narrow
            || narrow_only
            || (eff_slot - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
        let gear = if is_narrow {
            crate::pota_qso::select_narrow_qso_gear(cfg.narrow_gear, true, None, None)
        } else {
            "G2".to_owned()
        };
        let (wire_bytes, human_text) = if cfg.effective_use_cbor() {
            let my_ref = cfg.raw_my_ref();
            let note = match cfg.mode {
                crate::pota_qso::FieldQsoMode::Contest => "TEST".to_owned(),
                // Omit redundant "POTA"/"SOTA" note when `reference` already carries the park/summit ref.
                _ if !my_ref.is_empty() => String::new(),
                _ => cfg.mode.sig_tag().to_owned(),
            };
            let msg = crate::pota_qso::QsoMessage {
                stage: "CQ".to_owned(),
                exchange: my_grid.clone(),
                tu_call: String::new(),
                reference: my_ref,
                snr_db: None,
                rec_gear: String::new(),
                note,
            };
            let human = msg.format_human("CQ");
            (msg.pack_cbor(), human)
        } else {
            let txt = crate::pota_qso::format_field_cq_text(&cfg, &casual_tmpl, &my_call, &my_grid);
            (txt.as_bytes().to_vec(), txt)
        };
        self.send_fast_qso_raw(
            "CQ",
            "CQ",
            wire_bytes,
            human_text,
            gear,
            eff_slot,
            false,
            0,
            None,
            None,
            required_auto_cq_gen,
        )
    }

    /// Send a unicast 2-turn Fast-QSO exchange (`CALL`, `EXCH`, `REXCH`, `TU`, `TUNEXT`, `AGN`)
    /// with Quick-ACK (`FLAG_ACK_REQ`) and automatic Chase `rv=3` retries when enabled.
    #[allow(clippy::too_many_arguments)]
    pub fn send_fast_qso_turn(
        &self,
        peer: &str,
        stage: &str,
        exchange: &str,
        tu_call: Option<&str>,
        carrier_hz: Option<f32>,
        their_grid: &str,
        their_sig: &str,
        their_sig_info: &str,
        rst_sent: &str,
        rst_rcvd: &str,
    ) {
        let dst_norm = peer.trim().to_ascii_uppercase();
        if dst_norm.is_empty() {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Enter or select a callsign to work first.");
            (self.wake_ui)();
            return;
        }
        let stage_up = stage.trim().to_ascii_uppercase();
        if let Some(in_flight_peer) = {
            let st = self.state.lock().unwrap();
            st.pota_qso.in_flight_peer().map(str::to_owned)
        } {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!(
                "Fast-QSO TX / Chase RV3 ACK wait to {in_flight_peer} is in progress — wait for ACK/timeout or cancel TX first."
            ));
            drop(st);
            (self.wake_ui)();
            return;
        }
        let (
            my_call,
            my_grid,
            cfg,
            eff_slot,
            narrow_only,
            heard_snr,
            heard_rec_gear,
            pileup_match,
            prev_active_for_peer,
        ) = {
            let st = self.state.lock().unwrap();
            let pileup = st
                .pota_qso
                .pileup
                .iter()
                .find(|p| crate::pota_qso::same_station_callsign(&p.call, &dst_norm))
                .cloned();
            let heard = st
                .heard
                .get(&dst_norm)
                .or_else(|| {
                    st.heard
                        .values()
                        .find(|h| crate::pota_qso::same_station_callsign(&h.callsign, &dst_norm))
                })
                .cloned();
            let slot = carrier_hz
                .or_else(|| pileup.as_ref().map(|p| p.carrier_hz))
                .or_else(|| heard.as_ref().map(|h| h.carrier_hz))
                .unwrap_or(st.active_slot_hz);
            let snr = pileup
                .as_ref()
                .map(|p| p.snr_db)
                .or_else(|| heard.as_ref().map(|h| h.snr_db));
            let rec_g = pileup
                .as_ref()
                .map(|p| p.rec_gear.clone())
                .filter(|g| !g.is_empty());
            let prev_active = st
                .pota_qso
                .active
                .as_ref()
                .filter(|a| crate::pota_qso::same_station_callsign(&a.peer_call, &dst_norm))
                .map(|a| (a.auto_logged, a.their_sig_info.clone()));
            (
                st.config.callsign.trim().to_ascii_uppercase(),
                st.config.grid.trim().to_ascii_uppercase(),
                st.config.pota_qso.clone(),
                slot,
                st.effective_narrow_only(),
                snr,
                rec_g,
                pileup,
                prev_active,
            )
        };
        if my_call.is_empty() || my_call == "N0CALL" {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Set your callsign in Setup before transmitting.");
            (self.wake_ui)();
            return;
        }

        // Stop any running Auto-CQ, OHFD repeat, or band hopping before answering a caller so
        // automated sequences never fire mid-QSO or collide with Chase RV3 ACK waits.
        self.stop_auto_cq("Working station");
        self.stop_ohfd_repeat("Fast-QSO TX started", false);
        self.stop_ohfd_hop("Fast-QSO TX started", false);

        // Auto-follow the caller's narrow slot and reset prior completion / standby cues.
        {
            let mut st = self.state.lock().unwrap();
            st.active_slot_hz = eff_slot;
            st.pota_qso.clear_hunter_standby();
            st.pota_qso.activator_cooldown_until = None;
            st.pota_qso.clear_completed();
        }

        let explicit_narrow = cfg.narrow_gear != crate::pota_qso::NarrowQsoGear::Auto;
        let is_narrow = explicit_narrow
            || narrow_only
            || (eff_slot - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
        let gear = if is_narrow {
            crate::pota_qso::select_narrow_qso_gear(
                cfg.narrow_gear,
                false,
                heard_snr,
                heard_rec_gear.as_deref(),
            )
        } else {
            "G2".to_owned()
        };
        // Parse plausible dB SNR (-40..=+60 dB) so RST values like "599" never encode as +599dB.
        let cleaned_rst = rst_sent
            .trim()
            .trim_end_matches("dB")
            .trim_end_matches("db")
            .trim_end_matches("DB")
            .trim();
        let snr_i32 = cleaned_rst
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && (-40.0..=60.0).contains(v))
            .or(heard_snr.filter(|v| v.is_finite() && (-40.0..=60.0).contains(v)))
            .map(|v| v.round() as i32);
        let eff_rst_sent = if !rst_sent.trim().is_empty() {
            rst_sent.trim().to_owned()
        } else {
            snr_i32
                .map(|s| format!("{s:+}"))
                .unwrap_or_else(|| "+00".into())
        };
        let eff_rst_rcvd = if !rst_rcvd.trim().is_empty() {
            rst_rcvd.trim().to_owned()
        } else {
            pileup_match
                .as_ref()
                .and_then(|p| p.their_snr_db)
                .map(|s| format!("{s:+}"))
                .unwrap_or_default()
        };
        let eff_their_grid = if !their_grid.trim().is_empty() {
            their_grid.trim().to_owned()
        } else {
            pileup_match
                .as_ref()
                .map(|p| p.grid.clone())
                .unwrap_or_default()
        };
        let eff_their_sig_info = if !their_sig_info.trim().is_empty() {
            their_sig_info.trim().to_ascii_uppercase()
        } else {
            pileup_match
                .as_ref()
                .map(|p| p.sig_info.clone())
                .unwrap_or_default()
        };
        let eff_their_sig = if eff_their_sig_info.is_empty() {
            String::new()
        } else if let Some(inferred) = crate::pota_qso::infer_sig_from_ref(&eff_their_sig_info) {
            inferred.to_owned()
        } else if !their_sig.trim().is_empty() {
            their_sig.trim().to_ascii_uppercase()
        } else {
            pileup_match
                .as_ref()
                .map(|p| p.sig.clone())
                .unwrap_or_default()
        };

        let my_ref = cfg.raw_my_ref();
        let exch_txt = if !exchange.trim().is_empty() {
            exchange.trim().to_owned()
        } else {
            my_grid.clone()
        };
        let tu_norm = tu_call
            .map(|c| c.trim().to_ascii_uppercase())
            .filter(|c| !c.is_empty());
        // Never transmit a malformed `TUNEXT` with an empty `tu_call`: downgrade to `EXCH`.
        let eff_stage = if stage_up == "TUNEXT" && tu_norm.is_none() {
            "EXCH".to_owned()
        } else {
            stage_up
        };

        let (wire_bytes, human_text) = if cfg.effective_use_cbor() {
            let msg = crate::pota_qso::QsoMessage {
                stage: eff_stage.clone(),
                exchange: exch_txt,
                tu_call: tu_norm.clone().unwrap_or_default(),
                reference: my_ref,
                snr_db: snr_i32,
                rec_gear: if is_narrow {
                    crate::pota_qso::select_narrow_qso_gear(
                        crate::pota_qso::NarrowQsoGear::Auto,
                        false,
                        heard_snr,
                        None,
                    )
                } else {
                    String::new()
                },
                note: if cfg.effective_quick_ack()
                    && cfg.effective_role() == crate::pota_qso::FieldQsoRole::Activator
                    && eff_stage == "EXCH"
                {
                    "RR73".to_owned()
                } else {
                    String::new()
                },
            };
            let human = msg.format_human(&dst_norm);
            (msg.pack_cbor(), human)
        } else {
            let txt = match eff_stage.as_str() {
                "TU" => format!("{dst_norm} DE {my_call} RRR {eff_rst_sent} 73"),
                "TUNEXT" => format!(
                    "TU {} | {dst_norm} DE {my_call} {eff_rst_sent} {exch_txt}",
                    tu_norm.as_deref().unwrap_or("")
                ),
                _ => format!("{dst_norm} DE {my_call} {eff_rst_sent} {exch_txt}")
                    .trim()
                    .to_owned(),
            };
            (txt.as_bytes().to_vec(), txt)
        };

        let ack_req = cfg.effective_quick_ack();
        let max_retries = if ack_req {
            cfg.max_retries.min(crate::pota_qso::MAX_FAST_QSO_RETRIES)
        } else {
            0
        };
        let retry_timeout = if ack_req {
            Some(crate::pota_qso::recommended_retry_timeout_sec(&gear))
        } else {
            None
        };

        // Preserve `auto_logged` across courtesy follow-ups (e.g. optional RR73) for the SAME
        // park/summit ref, while allowing a P2P/S2S rover who moved to a new ref to auto-log.
        let prev_auto_logged = prev_active_for_peer.is_some_and(|(was_logged, prev_sig_info)| {
            was_logged
                && (eff_their_sig_info.is_empty()
                    || prev_sig_info.eq_ignore_ascii_case(&eff_their_sig_info))
        });

        let active_ctx = crate::pota_qso::ActiveFastQso {
            submit_id: 0,
            peer_call: dst_norm.clone(),
            carrier_hz: eff_slot,
            gear: gear.clone(),
            stage: eff_stage.clone(),
            tx_seq: None,
            submit_epoch: self.state.lock().unwrap().conn_epoch,
            ack_requested: ack_req,
            max_retries,
            phase: crate::pota_qso::FastQsoAckPhase::Submitting,
            rst_sent: eff_rst_sent,
            rst_rcvd: eff_rst_rcvd,
            their_grid: eff_their_grid,
            their_sig: eff_their_sig,
            their_sig_info: eff_their_sig_info,
            tu_prev_call: tu_norm,
            auto_logged: prev_auto_logged,
            started_utc: Utc::now(),
        };

        self.send_fast_qso_raw(
            &dst_norm,
            &eff_stage,
            wire_bytes,
            human_text,
            gear,
            eff_slot,
            ack_req,
            max_retries,
            retry_timeout,
            Some(active_ctx),
            None,
        );
    }

    /// Tail-end `TUNEXT`: thank `current_peer` (falling back to the active Fast-QSO peer, or
    /// sending `EXCH` if no prior peer exists) and immediately send exchange to the next waiting
    /// non-dupe caller in `pota_qso.pileup` in a single narrow burst!
    pub fn send_fast_qso_tu_next(&self, current_peer: &str) -> Option<String> {
        let (in_flight_peer, eff_cur, next_entry) = {
            let st = self.state.lock().unwrap();
            let in_flight = st.pota_qso.in_flight_peer().map(str::to_owned);
            let cur = if !current_peer.trim().is_empty() {
                current_peer.trim().to_ascii_uppercase()
            } else {
                st.pota_qso
                    .active
                    .as_ref()
                    .map(|a| a.peer_call.clone())
                    .unwrap_or_default()
            };
            let next = st.pota_qso.next_pileup_excluding(&cur).cloned();
            (in_flight, cur, next)
        };
        if let Some(peer) = in_flight_peer {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!(
                "Waiting for {peer}'s ACK — let it finish before TU + Next (or cancel TX first)."
            ));
            drop(st);
            (self.wake_ui)();
            return None;
        }
        let Some(next) = next_entry else {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("No other waiting stations in the pileup queue for TU+Next.");
            (self.wake_ui)();
            return None;
        };
        let next_call = next.call.clone();
        let (stage, tu_opt) = if eff_cur.is_empty() {
            ("EXCH", None)
        } else {
            ("TUNEXT", Some(eff_cur.as_str()))
        };
        self.send_fast_qso_turn(
            &next.call,
            stage,
            "",
            tu_opt,
            Some(next.carrier_hz),
            &next.grid,
            &next.sig,
            &next.sig_info,
            &format!("{:+.0}", next.snr_db),
            &next
                .their_snr_db
                .map(|s| format!("{s:+}"))
                .unwrap_or_default(),
        );
        Some(next_call)
    }

    #[allow(clippy::too_many_arguments)]
    fn send_fast_qso_raw(
        &self,
        dst_norm: &str,
        _stage: &str,
        wire_bytes: Vec<u8>,
        human_text: String,
        gear: String,
        eff_slot: f32,
        ack_req: bool,
        max_retries: u8,
        retry_timeout_sec: Option<f64>,
        active_ctx: Option<crate::pota_qso::ActiveFastQso>,
        required_auto_cq_gen: Option<u64>,
    ) -> bool {
        let (chat_id, submit_epoch) = {
            let mut st = self.state.lock().unwrap();
            if let Some(req_gen) = required_auto_cq_gen {
                if self.auto_cq_gen.load(Ordering::SeqCst) != req_gen || !st.auto_cq.active {
                    return false;
                }
            }
            let mc = st.config.callsign.trim().to_ascii_uppercase();
            let epoch = st.conn_epoch;
            let is_narrow_gear = ohf_proto::GearId::from_str_id(&gear)
                .map(ohf_proto::GearId::is_narrow)
                .unwrap_or(false);
            let eff_carrier = if is_narrow_gear {
                eff_slot
            } else {
                ohf_proto::USB_CARRIER_HZ
            };
            let tx_rf_hz = crate::adif::effective_rf_freq_hz(
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.config.manual_freq_hz,
                eff_carrier,
            );
            let id = st.push_chat_with_status(
                format!("{mc} -> {dst_norm}"),
                human_text.clone(),
                true,
                false,
                Some(ChatTxStatus::Submitting { epoch }),
            );
            if let Some(m) = st.chat_mut_by_id(id) {
                m.rf_freq_hz = tx_rf_hz;
            }
            if st.qso_feed.len() >= MAX_QSO_FEED {
                st.qso_feed.pop_front();
            }
            st.qso_feed.push_back(QsoFeedItem {
                utc: Utc::now(),
                src: mc,
                dst: dst_norm.to_owned(),
                carrier_hz: eff_carrier,
                rf_freq_hz: tx_rf_hz,
                gear: gear.clone(),
                snr_db: None,
                text: human_text,
                addressed_to_us: false,
            });
            if let Some(mut ctx) = active_ctx {
                ctx.submit_id = id;
                ctx.submit_epoch = epoch;
                st.pota_qso.active = Some(ctx);
            }
            (id, epoch)
        };
        (self.wake_ui)();
        let track_active = dst_norm != "CQ";
        let cmd = ControlCmd::DgramTx {
            dst: dst_norm.to_owned(),
            data_b64: B64.encode(&wire_bytes),
            gear: Some(gear),
            stream_id: StreamId::Qso as u8,
            seq: None,
            rv: 0,
            ack_req,
            carrier_hz: Some(eff_slot),
            backoff_ms: 0.0,
            max_retries: if ack_req && max_retries > 0 {
                Some(max_retries)
            } else {
                None
            },
            retry_timeout_sec: if ack_req { retry_timeout_sec } else { None },
        };
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let acq_gen = Arc::clone(&self.auto_cq_gen);
        thread::spawn(move || {
            if let Some(req_gen) = required_auto_cq_gen {
                if acq_gen.load(Ordering::SeqCst) != req_gen {
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "canceled".into(),
                                reason: "Auto-CQ stopped".into(),
                            });
                        }
                    }
                    wake();
                    return;
                }
            }
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    if let Some(m) = s.chat_mut_by_id(chat_id) {
                        m.tx_status = Some(ChatTxStatus::Terminal {
                            seq: None,
                            state: "failed".into(),
                            reason: "modem offline".into(),
                        });
                    }
                    if track_active {
                        if let Some(a) = &mut s.pota_qso.active {
                            if a.submit_id == chat_id && a.submit_epoch == submit_epoch {
                                a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                                    reason: "modem offline".into(),
                                };
                            }
                        }
                        s.pota_qso.clear_hunter_standby();
                        s.pota_qso.activator_cooldown_until = None;
                    }
                    s.set_last_notice("Modem is offline — Fast-QSO burst not sent.");
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    let seq = resp.extra.get("seq").and_then(|v| v.as_u64()).map(|v| v as u16);
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let cur_epoch = s.conn_epoch;
                            if let Some(seq) = seq {
                                if let Some(m) = s.chat_mut_by_id(chat_id) {
                                    m.tx_seq = Some(seq);
                                    if cur_epoch == submit_epoch {
                                        m.tx_status = Some(ChatTxStatus::Dgram {
                                            epoch: submit_epoch,
                                            seq,
                                            state: "queued".into(),
                                            reason: String::new(),
                                            expires_in_sec: None,
                                        });
                                    } else {
                                        m.tx_status = Some(ChatTxStatus::Terminal {
                                            seq: Some(seq),
                                            state: "canceled".into(),
                                            reason: "modem disconnected".into(),
                                        });
                                    }
                                }
                                if track_active {
                                    let mut matched_active = false;
                                    if let Some(a) = &mut s.pota_qso.active {
                                        if a.submit_id == chat_id && a.submit_epoch == submit_epoch {
                                            a.tx_seq = Some(seq);
                                            matched_active = true;
                                            if cur_epoch == submit_epoch {
                                                a.phase = crate::pota_qso::FastQsoAckPhase::Queued { seq };
                                            } else {
                                                a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                                                    reason: "modem disconnected".into(),
                                                };
                                            }
                                        }
                                    }
                                    if matched_active && cur_epoch != submit_epoch {
                                        s.pota_qso.clear_hunter_standby();
                                        s.pota_qso.activator_cooldown_until = None;
                                    }
                                    if matched_active && cur_epoch == submit_epoch {
                                        // Replay any early `DGRAM_ACK` that raced ahead of this TCP reply.
                                        let early_ack = s
                                            .recent_dgram_acks
                                            .iter()
                                            .rev()
                                            .find(|a| a.epoch == cur_epoch && a.seq == seq)
                                            .cloned();
                                        if let Some(ea) = early_ack {
                                            s.apply_dgram_ack_to_active(
                                                &ea.src,
                                                ea.seq,
                                                ea.ok,
                                                ea.snr_db,
                                                ea.evm_db,
                                                ea.rec_gear,
                                            );
                                        } else if let Some(ls) = s.link_status.clone() {
                                            s.reconcile_active_fast_qso_from_status(&ls, cur_epoch);
                                        }
                                    }
                                }
                                if cur_epoch == submit_epoch {
                                    s.reconcile_dgram_status_for_msg(chat_id);
                                }
                            }
                            // Classic 3-turn (Quick-ACK OFF): arm cooldowns and complete/auto-log
                            // Hunter RR73 ONLY after the daemon actually accepted the DGRAM_TX!
                            if !ack_req && track_active && cur_epoch == submit_epoch {
                                let classic_ctx = s
                                    .pota_qso
                                    .active
                                    .as_ref()
                                    .filter(|a| {
                                        a.submit_id == chat_id && a.submit_epoch == submit_epoch
                                    })
                                    .cloned();
                                if let Some(act) = classic_ctx {
                                    let now = Instant::now();
                                    let eff_role = s.config.pota_qso.effective_role();
                                    match eff_role {
                                        crate::pota_qso::FieldQsoRole::Hunter => {
                                            if matches!(act.stage.as_str(), "EXCH" | "CALL") {
                                                s.pota_qso.hunter_standby_peer = act.peer_call.clone();
                                                s.pota_qso.hunter_standby_started = Some(now);
                                                s.pota_qso.hunter_standby_until = Some(
                                                    now + Duration::from_secs(
                                                        crate::pota_qso::HUNTER_CLASSIC_COOLDOWN_SECS,
                                                    ),
                                                );
                                                s.pota_qso.hunter_standby_working_other = None;
                                                s.pota_qso.hunter_early_unlock_reason = None;
                                            } else if matches!(act.stage.as_str(), "TU" | "REXCH") {
                                                let dial_hz = s
                                                    .link_status
                                                    .as_ref()
                                                    .and_then(|ls| ls.dial_freq_hz);
                                                let manual_hz = s.config.manual_freq_hz;
                                                let rf_hz = crate::adif::effective_rf_freq_hz(
                                                    dial_hz,
                                                    manual_hz,
                                                    act.carrier_hz,
                                                );
                                                let band = rf_hz
                                                    .map(crate::adif::freq_to_band)
                                                    .unwrap_or("");
                                                let cur_my_sig =
                                                    s.config.pota_qso.effective_my_sig();
                                                let cur_my_ref =
                                                    s.config.pota_qso.effective_my_sig_info();
                                                let today = Utc::now().date_naive();
                                                let dupe = crate::pota_qso::is_dupe_qso_with_peer_ref(
                                                    &s.qso_log,
                                                    &act.peer_call,
                                                    band,
                                                    &cur_my_ref,
                                                    &act.their_sig_info,
                                                    today,
                                                );
                                                s.pota_qso.clear_hunter_standby();
                                                let mut did_auto_log = act.auto_logged;
                                                if s.config.pota_qso.auto_log_on_ack
                                                    && !act.auto_logged
                                                    && !dupe
                                                {
                                                    did_auto_log = true;
                                                    if let Some(a_mut) = &mut s.pota_qso.active {
                                                        if a_mut.submit_id == chat_id
                                                            && a_mut.submit_epoch == submit_epoch
                                                        {
                                                            a_mut.auto_logged = true;
                                                        }
                                                    }
                                                    let submode = if act.gear.starts_with('N')
                                                        || act.gear.eq_ignore_ascii_case("G0")
                                                    {
                                                        "OHF500".to_owned()
                                                    } else {
                                                        "OHF2800".to_owned()
                                                    };
                                                    let entry = QsoLogEntry {
                                                        call: act.peer_call.clone(),
                                                        utc: Utc::now(),
                                                        freq_hz: rf_hz,
                                                        submode,
                                                        rst_sent: act.rst_sent.clone(),
                                                        rst_rcvd: if act.rst_rcvd.is_empty() {
                                                            "+00".into()
                                                        } else {
                                                            act.rst_rcvd.clone()
                                                        },
                                                        gridsquare: act.their_grid.clone(),
                                                        comment: "Fast-QSO (RR73)".into(),
                                                        my_call: s
                                                            .config
                                                            .callsign
                                                            .trim()
                                                            .to_ascii_uppercase(),
                                                        my_grid: s.config.grid.trim().to_owned(),
                                                        my_sig: cur_my_sig,
                                                        my_sig_info: cur_my_ref.clone(),
                                                        sig: act.their_sig.clone(),
                                                        sig_info: act.their_sig_info.clone(),
                                                    };
                                                    let logged_call = entry.call.clone();
                                                    s.qso_log.push(entry.clone());
                                                    s.pota_qso.last_auto_logged =
                                                        Some(entry.clone());
                                                    s.pending_auto_logs.push(entry);
                                                    s.pota_qso.remove_from_pileup(&logged_call);
                                                    let s_ref = &mut *s;
                                                    s_ref.pota_qso.refresh_dupes(
                                                        &s_ref.qso_log,
                                                        band,
                                                        &cur_my_ref,
                                                        today,
                                                    );
                                                    s.set_last_notice(format!(
                                                        "Auto-logged QSO with {logged_call} — click Undo to remove."
                                                    ));
                                                }
                                                s.pota_qso.last_completed_call =
                                                    act.peer_call.clone();
                                                s.pota_qso.last_completed_was_dupe =
                                                    dupe && !did_auto_log;
                                                s.pota_qso.last_completed_auto_logged =
                                                    did_auto_log;
                                            }
                                        }
                                        crate::pota_qso::FieldQsoRole::Activator => {
                                            if matches!(act.stage.as_str(), "EXCH" | "TUNEXT") {
                                                s.pota_qso.activator_cooldown_until = Some(
                                                    now + Duration::from_secs(
                                                        crate::pota_qso::ACTIVATOR_CLASSIC_COOLDOWN_SECS,
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            let err = resp.error.unwrap_or_else(|| "Modem rejected the QSO burst".into());
                            if let Some(m) = s.chat_mut_by_id(chat_id) {
                                m.tx_seq = seq;
                                m.tx_status = Some(ChatTxStatus::Terminal {
                                    seq,
                                    state: "failed".into(),
                                    reason: err.clone(),
                                });
                            }
                            if track_active {
                                if let Some(a) = &mut s.pota_qso.active {
                                    if a.submit_id == chat_id && a.submit_epoch == submit_epoch {
                                        a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                                            reason: err.clone(),
                                        };
                                    }
                                }
                                s.pota_qso.clear_hunter_standby();
                                s.pota_qso.activator_cooldown_until = None;
                            }
                            s.set_last_notice(err);
                        }
                    }
                }
                Err(e) => {
                    let err = e.to_string();
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(m) = s.chat_mut_by_id(chat_id) {
                            m.tx_status = Some(ChatTxStatus::Terminal {
                                seq: None,
                                state: "failed".into(),
                                reason: err.clone(),
                            });
                        }
                        if track_active {
                            if let Some(a) = &mut s.pota_qso.active {
                                if a.submit_id == chat_id && a.submit_epoch == submit_epoch {
                                    a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                                        reason: err.clone(),
                                    };
                                }
                            }
                            s.pota_qso.clear_hunter_standby();
                            s.pota_qso.activator_cooldown_until = None;
                        }
                        s.set_last_notice(err);
                    }
                }
            }
            flush_pending_auto_logs_with(&st_c, append_adif);
            wake();
        });
        true
    }

    /// Undo the most recent auto-logged QSO: cancels any unflushed pending write, tombstones any
    /// in-flight async flush so it skips/strips its write, removes it from `AppState.qso_log`, and
    /// atomically strips the matching record from `ohf_qso_log.adi`.
    pub fn undo_last_auto_qso(&self) -> bool {
        let (removed, path_s, was_pending, was_flushing) = {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            let Some(last) = st.pota_qso.last_auto_logged.take() else {
                st.set_last_notice("No recent auto-logged QSO to undo.");
                return false;
            };
            if let Some(pos) = st.qso_log.iter().rposition(|e| e == &last) {
                st.qso_log.remove(pos);
            }
            let was_pending =
                if let Some(ppos) = st.pending_auto_logs.iter().rposition(|e| e == &last) {
                    st.pending_auto_logs.remove(ppos);
                    true
                } else {
                    false
                };
            let was_flushing = if !was_pending && st.flushing_auto_logs.iter().any(|e| e == &last) {
                st.tombstoned_auto_logs.push(last.clone());
                true
            } else {
                false
            };
            let rf = crate::adif::effective_rf_freq_hz(
                st.link_status.as_ref().and_then(|s| s.dial_freq_hz),
                st.config.manual_freq_hz,
                st.active_slot_hz,
            );
            let band = rf.map(crate::adif::freq_to_band).unwrap_or("");
            let my_ref = st.config.pota_qso.effective_my_sig_info();
            st.pota_qso
                .refresh_dupes(&st.qso_log, band, &my_ref, Utc::now().date_naive());
            // Clear stale completed/auto-logged state for the undone callsign so the pill no
            // longer claims "Auto-Logged!" and re-working the station will auto-log cleanly.
            if crate::pota_qso::same_station_callsign(&st.pota_qso.last_completed_call, &last.call) {
                st.pota_qso.clear_completed();
            }
            if let Some(a) = &mut st.pota_qso.active {
                if crate::pota_qso::same_station_callsign(&a.peer_call, &last.call) {
                    a.auto_logged = false;
                    if matches!(
                        a.phase,
                        crate::pota_qso::FastQsoAckPhase::Idle
                            | crate::pota_qso::FastQsoAckPhase::Acked { .. }
                    ) {
                        st.pota_qso.active = None;
                    }
                }
            }
            (
                last,
                st.config.adif_log_path.clone(),
                was_pending,
                was_flushing,
            )
        };
        if was_pending {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!(
                "Undid auto-logged QSO with {} (canceled before disk write).",
                removed.call
            ));
            (self.wake_ui)();
            return true;
        }
        if was_flushing {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!(
                "Undid auto-logged QSO with {} (canceling in-flight ADIF write).",
                removed.call
            ));
            (self.wake_ui)();
            return true;
        }
        let disk_res = crate::adif::remove_adif_record(Path::new(&path_s), &removed);
        {
            let mut st = self.state.lock().unwrap();
            match disk_res {
                Ok(true) => st.set_last_notice(format!(
                    "Undid auto-logged QSO with {} (removed from {path_s}).",
                    removed.call
                )),
                Ok(false) => st.set_last_notice(format!(
                    "Removed {} from session log (record was not found on disk in {path_s}).",
                    removed.call
                )),
                Err(e) => st.set_last_notice(format!(
                    "Removed {} from session log, but ADIF undo failed: {e}",
                    removed.call
                )),
            }
        }
        (self.wake_ui)();
        true
    }

    /// 1-button `OHFD30` Self-Spot in the `2500–2700 Hz` sub-band (Schema 5 `self_spot` with exact
    /// integer RF frequency + `OHF500`/`OHF2800` mode + park ref, or Schema 0 beacon fallback).
    /// Returns `Err(reason)` without transmitting when `my_ref` cannot be encoded in Schema 5.
    pub fn send_pota_ohfd_self_spot(&self) -> Result<String, String> {
        let (dial_hz, slot_hz, is_narrow, cfg, blocked, in_flight_peer) = {
            let st = self.state.lock().unwrap();
            let in_flight = st.pota_qso.in_flight_peer().map(str::to_owned);
            let call = st.config.callsign.trim().to_ascii_uppercase();
            let blocked = call.is_empty()
                || call == "N0CALL"
                || st.ohfd_repeat.active
                || st.ohfd_hop.active;
            let dial = st
                .link_status
                .as_ref()
                .and_then(|s| s.dial_freq_hz)
                .filter(|d| d.is_finite() && *d >= 100_000.0)
                .or_else(|| {
                    (st.config.manual_freq_hz.is_finite() && st.config.manual_freq_hz >= 100_000.0)
                        .then_some(st.config.manual_freq_hz)
                });
            let explicit_narrow =
                st.config.pota_qso.narrow_gear != crate::pota_qso::NarrowQsoGear::Auto;
            let is_narrow = explicit_narrow
                || st.effective_narrow_only()
                || (st.active_slot_hz - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
            (dial, st.active_slot_hz, is_narrow, st.config.pota_qso.clone(), blocked, in_flight)
        };
        if let Some(peer) = in_flight_peer {
            let reason = format!(
                "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX before self-spotting."
            );
            {
                let mut st = self.state.lock().unwrap();
                st.set_last_notice(reason.clone());
            }
            (self.wake_ui)();
            return Err(reason);
        }
        let (schema, payload, summary) = match crate::pota_qso::build_pota_ohfd_self_spot_payload(
            dial_hz, slot_hz, is_narrow, &cfg,
        ) {
            Ok(v) => v,
            Err(reason) => {
                {
                    let mut st = self.state.lock().unwrap();
                    st.set_last_notice(reason.clone());
                }
                (self.wake_ui)();
                return Err(reason);
            }
        };
        if !blocked {
            let mut st = self.state.lock().unwrap();
            st.pota_qso.last_spot_utc = Some(Utc::now());
            st.pota_qso.last_spot_summary = summary.clone();
            st.set_last_notice(format!("Transmitting {summary}..."));
        }
        self.send_ohfd_payload("OHFD30", schema, payload, None);
        Ok(summary)
    }

    pub fn send_file(&self, path: &Path) {
        if self.reject_if_fast_qso_in_flight("sending a file").is_some() {
            return;
        }
        // Check the size before reading a possibly huge file; a missing file falls through to `fs::read`.
        let size_check = fs::metadata(path).map(|m| check_file_size_limit(m.len()));
        if let Ok(Err(e)) = size_check {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("Cannot send file: {e}"));
            (self.wake_ui)();
            return;
        }
        match fs::read(path) {
            Ok(raw) => {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file.bin".into());
                self.send_file_bytes(&name, &raw, Some(path.to_string_lossy().into_owned()));
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.set_last_notice(format!("Failed to read file: {e}"));
                (self.wake_ui)();
            }
        }
    }

    pub fn send_file_bytes(&self, name: &str, raw: &[u8], path_str: Option<String>) {
        if self.reject_if_fast_qso_in_flight("sending a file").is_some() {
            return;
        }
        let is_connected = self
            .state
            .lock()
            .unwrap()
            .link_status
            .as_ref()
            .map(|s| s.state == "CONNECTED")
            .unwrap_or(false);
        if !is_connected {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Connect to a peer first before sending a file.");
            (self.wake_ui)();
            return;
        }
        match pack_file_bytes_payload(name, raw) {
            Ok((stream_bytes, sha256, size)) => {
                let wire_len = stream_bytes.len() as u64;
                let conn = self.conn.lock().unwrap().clone();
                {
                    let mut st = self.state.lock().unwrap();
                    let id = st.next_transfer_id;
                    st.next_transfer_id += 1;
                    let conn_epoch = st.conn_epoch;
                    let stream2_gen = st.stream2_gen;
                    let peer = st
                        .link_status
                        .as_ref()
                        .and_then(|s| s.peer.clone())
                        .unwrap_or_else(|| "PEER".into());
                    st.transfers.push(FileTransferItem {
                        id,
                        dir: TransferDir::Outgoing,
                        name: name.to_owned(),
                        peer,
                        size: wire_len,
                        bytes_done: 0,
                        sha256,
                        sha_ok: Some(true),
                        path: path_str,
                        done: false,
                        error: None,
                        started_utc: Utc::now(),
                        completed_utc: None,
                    });
                    st.stream2_unsubmitted_bytes =
                        st.stream2_unsubmitted_bytes.saturating_add(wire_len);
                    st.push_chat(
                        "FILE",
                        format!("Queued outgoing file '{name}' ({size} B)"),
                        true,
                        true,
                    );
                    // Enqueue inside the `state` lock so daemon RPC order strictly matches card
                    // order even under concurrent `send_file_bytes` calls (#136).
                    self.stream2_queue.push(Stream2RpcJob::SendFile {
                        conn_epoch,
                        stream2_gen,
                        transfer_id: id,
                        wire_len,
                        stream_bytes,
                        conn,
                    });
                }
                self.stream2_queue
                    .ensure_worker_started(&self.state, &self.wake_ui);
                (self.wake_ui)();
            }
            Err(e) => {
                let mut st = self.state.lock().unwrap();
                st.set_last_notice(format!("Failed to pack file: {e}"));
                (self.wake_ui)();
            }
        }
    }

    /// Abort the active outgoing (`TransferDir::Outgoing`) or incoming (`TransferDir::Incoming`)
    /// file transfer on Stream #2 without disconnecting the link.
    pub fn abort_file_transfer(&self, dir: TransferDir) {
        let side = match dir {
            TransferDir::Outgoing => "tx",
            TransferDir::Incoming => "rx",
        };
        self.send_cmd_async(ControlCmd::StreamAbort {
            stream_id: StreamId::File as u8,
            side: side.to_owned(),
        });
    }

    pub fn set_waterfall_fps(&self, fps: u16) {
        {
            let mut st = self.state.lock().unwrap();
            let prof = st.profile_name.clone();
            let portable = st.portable_dir.clone();
            st.config.waterfall_fps = fps;
            let _ = st
                .config
                .save_to_location(prof.as_deref(), portable.as_deref());
        }
        self.send_cmd_async(ControlCmd::SetWaterfallFps { fps });
    }

    /// Defer any active Auto-CQ transmission past a brief post-QSY settle window so Auto-CQ
    /// never keys the transmitter concurrently with a CAT QSY / mode switch / AGC settle.
    fn defer_auto_cq_for_qsy(&self, settle: Duration) {
        if let Ok(mut st) = self.state.lock() {
            defer_auto_cq_locked(&mut st, settle);
        }
    }

    /// Tune transceiver via CAT (when live) or update manual dial frequency, surfacing daemon feedback.
    pub fn set_freq_hz(&self, freq_hz: f64) {
        if !freq_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&freq_hz) {
            if let Ok(mut s) = self.state.lock() {
                s.set_last_notice(format!(
                    "Invalid QSY frequency ({:.4} MHz — expected 0.1–1500 MHz).",
                    freq_hz / 1e6
                ));
            }
            (self.wake_ui)();
            return;
        }
        let was_tx_now = {
            let st = self.state.lock().unwrap();
            st.is_tx_active()
                || st.link_status.as_ref().is_some_and(|l| l.ohfd_tx_active)
                || st.ohfd_hop.phase == crate::ohfd_hop::OhfdHopPhase::Transmitting
        };
        self.stop_ohfd_hop("Manual QSY", true);
        if was_tx_now {
            if let Ok(mut s) = self.state.lock() {
                s.set_last_notice(
                    "Cannot QSY while transmitting or calibrating TX (aborted any active OHFD hop TX).",
                );
            }
            (self.wake_ui)();
            return;
        }
        self.defer_auto_cq_for_qsy(QSY_AUTO_CQ_SETTLE);
        let my_gen = self.qsy_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let qsy_mu = Arc::clone(&self.qsy_mu);
        let qsy_gen = Arc::clone(&self.qsy_gen);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let _qsy_guard = qsy_mu.lock().unwrap_or_else(|e| e.into_inner());
            if qsy_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.config.manual_freq_hz = freq_hz;
                    s.set_last_notice(
                        "Modem is offline — click 'Start / Connect' or start the modem in Setup to QSY.",
                    );
                }
                wake();
                return;
            };
            if send_set_freq_and_apply(&c, &st_c, freq_hz) {
                // Re-anchor the Auto-CQ settle window to the QSY's completion (PR #97 review).
                if let Ok(mut s) = st_c.lock() {
                    defer_auto_cq_locked(&mut s, QSY_AUTO_CQ_SETTLE);
                }
            }
            wake();
        });
    }

    /// Toggle the operator BUSY override and show what the daemon actually did.
    ///
    /// The checkbox reads `link_status.ignore_busy`, so it is updated right away and then
    /// corrected from the daemon's reply (the daemon also pushes a fresh LINK_STATUS).
    pub fn set_ignore_busy(&self, enabled: bool) {
        let prev = {
            let mut st = self.state.lock().unwrap();
            if let Some(ls) = &mut st.link_status {
                let old = ls.ignore_busy;
                if !ls.unattended {
                    ls.ignore_busy = enabled;
                }
                Some(old)
            } else {
                None
            }
        };
        (self.wake_ui)();

        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    if let (Some(ls), Some(old)) = (&mut s.link_status, prev) {
                        ls.ignore_busy = old;
                    }
                    s.set_last_notice(
                        "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetIgnoreBusy { enabled }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let Some(ls) = &mut s.link_status {
                            if let Some(actual) =
                                resp.extra.get("ignore_busy").and_then(|v| v.as_bool())
                            {
                                ls.ignore_busy = actual;
                            } else if !resp.ok {
                                if let Some(old) = prev {
                                    ls.ignore_busy = old;
                                }
                            }
                        }
                        if !resp.ok {
                            s.set_last_notice(
                                resp.error
                                    .unwrap_or_else(|| "Daemon rejected Override BUSY".into()),
                            );
                        }
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (&mut s.link_status, prev) {
                            ls.ignore_busy = old;
                        }
                        s.set_last_notice(e.to_string());
                    }
                    wake();
                }
            }
        });
    }

    pub fn set_tx_hold(&self, enabled: bool) {
        if enabled {
            self.stop_ohfd_repeat("TX Hold active", false);
            let hop_uses_tx = self
                .state
                .lock()
                .unwrap()
                .ohfd_hop
                .config
                .tx_enabled;
            if hop_uses_tx {
                self.stop_ohfd_hop("TX Hold active", false);
            }
        }
        // Optimistic update, reverted (like Override BUSY) if the modem is offline, errors, or refuses,
        // so the top bar never claims a Hold state the modem isn't in.
        let prev = {
            let mut st = self.state.lock().unwrap();
            st.link_status.as_mut().map(|ls| {
                let old = ls.tx_hold;
                ls.tx_hold = enabled;
                old
            })
        };
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let revert = |s: &mut AppState, notice: String| {
                if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                    ls.tx_hold = old;
                }
                s.set_last_notice(notice);
            };
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    revert(&mut s, "Modem is offline — TX Hold not changed.".into());
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetTxHold { enabled }) {
                Ok(resp) if resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(actual)) =
                            (s.link_status.as_mut(), resp.extra.get("tx_hold").and_then(|v| v.as_bool()))
                        {
                            ls.tx_hold = actual;
                        }
                    }
                    wake();
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        revert(&mut s, resp.error.unwrap_or_else(|| "Modem refused TX Hold".into()));
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        revert(&mut s, format!("TX Hold not applied: {e}"));
                    }
                    wake();
                }
            }
        });
    }

    pub fn cancel_pending_tx(&self, seq: Option<u16>, kind: Option<String>) {
        {
            let mut st = self.state.lock().unwrap();
            let mut canceled_active = false;
            if let Some(a) = &mut st.pota_qso.active {
                let seq_matches = seq.is_none() || a.tx_seq == seq;
                let kind_matches = kind
                    .as_deref()
                    .is_none_or(|k| k.trim().to_ascii_uppercase().starts_with("DGRAM"));
                if seq_matches && kind_matches && a.phase.is_in_flight() {
                    a.phase = crate::pota_qso::FastQsoAckPhase::Failed {
                        reason: "canceled".into(),
                    };
                    canceled_active = true;
                }
            }
            if canceled_active {
                st.pota_qso.clear_hunter_standby();
                st.pota_qso.activator_cooldown_until = None;
            }
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::TxCancel { seq, kind });
    }

    pub fn id_now(&self) -> Result<(), String> {
        if let Some(err) = self.reject_if_fast_qso_in_flight("sending CW ID") {
            return Err(err);
        }
        let cw = {
            let st = self.state.lock().unwrap();
            st.link_status
                .as_ref()
                .map(|ls| ls.cw_id_enabled)
                .unwrap_or(st.config.cw_id_enabled)
        };
        self.send_cmd_async(ControlCmd::IdNow {
            text: String::new(),
            cw,
        });
        Ok(())
    }

    pub fn send_beacon_now(&self) -> Result<(), String> {
        if let Some(err) = self.reject_if_fast_qso_in_flight("sending a beacon") {
            return Err(err);
        }
        let (grid, pwr, caps, narrow, slot) = {
            let st = self.state.lock().unwrap();
            (
                st.config.grid.clone(),
                st.config.pwr_dbm,
                st.config.beacon_caps,
                st.config.narrow_only || st.active_slot_hz != 1500.0,
                st.active_slot_hz,
            )
        };
        self.send_cmd_async(ControlCmd::BeaconTx {
            grid: if grid.is_empty() { None } else { Some(grid) },
            pwr_dbm: Some(pwr),
            caps: Some(caps),
            narrow: Some(narrow),
            carrier_hz: Some(slot),
        });
        Ok(())
    }

    /// fix11: change a few Setup fields in memory now; returns what the background save needs.
    ///
    /// The Setup tab edits `st.config` directly, so saving all of it would also write other edits the operator
    /// has not saved yet. Instead only the edited fields are copied into the profile file as it is on disk
    /// (see `persist_settings_fields`, run off the UI thread and without the state lock held).
    fn stage_settings_fields(
        &self,
        edit: &dyn Fn(&mut ClientConfig),
    ) -> (Option<String>, Option<PathBuf>, ClientConfig) {
        let mut st = self.state.lock().unwrap();
        edit(&mut st.config);
        (
            st.profile_name.clone(),
            st.portable_dir.clone(),
            st.config.clone(),
        )
    }

    /// fix11: apply BUSY sensitivity / extra offset to the running daemon now, and save them to client.toml.
    /// The status shows the daemon's actual settings, so the Setup tab can flag a daemon that didn't take them.
    pub fn set_busy_settings_live(&self, sensitivity: String, extra_offset_db: f32) {
        let sens_c = sensitivity.clone();
        let edit = move |cfg: &mut ClientConfig| {
            cfg.busy_sensitivity = sens_c.clone();
            cfg.busy_threshold_offset_db = extra_offset_db;
        };
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_BUSY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_BUSY_SEQ.load(Ordering::SeqCst) != seq {
                return; // a newer live edit is queued; it carries the latest values
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = format!(
                "BUSY sensitivity {} ({:+.1} dB extra)",
                sensitivity, extra_offset_db
            );
            let saved_note = match &saved {
                Ok(_) => "",
                Err(_) => " (saving client.toml failed)",
            };
            let notice = match conn {
                None => format!("{label} saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetBusySettings {
                    sensitivity: sensitivity.clone(),
                    extra_offset_db,
                }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                if let Some(v) = resp.extra.get("busy_sensitivity").and_then(|v| v.as_str()) {
                                    ls.busy_sensitivity = Some(v.to_string());
                                }
                                if let Some(v) = resp.extra.get("busy_threshold_offset_db").and_then(|v| v.as_f64()) {
                                    ls.busy_threshold_offset_db = Some(v);
                                }
                            }
                        }
                        format!("{label} applied to the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} saved{saved_note}, but the modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!("{label} saved{saved_note}, but the modem did not answer ({e}); restart the modem to apply."),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// fix11: apply the pending-TX auto-expire to the running daemon now, and save it to client.toml.
    pub fn set_tx_expire_live(&self, tx_expire_sec: Option<f32>) {
        let edit = move |cfg: &mut ClientConfig| cfg.tx_expire_sec = tx_expire_sec;
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_EXPIRE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_EXPIRE_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = match tx_expire_sec {
                Some(v) => format!("Auto-expire pending TX {v:.0} s"),
                None => "Auto-expire pending TX: never".to_string(),
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetTxExpire { tx_expire_sec }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.tx_expire_sec = resp.extra.get("tx_expire_sec").and_then(|v| v.as_f64());
                            }
                        }
                        format!("{label} applied to the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} saved{saved_note}, but the modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!("{label} saved{saved_note}, but the modem did not answer ({e}); restart the modem to apply."),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Issue #69: toggle 4-Slot 500 Hz RX live on the running daemon and persist to client.toml.
    pub fn set_narrow_slots_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.narrow_slots_enabled = enabled;
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_NARROW_SLOTS_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_NARROW_SLOTS_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = if enabled {
                "4-Slot 500 Hz RX enabled"
            } else {
                "4-Slot 500 Hz RX disabled (1500 Hz single-carrier RX)"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetNarrowSlots {
                    enabled: Some(enabled),
                    slots_hz: None,
                }) {
                    Ok(resp) if resp.ok => {
                        let applied: Vec<f32> = resp
                            .extra
                            .get("narrow_slots_hz")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_f64().map(|f| f as f32))
                                    .collect()
                            })
                            .unwrap_or_else(|| {
                                if enabled {
                                    ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec()
                                } else {
                                    Vec::new()
                                }
                            });
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.narrow_slots_hz = applied;
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Toggle Monitor All QSOs live on the running daemon and persist to client.toml.
    pub fn set_monitor_dgrams_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.monitor_dgrams = enabled;
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_MONITOR_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_MONITOR_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = if enabled {
                "Monitor All QSOs enabled"
            } else {
                "Monitor All QSOs disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetMonitor { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.monitor_dgrams = resp
                                    .extra
                                    .get("monitor_dgrams")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Toggle audio CW ID live on the running daemon and persist to client.toml.
    pub fn set_cw_id_live(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.cw_id_enabled = enabled;
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_CW_ID_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_CW_ID_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = if enabled {
                "CW ID enabled"
            } else {
                "CW ID disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetCwId { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.cw_id_enabled = resp
                                    .extra
                                    .get("cw_id_enabled")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Persist Setup's permanent `500 Hz Narrow Only` option and apply it live when the running
    /// daemon permits (a daemon started with `--narrow-only` stays locked until restarted).
    pub fn set_narrow_only_setup(&self, enabled: bool) {
        let edit = move |cfg: &mut ClientConfig| cfg.narrow_only = enabled;
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_NARROW_ONLY_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_NARROW_ONLY_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let label = if enabled {
                "500 Hz Narrow Only enabled"
            } else {
                "500 Hz Narrow Only disabled"
            };
            let saved_note = if saved.is_ok() { "" } else { " (saving client.toml failed)" };
            let notice = match conn {
                None => format!("{label} and saved; applies on the next modem start{saved_note}."),
                Some(c) => match c.send_cmd(&ControlCmd::SetNarrowOnly { enabled }) {
                    Ok(resp) if resp.ok => {
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.narrow_only = resp
                                    .extra
                                    .get("narrow_only")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(enabled);
                            }
                        }
                        format!("{label} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "{label} and saved{saved_note}, but the running modem refused ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "{label} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    pub fn ptt_test(&self, duration_ms: u16) -> Result<(), String> {
        if let Some(err) = self.reject_if_fast_qso_in_flight("running a PTT test") {
            return Err(err);
        }
        self.send_cmd_async(ControlCmd::PttTest { duration_ms });
        Ok(())
    }

    /// Return the normalized active RF band key (e.g. `"15m"`), if a dial frequency is known.
    pub fn active_band_key(&self) -> Option<String> {
        let st = self.state.lock().unwrap();
        let hz = st
            .link_status
            .as_ref()
            .and_then(|s| s.dial_freq_hz)
            .or_else(|| {
                if st.config.manual_freq_hz.is_finite() && st.config.manual_freq_hz > 0.0 {
                    Some(st.config.manual_freq_hz)
                } else {
                    None
                }
            })?;
        ClientConfig::normalize_tx_gain_band(crate::adif::freq_to_band(hz))
    }

    pub fn set_tx_gain(&self, gain: f32) {
        let clamped = if gain.is_finite() {
            gain.clamp(0.05, 1.0)
        } else {
            return;
        };
        self.send_cmd_async(ControlCmd::SetTxGain { gain: clamped });
    }

    /// Update the live Digital TX Gain AND remember it for the active RF band (persisted to disk
    /// when `persist` is true).
    pub fn set_tx_gain_for_active_band(&self, gain: f32, persist: bool) -> Option<String> {
        let band = self.active_band_key();
        let clamped = {
            let mut st = self.state.lock().unwrap();
            st.config.set_tx_gain_for_band(band.as_deref(), gain)
        };
        self.send_cmd_async(ControlCmd::SetTxGain { gain: clamped });
        if persist {
            self.save_config();
        }
        band
    }

    /// Persist the current `config.tx_gain` as the saved override for the active RF band.
    pub fn save_active_band_tx_gain(&self) -> Option<(String, f32)> {
        let band = self.active_band_key();
        let clamped = {
            let mut st = self.state.lock().unwrap();
            let g = st.config.tx_gain;
            st.config.set_tx_gain_for_band(band.as_deref(), g)
        };
        self.save_config();
        band.map(|b| (b, clamped))
    }

    pub fn calibrate_tx(&self, mode: CalibrateMode) {
        self.calibrate_tx_with_duration(mode, 15.0);
    }

    pub fn calibrate_tx_with_duration(&self, mode: CalibrateMode, duration_sec: f32) {
        if mode == CalibrateMode::Stop {
            self.stop_calibrate_tx();
            return;
        }
        if self
            .reject_if_fast_qso_in_flight("starting TX calibration")
            .is_some()
        {
            return;
        }
        let gain = self.state.lock().unwrap().config.tx_gain.clamp(0.05, 1.0);
        let dur = duration_sec.clamp(1.0, 15.0);
        self.send_cmd_async(ControlCmd::CalibrateTx {
            mode,
            duration_sec: Some(dur),
            gain: Some(gain),
        });
    }

    pub fn stop_calibrate_tx(&self) {
        self.send_cmd_async(ControlCmd::CalibrateTx {
            mode: CalibrateMode::Stop,
            duration_sec: None,
            gain: None,
        });
    }

    /// Synchronous best-effort calibration stop for window exit / shutdown paths.
    pub fn stop_calibrate_tx_sync(&self) {
        if let Some(c) = self.conn.lock().unwrap().clone() {
            let _ = c.send_cmd(&ControlCmd::CalibrateTx {
                mode: CalibrateMode::Stop,
                duration_sec: None,
                gain: None,
            });
        }
    }

    pub fn log_qso(&self, mut entry: QsoLogEntry) {
        let path_s = {
            let mut guard = self.state.lock().unwrap();
            let st = &mut *guard;
            if let Some(eff) = st.coaching.latest_efficiency(Instant::now()) {
                if eff.peer.eq_ignore_ascii_case(entry.call.trim()) && !entry.comment.contains("PPV") {
                    let eb = eff
                        .eb_n0_db
                        .map(|e| format!(", L2 Eb/N0 {e:+.1} dB"))
                        .unwrap_or_default();
                    let tag = format!("{:.0}% PPV ({:.0} bps){eb}", eff.pct_of_ppv, eff.goodput_bps);
                    if entry.comment.trim().is_empty() {
                        entry.comment = tag;
                    } else {
                        entry.comment = format!("{} | {tag}", entry.comment.trim());
                    }
                }
            }
            if entry.my_call.trim().is_empty() {
                entry.my_call = st.config.callsign.trim().to_ascii_uppercase();
            }
            if entry.my_grid.trim().is_empty() {
                entry.my_grid = st.config.grid.trim().to_owned();
            }
            if entry.my_sig.trim().is_empty() && !st.config.pota_qso.effective_my_sig().is_empty() {
                entry.my_sig = st.config.pota_qso.effective_my_sig();
            }
            if entry.my_sig_info.trim().is_empty()
                && !st.config.pota_qso.effective_my_sig_info().is_empty()
            {
                entry.my_sig_info = st.config.pota_qso.effective_my_sig_info();
            }
            let band = entry
                .freq_hz
                .map(crate::adif::freq_to_band)
                .unwrap_or("");
            let my_ref = st.config.pota_qso.effective_my_sig_info();
            let today = Utc::now().date_naive();
            st.qso_log.push(entry.clone());
            st.pota_qso.remove_from_pileup(&entry.call);
            st.pota_qso
                .refresh_dupes(&st.qso_log, band, &my_ref, today);
            st.config.adif_log_path.clone()
        };
        if let Err(e) = append_adif(Path::new(&path_s), &entry) {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("ADIF write error: {e}"));
        } else {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(format!("Logged QSO with {} to {path_s}", entry.call));
        }
        (self.wake_ui)();
    }

    pub fn clear_heard(&self) {
        self.state.lock().unwrap().heard.clear();
        (self.wake_ui)();
    }

    pub fn save_config(&self) {
        {
            let mut st = self.state.lock().unwrap();
            migrate_saved_audio_devices(&mut st);
        }
        let res = {
            let st = self.state.lock().unwrap();
            st.config
                .save_to_location(st.profile_name.as_deref(), st.portable_dir.as_deref())
        };
        if let Err(e) = res {
            self.state.lock().unwrap().set_last_notice(format!("Config save failed: {e}"));
        }
    }

    /// Switch the active regional bandplan profile, persist config, and apply live to `ohf-modemd`.
    pub fn set_bandplan_profile(&self, profile_id: &str) -> Result<String, String> {
        self.stop_ohfd_hop("Bandplan profile changed", false);
        let (profile, enforce) = {
            let mut st = self.state.lock().unwrap();
            let entry = st
                .bandplan_registry
                .get(profile_id)
                .ok_or_else(|| format!("Unknown bandplan profile {profile_id:?}"))?;
            let p = entry.profile.clone();
            st.config.bandplan_profile_id = p.id.clone();
            let enf = st.config.enforce_bandplan;
            st.set_last_notice(format!("Bandplan profile set to {} ({})", p.name, p.id));
            (p, enf)
        };
        self.save_config();
        (self.wake_ui)();
        let name = profile.name.clone();
        self.push_profile_to_daemon(profile, Some(enforce));
        Ok(name)
    }

    /// Toggle whether voluntary `bandplan` segment limits are hard-enforced like legal limits.
    pub fn set_enforce_bandplan(&self, enabled: bool) {
        {
            let mut st = self.state.lock().unwrap();
            st.config.enforce_bandplan = enabled;
            if let Some(ls) = st.link_status.as_mut() {
                ls.enforce_bandplan = enabled;
            }
            st.set_last_notice(if enabled {
                "Bandplan bandwidth enforcement enabled (strict)."
            } else {
                "Bandplan bandwidth enforcement set to advisory warnings."
            });
        }
        self.save_config();
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::SetEnforceBandplan { enabled });
    }

    // -----------------------------------------------------------------------
    // v0.5.2 Shared-Channel #TALKGROUP Roundtable, 1-Hop Relay & FLAMP Bulletins
    // -----------------------------------------------------------------------

    pub fn join_talkgroup(&self, group: &str) {
        let trimmed = group.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot join talkgroup.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::JoinTalkgroup { group: trimmed }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let norm = resp
                                .extra
                                .get("group")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_owned();
                            s.set_last_notice(format!("Joined talkgroup {norm}"));
                        } else {
                            s.set_last_notice(format!(
                                "Join talkgroup failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Join talkgroup RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn leave_talkgroup(&self, group: &str) {
        let trimmed = group.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.send_cmd_async(ControlCmd::LeaveTalkgroup { group: trimmed });
    }

    /// Transmit a chat datagram (`StreamId::Chat`) addressed to a `#TALKGROUP` and mirror it in `talkgroup_feed`.
    pub fn send_talkgroup_chat(
        &self,
        group: &str,
        text: &str,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) -> Result<(), String> {
        let trimmed = text.trim();
        let raw_g = group.trim();
        if trimmed.is_empty() || raw_g.is_empty() {
            return Err("Talkgroup and message must not be empty.".into());
        }
        if let Some(err) = self.reject_if_fast_qso_in_flight("sending a talkgroup message") {
            return Err(err);
        }
        let norm_g = if raw_g.starts_with('#') {
            raw_g.to_ascii_uppercase()
        } else {
            format!("#{}", raw_g.to_ascii_uppercase())
        };
        {
            let mut st = self.state.lock().unwrap();
            let orig = st.config.callsign.trim().to_ascii_uppercase();
            if st.talkgroup_feed.len() >= MAX_TALKGROUP_HISTORY {
                st.talkgroup_feed.pop_front();
            }
            st.talkgroup_feed.push_back(TalkgroupMessage {
                ts: Utc::now(),
                group: norm_g.clone(),
                orig,
                via: None,
                hop: 0,
                seq: 0,
                gear: gear.clone().unwrap_or_default(),
                snr_db: None,
                outgoing: true,
                text: trimmed.to_owned(),
            });
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::DgramTx {
            dst: norm_g,
            data_b64: B64.encode(trimmed.as_bytes()),
            gear,
            stream_id: StreamId::Chat as u8,
            seq: None,
            rv: 0,
            ack_req: false,
            carrier_hz,
            backoff_ms: 0.0,
            max_retries: None,
            retry_timeout_sec: None,
        });
        Ok(())
    }

    pub fn set_relay_enabled(&self, enabled: bool) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot change relay state.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetRelay { enabled }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let on = resp
                                .extra
                                .get("relay_enabled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(enabled);
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.relay_enabled = on;
                            }
                            s.set_last_notice(if on {
                                "Attended 1-hop skip-zone relay ENABLED."
                            } else {
                                "Attended 1-hop skip-zone relay disabled."
                            });
                        } else {
                            s.set_last_notice(format!(
                                "Relay toggle refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Relay RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn relay_last_talkgroup(&self, group: Option<String>) {
        if self
            .reject_if_fast_qso_in_flight("relaying a talkgroup message")
            .is_some()
        {
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot relay.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::RelayLast { group }) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let seq = resp.extra.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                            s.set_last_notice(format!("Queued manual 1-hop relay (seq={seq})."));
                        } else {
                            s.set_last_notice(format!(
                                "Manual relay refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Manual relay RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn send_bulletin(
        &self,
        dst: &str,
        title: &str,
        bytes: Vec<u8>,
        gear: Option<String>,
        compress: bool,
        carrier_hz: Option<f32>,
    ) -> Result<(), String> {
        if let Some(err) = self.reject_if_fast_qso_in_flight("sending a bulletin") {
            return Err(err);
        }
        if bytes.is_empty() {
            let msg = "Bulletin payload is empty.".to_owned();
            self.state.lock().unwrap().set_last_notice(msg.clone());
            (self.wake_ui)();
            return Err(msg);
        }
        if bytes.len() > ohf_proto::MAX_BULLETIN_BYTES {
            let msg = format!(
                "Bulletin too large ({} B; max {} B / 64 KiB).",
                bytes.len(),
                ohf_proto::MAX_BULLETIN_BYTES
            );
            self.state.lock().unwrap().set_last_notice(msg.clone());
            (self.wake_ui)();
            return Err(msg);
        }
        let dst_norm = dst.trim().to_ascii_uppercase();
        let title_owned = title.trim().to_owned();
        let b64 = B64.encode(&bytes);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot send bulletin.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::BulletinSend {
                dst: dst_norm.clone(),
                title: title_owned.clone(),
                data_b64: b64,
                gear,
                carrier_hz,
                compress,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let bid = resp.extra.get("bid").and_then(|v| v.as_u64()).unwrap_or(0);
                            let nblk = resp
                                .extra
                                .get("total_blocks")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            s.set_last_notice(format!(
                                "Queued bulletin '{title_owned}' to {dst_norm} (bid={bid}, {nblk} blocks)."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Bulletin send failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Bulletin send RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
        Ok(())
    }

    pub fn send_bulletin_file(
        &self,
        dst: &str,
        path: &Path,
        gear: Option<String>,
        compress: bool,
        carrier_hz: Option<f32>,
    ) {
        match read_bulletin_file(path) {
            Ok(bytes) => {
                let title = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("bulletin.bin");
                let _ = self.send_bulletin(dst, title, bytes, gear, compress, carrier_hz);
            }
            Err(e) => {
                self.state.lock().unwrap().set_last_notice(e);
                (self.wake_ui)();
            }
        }
    }

    pub fn request_bulletin_fills(
        &self,
        orig: &str,
        bid: u16,
        dst: &str,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) {
        if self
            .reject_if_fast_qso_in_flight("requesting bulletin fills")
            .is_some()
        {
            return;
        }
        let orig_u = orig.trim().to_ascii_uppercase();
        let dst_u = dst.trim().to_ascii_uppercase();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot request fills.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::BulletinReqFills {
                bid,
                orig: orig_u.clone(),
                dst: dst_u.clone(),
                gear,
                carrier_hz,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            s.set_last_notice(format!(
                                "Queued fill request for {orig_u} bid={bid} -> {dst_u}."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Fill request failed: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Fill request RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    /// `orig` is the bulletin's author (needed when bulletins from two stations share `bid`).
    #[allow(clippy::too_many_arguments)]
    pub fn send_bulletin_fills(
        &self,
        bid: u16,
        orig: Option<String>,
        dst: Option<String>,
        blocks: Vec<u16>,
        include_header: bool,
        gear: Option<String>,
        carrier_hz: Option<f32>,
    ) {
        if self
            .reject_if_fast_qso_in_flight("sending bulletin fills")
            .is_some()
        {
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot send fills.");
                }
                wake();
                return;
            };
            let orig_u = orig.map(|o| o.trim().to_ascii_uppercase()).filter(|o| !o.is_empty());
            let cmd = ControlCmd::BulletinSendFills {
                bid,
                orig: orig_u.clone(),
                dst,
                gear,
                carrier_hz,
                blocks,
                include_header,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            let q = resp.extra.get("queued").and_then(|v| v.as_u64()).unwrap_or(0);
                            if let Some(item) = s.bulletins.iter_mut().find(|b| {
                                b.bid == bid && orig_u.as_ref().is_none_or(|o| &b.orig == o)
                            }) {
                                item.pending_fill_blocks.clear();
                                item.pending_fill_requesters.clear();
                                item.want_header = false;
                            }
                            s.set_last_notice(format!(
                                "Queued {q} fill frame(s) for bulletin bid={bid}."
                            ));
                        } else {
                            s.set_last_notice(format!(
                                "Send fills refused: {}",
                                resp.error.unwrap_or_else(|| "rejected".into())
                            ));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Send fills RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    // -----------------------------------------------------------------------
    // v0.5.2 Fail-Safe Coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`)
    // -----------------------------------------------------------------------

    pub fn propose_qsy(
        &self,
        freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<String>,
        confirmed: bool,
    ) {
        if self
            .reject_if_fast_qso_in_flight("proposing coordinated QSY")
            .is_some()
        {
            return;
        }
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot propose coordinated QSY.");
                }
                wake();
                return;
            };
            let cmd = ControlCmd::QsyPropose {
                freq_hz,
                fallback_sec,
                narrow,
                reason: reason.clone(),
                confirmed,
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if resp.ok {
                            s.pending_qsy_confirm = None;
                            s.set_last_notice(format!(
                                "Proposed coordinated QSY to {:.4} MHz.",
                                freq_hz / 1e6
                            ));
                        } else {
                            let err = resp.error.clone().unwrap_or_else(|| "rejected".into());
                            let needs_confirm = !confirmed
                                && resp.extra.get("needs_confirm").and_then(|v| v.as_bool())
                                    == Some(true);
                            if needs_confirm {
                                s.pending_qsy_confirm = Some(PendingQsyConfirm {
                                    freq_hz,
                                    fallback_sec,
                                    narrow,
                                    reason,
                                    message: err.clone(),
                                });
                                s.set_last_notice(format!(
                                    "QSY needs confirmation: {err} (TUI: rerun /qsy-peer with --confirm)"
                                ));
                            } else {
                                s.set_last_notice(format!("QSY proposal refused: {err}"));
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("QSY proposal RPC failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    pub fn respond_qsy(&self, accept: bool, qid: Option<u16>) -> Result<(), String> {
        if accept {
            if let Some(err) = self.reject_if_fast_qso_in_flight("accepting coordinated QSY") {
                return Err(err);
            }
        }
        {
            let mut st = self.state.lock().unwrap();
            st.pending_qsy = None;
        }
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — cannot respond to QSY.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::QsyRespond { accept, qid }) {
                Ok(resp) if !resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!(
                            "QSY response error: {}",
                            resp.error.unwrap_or_else(|| "rejected".into())
                        ));
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("QSY response RPC failed: {e}"));
                    }
                }
                _ => {}
            }
            wake();
        });
        Ok(())
    }

    pub fn cancel_qsy(&self) {
        {
            let mut st = self.state.lock().unwrap();
            st.pending_qsy = None;
            st.pending_qsy_confirm = None;
        }
        (self.wake_ui)();
        self.send_cmd_async(ControlCmd::QsyCancel);
    }

    /// Apply a Setup change to the QSY auto-accept policy: store it in the config and, when a
    /// modem is attached (managed or remote), push it to the running daemon. Offline, the
    /// config reaches the daemon as `--no-qsy-auto-same-band` / `--auto-bands` at start.
    pub fn set_qsy_config_live(&self, auto_accept_same_band: Option<bool>, auto_bands: Option<Vec<String>>) {
        {
            let mut st = self.state.lock().unwrap();
            if let Some(a) = auto_accept_same_band {
                st.config.qsy_auto_same_band = a;
            }
            if let Some(ref b) = auto_bands {
                st.config.qsy_auto_bands = b.clone();
            }
        }
        if self.conn.lock().unwrap().is_none() {
            return;
        }
        self.send_cmd_async(ControlCmd::SetQsyConfig {
            auto_accept_same_band,
            auto_bands,
        });
    }

    /// Update Deep-SNR `OHFD30/60/120` configuration in local state and push live to the daemon.
    pub fn set_ohfd_config_live(
        &self,
        enabled: Option<bool>,
        center_hz: Option<f32>,
        save_captures: Option<bool>,
    ) {
        let valid_center = match center_hz {
            Some(f) if f.is_finite() && (400.0..=3_200.0).contains(&f) => Some(f),
            Some(_) => return,
            None => None,
        };
        {
            let mut st = self.state.lock().unwrap();
            if let Some(e) = enabled {
                st.config.ohfd_enabled = e;
            }
            if let Some(f) = valid_center {
                st.config.ohfd_center_hz = f;
            }
        }
        if self.conn.lock().unwrap().is_none() {
            return;
        }
        self.send_cmd_async(ControlCmd::SetOhfdConfig {
            enabled,
            center_hz: valid_center,
            save_captures,
        });
    }

    /// Transmit a single Deep-SNR `OHFD30` / `OHFD60` / `OHFD120` beacon or short-text frame.
    pub fn send_ohfd_beacon(&self, tier: &str, text_note: Option<&str>) {
        let note = text_note.map(str::trim).unwrap_or("");
        let (schema, payload) = if note.is_empty() {
            (0u8, serde_json::json!({ "kind": "beacon", "caps": 0, "tag": "" }))
        } else {
            (
                4u8,
                serde_json::json!({ "kind": "short_text", "category": 0, "text": note }),
            )
        };
        self.send_ohfd_payload(tier, schema, payload, None);
    }

    /// Transmit an `OHFD30` / `OHFD60` / `OHFD120` Beacon (schema 0) or Short Text (schema 4) frame.
    pub fn send_ohfd_beacon_or_text(
        &self,
        tier: &str,
        is_short_text: bool,
        text: &str,
        offset_hz: Option<f32>,
    ) {
        let trimmed = text.trim();
        let (schema, payload) = if is_short_text {
            (
                4u8,
                serde_json::json!({
                    "kind": "short_text",
                    "category": 0,
                    "text": trimmed,
                }),
            )
        } else {
            (
                0u8,
                serde_json::json!({
                    "kind": "beacon",
                    "caps": 0,
                    "tag": trimmed.to_ascii_uppercase(),
                }),
            )
        };
        self.send_ohfd_payload(tier, schema, payload, offset_hz);
    }

    /// Transmit an `OHFD30` / `OHFD60` / `OHFD120` frame with explicit schema, JSON payload, and optional Hz offset.
    ///
    /// Refused (with a notice) when a non-zero OHFD drive backoff is set but the connected daemon
    /// does not advertise `ohfd_tx_backoff_supported`: an older daemon would drop the field and key
    /// the constant-envelope frame at full drive (PR #100 review).
    pub fn send_ohfd_payload(
        &self,
        tier: &str,
        schema: u8,
        payload: serde_json::Value,
        offset_hz: Option<f32>,
    ) {
        if self
            .reject_if_fast_qso_in_flight("transmitting an OHFD frame")
            .is_some()
        {
            return;
        }
        let (callsign, grid, pwr_dbm, backoff_db, repeat_active, hop_active) = {
            let st = self.state.lock().unwrap();
            (
                st.config.callsign.trim().to_ascii_uppercase(),
                st.config.grid.trim().to_ascii_uppercase(),
                st.config.effective_ohfd_tx_power_dbm(),
                st.config.ohfd_tx_backoff_db_clamped(),
                st.ohfd_repeat.active,
                st.ohfd_hop.active,
            )
        };
        if repeat_active {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(
                "Stop the active OHFD repeat sequence before sending a single-shot OHFD frame.",
            );
            (self.wake_ui)();
            return;
        }
        if hop_active {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(
                "Stop active OHFD band hopping before sending a single-shot OHFD frame.",
            );
            (self.wake_ui)();
            return;
        }
        if callsign.is_empty() || callsign == "N0CALL" {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice("Set your callsign first before transmitting an OHFD beacon.");
            (self.wake_ui)();
            return;
        }
        let is_connected = self.conn.lock().unwrap().is_some();
        if let Some(msg) = {
            let st = self.state.lock().unwrap();
            ohfd_backoff_unsupported_notice(st.link_status.as_ref(), is_connected, backoff_db)
        } {
            let mut st = self.state.lock().unwrap();
            st.set_last_notice(msg);
            (self.wake_ui)();
            return;
        }
        let tier_upper = tier.trim().to_ascii_uppercase();
        // OHFD carries the SSID in its own field; the callsign alphabet has no '-'.
        let (base_call, ssid) = split_callsign_ssid(&callsign);
        let cmd = ControlCmd::OhfdTx {
            tier: if tier_upper.is_empty() {
                "OHFD30".to_owned()
            } else {
                tier_upper
            },
            callsign: Some(base_call),
            ssid,
            grid: if grid.is_empty() { None } else { Some(grid) },
            power_dbm: pwr_dbm,
            seq: None,
            schema,
            payload,
            offset_hz,
            tx_backoff_db: Some(backoff_db),
        };
        let captured_epoch = self.state.lock().unwrap().conn_epoch;
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice(
                        "Modem is offline — click 'Save & Start / Restart Modem' in Setup first.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.record_ohfd_tx_reply(&cmd, &resp, "Single", true, captured_epoch);
                        if !resp.ok {
                            s.set_last_notice(
                                resp.error
                                    .unwrap_or_else(|| "Daemon rejected OHFD_TX".into()),
                            );
                        }
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        let msg = format!("OHFD_TX failed: {e}");
                        // Skip inserting a duplicate failed row if the connection already dropped
                        // and `on_modem_disconnected` transitioned the in-flight `sending` row.
                        if s.conn_epoch == captured_epoch {
                            let err_resp = ohf_proto::ControlResp {
                                ok: false,
                                cmd: Some("OHFD_TX".into()),
                                error: Some(msg.clone()),
                                extra: BTreeMap::new(),
                            };
                            s.record_ohfd_tx_reply(&cmd, &err_resp, "Single", true, captured_epoch);
                        }
                        s.set_last_notice(msg);
                    }
                    wake();
                }
            }
        });
    }

    /// Immediately abort an active `OHFD` transmission (and stop any active OHFD repeat sequence)
    /// without latching global TX Hold.
    pub fn abort_ohfd_tx(&self) {
        self.stop_ohfd_repeat("Aborted by operator", false);
        self.stop_ohfd_hop("Aborted by operator", false);
        self.send_cmd_async(ControlCmd::OhfdAbort);
    }

    /// Start an attended repeating OHFD TX sequence with tier cycling, cool-down pause,
    /// additive timing jitter, offset mode, optional downward power stepping, and auto-stop cap.
    pub fn start_ohfd_repeat(self: &Arc<Self>, raw_cfg: crate::ohfd_seq::OhfdRepeatConfig) {
        use crate::ohfd_seq::{
            compute_step_drive_and_power, next_jitter_sec, ohfd_tier_duration_sec,
            seed_jitter_rng, OhfdPowerStep, OhfdRepeatPhase, OhfdRepeatStatus,
            OHFD_REPEAT_BUSY_RETRY_SEC, OHFD_REPEAT_LAUNCH_TIMEOUT_SEC,
        };

        let cfg = raw_cfg.sanitized();
        let is_connected = self.conn.lock().unwrap().is_some();

        // Pre-flight validation under state lock (same safety gates as single-shot OHFD_TX).
        if self
            .reject_if_fast_qso_in_flight("starting OHFD repeat")
            .is_some()
        {
            return;
        }
        {
            let mut st = self.state.lock().unwrap();
            let callsign = st.config.callsign.trim().to_ascii_uppercase();
            if callsign.is_empty() || callsign == "N0CALL" {
                st.set_last_notice(
                    "Set your callsign first before starting repeating OHFD transmissions.",
                );
                (self.wake_ui)();
                return;
            }
            if !is_connected || !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice(
                    "Modem is offline — start or connect the modem before starting OHFD repeat.",
                );
                (self.wake_ui)();
                return;
            }
            let Some(ls) = st.link_status.as_ref() else {
                st.set_last_notice(
                    "Waiting for daemon status before starting OHFD repeat — try again in a moment.",
                );
                (self.wake_ui)();
                return;
            };
            if ls.unattended {
                st.set_last_notice("OHFD repeat refused in unattended mode.");
                (self.wake_ui)();
                return;
            }
            if ls.tx_hold {
                st.set_last_notice("Release TX Hold before starting OHFD repeat.");
                (self.wake_ui)();
                return;
            }
            if ls.state != "IDLE" {
                let state_s = ls.state.clone();
                st.set_last_notice(format!(
                    "Cannot start OHFD repeat while link session is {state_s}."
                ));
                (self.wake_ui)();
                return;
            }
            if ls.ohfd_tx_active
                || (st.ohfd_repeat.active
                    && matches!(
                        st.ohfd_repeat.phase,
                        OhfdRepeatPhase::Launching { .. } | OhfdRepeatPhase::Transmitting { .. }
                    ))
            {
                st.set_last_notice("Wait for the active OHFD transmission to finish first.");
                (self.wake_ui)();
                return;
            }
            // Check backoff support whenever base backoff > 0 OR power stepping will apply backoff.
            let base_bk = st.config.ohfd_tx_backoff_db_clamped();
            if base_bk == 0.0
                && cfg.power_step != OhfdPowerStep::Constant
                && !ls.ohfd_tx_backoff_supported
            {
                st.set_last_notice(
                    "Connected daemon does not support OHFD drive backoff required by Power Step — set Step to Constant or upgrade ohf-modemd.",
                );
                (self.wake_ui)();
                return;
            }
            if let Some(msg) =
                ohfd_backoff_unsupported_notice(st.link_status.as_ref(), is_connected, base_bk)
            {
                st.set_last_notice(msg);
                (self.wake_ui)();
                return;
            }
        }

        // Prevent Auto-CQ, Band Hopping, and OHFD Repeat from contending for PTT / CAT.
        self.stop_auto_cq("OHFD repeat started");
        self.stop_ohfd_hop("OHFD repeat started", false);

        let now = Instant::now();
        let first_tier = cfg.tier_plan.tier_for_step(0).to_owned();
        // Bump generation BEFORE publishing the new repeat state so any prior worker thread
        // immediately observes its generation is stale and exits without racing TX #1.
        let my_gen = {
            let mut st = self.state.lock().unwrap();
            let gen_id = self.ohfd_repeat_gen.fetch_add(1, Ordering::SeqCst) + 1;
            st.ohfd_repeat = OhfdRepeatStatus {
                active: true,
                config: cfg.clone(),
                phase: OhfdRepeatPhase::Waiting {
                    wait_until: now,
                    total_wait_sec: 0,
                    next_tier: first_tier.clone(),
                    deferred_busy: false,
                },
                sent_count: 0,
                last_tier: None,
                last_offset_hz: None,
                last_backoff_db: None,
                last_power_dbm: None,
                last_stop_reason: None,
            };
            let max_lbl = cfg
                .max_tx
                .map(|m| format!("{m} TX"))
                .unwrap_or_else(|| "until stopped".to_owned());
            st.set_last_notice(format!(
                "OHFD repeat started: {} · pause {}s{} · {} · {} · {max_lbl}.",
                cfg.tier_plan.label(),
                cfg.gap_sec,
                if cfg.jitter_max_sec > 0 {
                    format!(" +0..{}s", cfg.jitter_max_sec)
                } else {
                    String::new()
                },
                cfg.offset_plan.label(),
                cfg.power_step.label(),
            ));
            gen_id
        };
        (self.wake_ui)();

        let ctrl_c = Arc::clone(self);
        let spawn_res = thread::Builder::new()
            .name("ohf-ohfd-repeat".into())
            .spawn(move || {
                let mut rng = seed_jitter_rng(my_gen);
                let mut last_ui_tick = Instant::now();

                loop {
                    if ctrl_c.ohfd_repeat_gen.load(Ordering::SeqCst) != my_gen {
                        break;
                    }

                    struct PendingOhfdDispatch {
                        cmd: ControlCmd,
                        tier: String,
                        offset_hz: Option<f32>,
                        step_bk: f32,
                        step_pwr: Option<i8>,
                        prev_tx_count: u64,
                    }
                    let mut dispatch_cmd: Option<PendingOhfdDispatch> = None;
                    let mut should_exit = false;
                    let mut wake_now = false;

                    {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if !st.ohfd_repeat.active {
                            break;
                        }
                        let now = Instant::now();
                        let conn_ok = matches!(st.conn_state, ConnectionState::Connected { .. });
                        let ls_opt = st.link_status.clone();

                        // Hard stop conditions (attended safety & link ownership).
                        if !conn_ok {
                            let n = st.ohfd_repeat.sent_count;
                            st.ohfd_repeat.stop(format!("Modem disconnected ({n} TX sent)"));
                            st.set_last_notice("OHFD repeat stopped: modem disconnected.");
                            should_exit = true;
                            wake_now = true;
                        } else if ls_opt.as_ref().is_some_and(|l| l.unattended) {
                            let n = st.ohfd_repeat.sent_count;
                            st.ohfd_repeat.stop(format!("Unattended mode ({n} TX sent)"));
                            st.set_last_notice("OHFD repeat stopped: unattended mode enabled.");
                            should_exit = true;
                            wake_now = true;
                        } else if ls_opt.as_ref().is_some_and(|l| l.tx_hold) {
                            let n = st.ohfd_repeat.sent_count;
                            st.ohfd_repeat.stop(format!("TX Hold active ({n} TX sent)"));
                            st.set_last_notice("OHFD repeat stopped: TX Hold active.");
                            should_exit = true;
                            wake_now = true;
                        } else if ls_opt.as_ref().is_some_and(|l| l.state != "IDLE") {
                            let state_s = ls_opt
                                .as_ref()
                                .map(|l| l.state.as_str())
                                .unwrap_or("ACTIVE");
                            let n = st.ohfd_repeat.sent_count;
                            st.ohfd_repeat
                                .stop(format!("Link session {state_s} ({n} TX sent)"));
                            st.set_last_notice(format!(
                                "OHFD repeat stopped: link session {state_s}."
                            ));
                            should_exit = true;
                            wake_now = true;
                        } else {
                            let tx_active_now = ls_opt.as_ref().is_some_and(|l| l.ohfd_tx_active);
                            let tx_count_now = ls_opt.as_ref().map(|l| l.ohfd_tx_count).unwrap_or(0);
                            let phase = st.ohfd_repeat.phase.clone();

                            match phase {
                                OhfdRepeatPhase::Idle => {
                                    st.ohfd_repeat.active = false;
                                    should_exit = true;
                                }
                                OhfdRepeatPhase::Launching {
                                    started_at,
                                    tier,
                                    expected_dur_sec,
                                    prev_tx_count,
                                } => {
                                    if tx_active_now {
                                        st.ohfd_repeat.phase = OhfdRepeatPhase::Transmitting {
                                            started_at,
                                            tier,
                                            expected_dur_sec,
                                            prev_tx_count,
                                        };
                                        wake_now = true;
                                    } else if tx_count_now > prev_tx_count {
                                        // Fast/mock TX finished before status poll saw active=true.
                                        let done = st
                                            .ohfd_repeat
                                            .config
                                            .max_tx
                                            .is_some_and(|m| st.ohfd_repeat.sent_count >= m);
                                        if done {
                                            let n = st.ohfd_repeat.sent_count;
                                            let msg = format!("Completed ({n} TX sent)");
                                            st.ohfd_repeat.stop(msg.clone());
                                            st.set_last_notice(format!("OHFD repeat finished: {msg}."));
                                            should_exit = true;
                                        } else {
                                            let jitter = next_jitter_sec(
                                                &mut rng,
                                                st.ohfd_repeat.config.jitter_max_sec,
                                            );
                                            let wait_s = st.ohfd_repeat.config.gap_sec + jitter;
                                            let next_tier = st
                                                .ohfd_repeat
                                                .config
                                                .tier_plan
                                                .tier_for_step(st.ohfd_repeat.sent_count)
                                                .to_owned();
                                            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                                wait_until: now + Duration::from_secs(wait_s as u64),
                                                total_wait_sec: wait_s,
                                                next_tier,
                                                deferred_busy: false,
                                            };
                                        }
                                        wake_now = true;
                                    } else if now.duration_since(started_at)
                                        >= Duration::from_secs_f64(OHFD_REPEAT_LAUNCH_TIMEOUT_SEC)
                                    {
                                        // Daemon accepted OHFD_TX but never confirmed TX active or
                                        // incremented ohfd_tx_count (e.g. background TX failed/aborted).
                                        let reason = ls_opt
                                            .as_ref()
                                            .and_then(|l| l.ohfd_last_error.clone())
                                            .unwrap_or_else(|| {
                                                "Daemon did not confirm OHFD TX start within 10s"
                                                    .to_owned()
                                            });
                                        st.ohfd_repeat.stop(reason.clone());
                                        st.set_last_notice(format!("OHFD repeat stopped: {reason}"));
                                        should_exit = true;
                                        wake_now = true;
                                    }
                                }
                                OhfdRepeatPhase::Transmitting {
                                    started_at,
                                    expected_dur_sec,
                                    prev_tx_count,
                                    ..
                                } => {
                                    let finished = (!tx_active_now
                                        && (tx_count_now > prev_tx_count
                                            || now.duration_since(started_at)
                                                >= Duration::from_secs(2)))
                                        || now.duration_since(started_at)
                                            >= Duration::from_secs_f64(expected_dur_sec + 30.0);
                                    if finished {
                                        let done = st
                                            .ohfd_repeat
                                            .config
                                            .max_tx
                                            .is_some_and(|m| st.ohfd_repeat.sent_count >= m);
                                        if done {
                                            let n = st.ohfd_repeat.sent_count;
                                            let msg = format!("Completed ({n} TX sent)");
                                            st.ohfd_repeat.stop(msg.clone());
                                            st.set_last_notice(format!("OHFD repeat finished: {msg}."));
                                            should_exit = true;
                                        } else {
                                            let jitter = next_jitter_sec(
                                                &mut rng,
                                                st.ohfd_repeat.config.jitter_max_sec,
                                            );
                                            let wait_s = st.ohfd_repeat.config.gap_sec + jitter;
                                            let next_tier = st
                                                .ohfd_repeat
                                                .config
                                                .tier_plan
                                                .tier_for_step(st.ohfd_repeat.sent_count)
                                                .to_owned();
                                            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                                wait_until: now + Duration::from_secs(wait_s as u64),
                                                total_wait_sec: wait_s,
                                                next_tier,
                                                deferred_busy: false,
                                            };
                                        }
                                        wake_now = true;
                                    }
                                }
                                OhfdRepeatPhase::Waiting {
                                    wait_until,
                                    next_tier,
                                    ..
                                } => {
                                    // If another TX / PTT occurs while waiting, push wait_until out
                                    // by a full cool-down gap so PA thermal cool-down is never violated.
                                    let any_tx_now = tx_active_now
                                        || ls_opt.as_ref().is_some_and(|l| l.calibrating_tx)
                                        || (st.waterfall.state_flags & state_flags::PTT) != 0;
                                    if any_tx_now {
                                        let cooldown = st.ohfd_repeat.config.gap_sec;
                                        let hold = now + Duration::from_secs(cooldown as u64);
                                        if wait_until < hold {
                                            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                                wait_until: hold,
                                                total_wait_sec: cooldown,
                                                next_tier,
                                                deferred_busy: true,
                                            };
                                            wake_now = true;
                                        }
                                    } else if now >= wait_until {
                                        // Only defer OHFD repeat for active TX/PTT, incoming L2
                                        // frame sync, or queued L2 traffic — NOT passive passband
                                        // BUSY (which covers 300–2480 Hz OHF500 traffic and other
                                        // OHFD beacons in the 2500–2700 Hz multi-signal sub-band).
                                        let wf_flags = st.waterfall.state_flags;
                                        let wf_mask = state_flags::PTT | state_flags::RX_SYNC;
                                        let wf_busy = (wf_flags & wf_mask) != 0;
                                        let ls_busy = st.pota_qso.in_flight_peer().is_some()
                                            || ls_opt.as_ref().is_some_and(|l| {
                                                !l.tx_pending.is_empty()
                                                    || l.pending_dgrams > 0
                                                    || l.tx_queue_bytes > 0
                                            });
                                        if wf_busy || ls_busy {
                                            st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                                wait_until: now
                                                    + Duration::from_secs(
                                                        OHFD_REPEAT_BUSY_RETRY_SEC as u64,
                                                    ),
                                                total_wait_sec: OHFD_REPEAT_BUSY_RETRY_SEC,
                                                next_tier,
                                                deferred_busy: true,
                                            };
                                            wake_now = true;
                                        } else {
                                            // Prepare next step from live config (respecting any
                                            // mid-run drive/power adjustments by the operator).
                                            let step_idx = st.ohfd_repeat.sent_count;
                                            let tier = st
                                                .ohfd_repeat
                                                .config
                                                .tier_plan
                                                .tier_for_step(step_idx)
                                                .to_owned();
                                            let offset_hz = st
                                                .ohfd_repeat
                                                .config
                                                .offset_plan
                                                .offset_for_step(step_idx, &tier);
                                            let extra_bk = st
                                                .ohfd_repeat
                                                .config
                                                .power_step
                                                .extra_backoff_db(step_idx);
                                            let base_bk = st.config.ohfd_tx_backoff_db_clamped();
                                            let (step_bk, step_pwr) = compute_step_drive_and_power(
                                                base_bk,
                                                extra_bk,
                                                st.config.pwr_dbm.min(60) as i8,
                                                st.config.ohfd_tx_power_mode,
                                                st.config.ohfd_tx_power_dbm.clamp(-30, 60),
                                            );
                                            if let Some(msg) = ohfd_backoff_unsupported_notice(
                                                ls_opt.as_ref(),
                                                true,
                                                step_bk,
                                            ) {
                                                st.ohfd_repeat.stop("Backoff unsupported by daemon");
                                                st.set_last_notice(msg);
                                                should_exit = true;
                                                wake_now = true;
                                            } else {
                                                let callsign =
                                                    st.config.callsign.trim().to_ascii_uppercase();
                                                if callsign.is_empty() || callsign == "N0CALL" {
                                                    st.ohfd_repeat.stop("Callsign not set");
                                                    st.set_last_notice(
                                                        "OHFD repeat stopped: callsign not set.",
                                                    );
                                                    should_exit = true;
                                                    wake_now = true;
                                                } else {
                                                    let (base_call, ssid) =
                                                        split_callsign_ssid(&callsign);
                                                    let grid =
                                                        st.config.grid.trim().to_ascii_uppercase();
                                                    let (schema, payload) =
                                                        if st.ohfd_repeat.config.is_short_text {
                                                            (
                                                                4u8,
                                                                serde_json::json!({
                                                                    "kind": "short_text",
                                                                    "category": 0,
                                                                    "text": st.ohfd_repeat.config.text,
                                                                }),
                                                            )
                                                        } else {
                                                            (
                                                                0u8,
                                                                serde_json::json!({
                                                                    "kind": "beacon",
                                                                    "caps": 0,
                                                                    "tag": st.ohfd_repeat.config.text.to_ascii_uppercase(),
                                                                }),
                                                            )
                                                        };
                                                    let cmd = ControlCmd::OhfdTx {
                                                        tier: tier.clone(),
                                                        callsign: Some(base_call),
                                                        ssid,
                                                        grid: if grid.is_empty() {
                                                            None
                                                        } else {
                                                            Some(grid)
                                                        },
                                                        power_dbm: step_pwr,
                                                        seq: None,
                                                        schema,
                                                        payload,
                                                        offset_hz,
                                                        tx_backoff_db: Some(step_bk),
                                                    };
                                                    dispatch_cmd = Some(PendingOhfdDispatch {
                                                        cmd,
                                                        tier,
                                                        offset_hz,
                                                        step_bk,
                                                        step_pwr,
                                                        prev_tx_count: tx_count_now,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if let Some(PendingOhfdDispatch {
                        cmd,
                        tier,
                        offset_hz,
                        step_bk,
                        step_pwr,
                        prev_tx_count,
                    }) = dispatch_cmd
                    {
                        // Re-check generation and in-flight Fast-QSO Chase wait right before
                        // sending so a concurrent Stop/Abort or Fast-QSO never races into a
                        // brand-new 27.5-110 s transmission.
                        if ctrl_c.ohfd_repeat_gen.load(Ordering::SeqCst) != my_gen {
                            break;
                        }
                        if ctrl_c
                            .state
                            .lock()
                            .unwrap()
                            .pota_qso
                            .in_flight_peer()
                            .is_some()
                        {
                            continue;
                        }
                        let captured_epoch = ctrl_c.state.lock().unwrap().conn_epoch;
                        let conn = ctrl_c.conn.lock().unwrap().clone();
                        let send_res = match conn.as_ref() {
                            Some(c) => c.send_cmd(&cmd),
                            None => Err(crate::client::ClientError::Disconnected),
                        };
                        // If Stop / Abort / TX Hold / Link Connect / Fast-QSO occurred while
                        // OHFD_TX was in flight and the daemon accepted it, immediately send
                        // OHFD_ABORT so the just-launched burst cannot stay on air un-aborted.
                        let cancelled_in_flight =
                            ctrl_c.ohfd_repeat_gen.load(Ordering::SeqCst) != my_gen || {
                                let st = ctrl_c.state.lock().unwrap();
                                !st.ohfd_repeat.active || st.pota_qso.in_flight_peer().is_some()
                            };
                        if cancelled_in_flight {
                            if let Ok(ref resp) = send_res {
                                if resp.ok {
                                    ctrl_c.state.lock().unwrap().record_ohfd_tx_reply(
                                        &cmd,
                                        resp,
                                        "Repeat",
                                        false,
                                        captured_epoch,
                                    );
                                    if let Some(c) = conn.as_ref() {
                                        let _ = c.send_cmd(&ControlCmd::OhfdAbort);
                                    }
                                }
                            }
                            break;
                        }
                        let mut st = ctrl_c.state.lock().unwrap();
                        if !st.ohfd_repeat.active {
                            if let Ok(ref resp) = send_res {
                                if resp.ok {
                                    st.record_ohfd_tx_reply(
                                        &cmd,
                                        resp,
                                        "Repeat",
                                        false,
                                        captured_epoch,
                                    );
                                }
                            }
                            drop(st);
                            if matches!(&send_res, Ok(resp) if resp.ok) {
                                if let Some(c) = conn.as_ref() {
                                    let _ = c.send_cmd(&ControlCmd::OhfdAbort);
                                }
                            }
                            break;
                        }
                        let now = Instant::now();
                        match send_res {
                            Ok(resp) if resp.ok => {
                                st.record_ohfd_tx_reply(&cmd, &resp, "Repeat", false, captured_epoch);
                                st.ohfd_repeat.sent_count += 1;
                                st.ohfd_repeat.last_tier = Some(tier.clone());
                                st.ohfd_repeat.last_offset_hz = offset_hz;
                                st.ohfd_repeat.last_backoff_db = Some(step_bk);
                                st.ohfd_repeat.last_power_dbm = step_pwr;
                                st.ohfd_repeat.phase = OhfdRepeatPhase::Launching {
                                    started_at: now,
                                    tier: tier.clone(),
                                    expected_dur_sec: ohfd_tier_duration_sec(&tier),
                                    prev_tx_count,
                                };
                                wake_now = true;
                            }
                            Ok(resp) => {
                                let err = resp
                                    .error
                                    .clone()
                                    .unwrap_or_else(|| "Daemon rejected OHFD_TX".into());
                                if is_transient_ohfd_repeat_error(&err) {
                                    st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                        wait_until: now
                                            + Duration::from_secs(
                                                OHFD_REPEAT_BUSY_RETRY_SEC as u64,
                                            ),
                                        total_wait_sec: OHFD_REPEAT_BUSY_RETRY_SEC,
                                        next_tier: tier,
                                        deferred_busy: true,
                                    };
                                    st.set_last_notice(format!(
                                        "OHFD repeat deferred ({err}) — retrying in {OHFD_REPEAT_BUSY_RETRY_SEC}s."
                                    ));
                                } else {
                                    st.record_ohfd_tx_reply(
                                        &cmd,
                                        &resp,
                                        "Repeat",
                                        true,
                                        captured_epoch,
                                    );
                                    st.ohfd_repeat.stop(err.clone());
                                    st.set_last_notice(format!("OHFD repeat stopped: {err}"));
                                    should_exit = true;
                                }
                                wake_now = true;
                            }
                            Err(crate::client::ClientError::Timeout) => {
                                // Do not kill an infinite repeat on a single RPC reply timeout:
                                // if the daemon actually started TX late, the `any_tx_now` check
                                // in `Waiting` pushes the next TX out by a full cool-down gap.
                                st.ohfd_repeat.phase = OhfdRepeatPhase::Waiting {
                                    wait_until: now
                                        + Duration::from_secs(OHFD_REPEAT_BUSY_RETRY_SEC as u64),
                                    total_wait_sec: OHFD_REPEAT_BUSY_RETRY_SEC,
                                    next_tier: tier,
                                    deferred_busy: true,
                                };
                                st.set_last_notice(format!(
                                    "OHFD_TX reply timed out — checking modem status and retrying in {OHFD_REPEAT_BUSY_RETRY_SEC}s."
                                ));
                                wake_now = true;
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                st.ohfd_repeat.stop(msg.clone());
                                st.set_last_notice(format!("OHFD repeat stopped: {msg}"));
                                should_exit = true;
                                wake_now = true;
                            }
                        }
                    }

                    if wake_now || last_ui_tick.elapsed() >= Duration::from_secs(1) {
                        last_ui_tick = Instant::now();
                        (ctrl_c.wake_ui)();
                    }
                    if should_exit {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            });
        if let Err(e) = spawn_res {
            let mut st = self.state.lock().unwrap();
            let reason = format!("Failed to start OHFD repeat thread: {e}");
            st.ohfd_repeat.stop(reason.clone());
            st.set_last_notice(reason);
            drop(st);
            (self.wake_ui)();
        }
    }

    /// Stop an active repeating OHFD TX sequence cleanly. When `abort_active_tx` is true,
    /// also sends `OHFD_ABORT` if a transmission is currently on the air.
    pub fn stop_ohfd_repeat(&self, reason: &str, abort_active_tx: bool) {
        self.ohfd_repeat_gen.fetch_add(1, Ordering::SeqCst);
        let (was_active, in_tx) = {
            let mut st = self.state.lock().unwrap();
            let in_tx = st.link_status.as_ref().is_some_and(|l| l.ohfd_tx_active)
                || matches!(
                    st.ohfd_repeat.phase,
                    crate::ohfd_seq::OhfdRepeatPhase::Launching { .. }
                        | crate::ohfd_seq::OhfdRepeatPhase::Transmitting { .. }
                );
            let was = if st.ohfd_repeat.active {
                let n = st.ohfd_repeat.sent_count;
                st.ohfd_repeat.stop(format!("{reason} ({n} TX sent)"));
                st.set_last_notice(format!("OHFD repeat stopped ({reason}; {n} TX sent)."));
                true
            } else {
                false
            };
            (was, in_tx)
        };
        if abort_active_tx && in_tx {
            self.send_cmd_async(ControlCmd::OhfdAbort);
        }
        if was_active {
            (self.wake_ui)();
        }
    }

    /// Update and optionally persist the OHFD Band Hopping configuration.
    pub fn update_ohfd_hop_config(
        &self,
        raw_cfg: crate::ohfd_hop::OhfdHopConfig,
        persist: bool,
    ) -> crate::ohfd_hop::OhfdHopConfig {
        let mut cfg = raw_cfg.sanitized();
        {
            let mut st = self.state.lock().unwrap();
            let profile = st.active_bandplan().profile.clone();
            cfg.sync_with_profile(&profile);
            st.config.ohfd_hop = cfg.clone();
            if !st.ohfd_hop.active {
                st.ohfd_hop.config = cfg.clone();
            }
        }
        if persist {
            self.save_config();
        }
        (self.wake_ui)();
        cfg
    }

    /// Start attended OHFD Band Hopping (`Round-Robin`, `Coordinated UTC`, or `ML Smart Hop`).
    ///
    /// Defaults to RX-only (`cfg.tx_enabled == false`) and requires live CAT frequency control.
    /// Any manual QSY, active L2 link, modem disconnect, or `OHFD_ABORT` immediately stops hopping.
    pub fn start_ohfd_hop(
        self: &Arc<Self>,
        raw_cfg: crate::ohfd_hop::OhfdHopConfig,
        is_short_text: bool,
        text: String,
    ) {
        use crate::ohfd_hop::{
            pick_next_hop_band, plan_dwell_tx_delay_sec, resolve_hop_candidates,
            score_bands_for_ml_hop, OhfdHopMode, OhfdHopPhase, OhfdHopStatus,
            OHFD_HOP_POST_TX_GUARD_SEC,
        };
        use crate::ohfd_seq::{
            compute_step_drive_and_power, ohfd_tier_duration_sec, seed_jitter_rng,
            OHFD_REPEAT_BUSY_RETRY_SEC,
        };
        use std::collections::HashMap;

        let mut cfg = raw_cfg.sanitized();
        let is_connected = self.conn.lock().unwrap().is_some();

        let (candidates, profile_snap, ml_inputs) = {
            let mut st = self.state.lock().unwrap();
            let profile = st.active_bandplan().profile.clone();
            cfg.sync_with_profile(&profile);
            st.config.ohfd_hop = cfg.clone();

            if !is_connected || !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice(
                    "Modem is offline — start or connect the modem before starting OHFD band hopping.",
                );
                (self.wake_ui)();
                return;
            }
            let Some(ls) = st.link_status.as_ref() else {
                st.set_last_notice(
                    "Waiting for daemon status before starting OHFD band hopping — try again in a moment.",
                );
                (self.wake_ui)();
                return;
            };
            if !ls.ohfd_enabled.unwrap_or(st.config.ohfd_enabled) {
                st.set_last_notice(
                    "Enable OHFD RX listening before starting OHFD band hopping.",
                );
                (self.wake_ui)();
                return;
            }
            if st.ohfd_hop.active {
                st.set_last_notice(
                    "OHFD band hopping is already active — stop it first before restarting.",
                );
                (self.wake_ui)();
                return;
            }
            if !ls.cat_live.unwrap_or(false) {
                st.set_last_notice(
                    "OHFD band hopping requires live CAT frequency control (enable rigctld / flrig / Kenwood CAT in Setup).",
                );
                (self.wake_ui)();
                return;
            }
            if ls.state != "IDLE" {
                let state_s = ls.state.clone();
                st.set_last_notice(format!(
                    "Cannot start OHFD band hopping while link session is {state_s}."
                ));
                (self.wake_ui)();
                return;
            }
            let repeat_in_tx = st.ohfd_repeat.active
                && matches!(
                    st.ohfd_repeat.phase,
                    crate::ohfd_seq::OhfdRepeatPhase::Launching { .. }
                        | crate::ohfd_seq::OhfdRepeatPhase::Transmitting { .. }
                );
            if st.is_tx_active() || ls.ohfd_tx_active || repeat_in_tx {
                st.set_last_notice("Wait for active TX / calibration to finish before starting band hopping.");
                (self.wake_ui)();
                return;
            }
            if let Some(peer) = st.pota_qso.in_flight_peer().map(str::to_owned) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX before starting band hopping."
                ));
                (self.wake_ui)();
                return;
            }

            let candidates = resolve_hop_candidates(&profile, &cfg);
            if candidates.is_empty() {
                st.set_last_notice(
                    "Enable at least one band for OHFD band hopping before starting.",
                );
                (self.wake_ui)();
                return;
            }

            let any_tx_band = candidates.iter().any(|c| c.tx_enabled);
            if cfg.tx_enabled {
                if !any_tx_band {
                    st.set_last_notice(
                        "TX hopping is enabled, but no active band has TX checked — check TX on at least one band or turn TX off for RX-only.",
                    );
                    (self.wake_ui)();
                    return;
                }
                let callsign = st.config.callsign.trim().to_ascii_uppercase();
                if callsign.is_empty() || callsign == "N0CALL" {
                    st.set_last_notice(
                        "Set your callsign first (or switch band hopping to RX-only) before enabling TX hopping.",
                    );
                    (self.wake_ui)();
                    return;
                }
                if ls.unattended {
                    st.set_last_notice(
                        "OHFD band hopping with TX enabled is refused in unattended mode (switch to RX-only).",
                    );
                    (self.wake_ui)();
                    return;
                }
                if ls.tx_hold {
                    st.set_last_notice(
                        "Release TX Hold (or switch band hopping to RX-only) before starting.",
                    );
                    (self.wake_ui)();
                    return;
                }
                let base_bk = st.config.ohfd_tx_backoff_db_clamped();
                if let Some(msg) =
                    ohfd_backoff_unsupported_notice(st.link_status.as_ref(), is_connected, base_bk)
                {
                    st.set_last_notice(msg);
                    (self.wake_ui)();
                    return;
                }
            }

            let utc_now = chrono::Utc::now();
            let my_grid = st.config.grid.clone();
            let spots = if cfg.mode == OhfdHopMode::MlSmart {
                crate::advisor::collect_live_spots(&st.heard, &st.ohfd_rx_log, utc_now)
            } else {
                Vec::new()
            };
            let solar = st.solar_indices.clone();
            let pwr_dbm = st.config.pwr_dbm as f64;
            (candidates, profile, (utc_now, my_grid, solar, pwr_dbm, spots))
        };

        // Run ML GBDT propagation scoring outside `self.state.lock()` so UI/waterfall stay responsive.
        let (utc_now, my_grid, solar, pwr_dbm, spots) = ml_inputs;
        let initial_scores = if cfg.mode == OhfdHopMode::MlSmart {
            score_bands_for_ml_hop(&profile_snap, &my_grid, utc_now, &solar, pwr_dbm, &spots)
        } else {
            Vec::new()
        };
        let mut init_rng = seed_jitter_rng(self.ohfd_hop_gen.load(Ordering::SeqCst));
        let Some(first_sel) = pick_next_hop_band(
            cfg.mode,
            &candidates,
            cfg.dwell_sec,
            utc_now,
            &my_grid,
            0,
            None,
            &HashMap::new(),
            &initial_scores,
            &mut init_rng,
        ) else {
            self.state
                .lock()
                .unwrap()
                .set_last_notice("No valid bands available for OHFD band hopping.");
            (self.wake_ui)();
            return;
        };

        self.save_config();
        // Prevent Auto-CQ, OHFD Repeat, and Band Hopping from contending for CAT / PTT.
        self.stop_auto_cq("OHFD band hopping started");
        self.stop_ohfd_repeat("OHFD band hopping started", false);

        let now = Instant::now();
        let mut init_rng = seed_jitter_rng(self.ohfd_hop_gen.load(Ordering::SeqCst) + 7);
        let (tx_sched, tx_skip) = if first_sel.candidate.tx_enabled {
            match plan_dwell_tx_delay_sec(
                first_sel.dwell_sec,
                cfg.settle_sec,
                &cfg.tx_tier,
                &mut init_rng,
            ) {
                Ok(delay_s) => (Some(now + Duration::from_secs(delay_s as u64)), None),
                Err(reason) => (None, Some(reason)),
            }
        } else {
            (None, None)
        };

        let my_gen = {
            let mut st = self.state.lock().unwrap();
            let gen_id = self.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst) + 1;
            st.ohfd_hop = OhfdHopStatus {
                active: true,
                config: cfg.clone(),
                phase: OhfdHopPhase::Settling,
                current_band: Some(first_sel.candidate.band.clone()),
                current_dial_hz: Some(first_sel.candidate.dial_hz),
                current_mode: Some(first_sel.candidate.mode),
                current_reason: first_sel.reason.clone(),
                solar_period: first_sel.solar_period,
                hop_count: 1,
                tx_count: 0,
                rx_decodes_this_dwell: 0,
                extended_this_dwell: false,
                qsy_issued_at: Some(now),
                next_hop_at: Some(now + Duration::from_millis(first_sel.dwell_ms)),
                tx_scheduled_at: tx_sched,
                tx_done_this_dwell: false,
                tx_skipped_reason: tx_skip,
                last_stop_reason: None,
                band_scores: initial_scores,
            };
            let tx_lbl = if cfg.tx_enabled {
                format!("RX+TX ({})", cfg.tx_tier)
            } else {
                "RX-only".to_owned()
            };
            let no_grid_note = if cfg.mode == OhfdHopMode::MlSmart && st.ohfd_hop.band_scores.is_empty() {
                " (set your Maidenhead grid in Setup for ML propagation scoring)"
            } else {
                ""
            };
            st.set_last_notice(format!(
                "OHFD band hopping started: {} · {} dwell · {} · first band {} ({:.3} MHz).{no_grid_note}",
                cfg.mode.label(),
                crate::ohfd_hop::format_hop_dwell_label(cfg.dwell_sec),
                tx_lbl,
                first_sel.candidate.band,
                first_sel.candidate.dial_hz / 1e6,
            ));
            gen_id
        };
        self.select_calling_preset_internal(
            first_sel.candidate.dial_hz,
            first_sel.candidate.mode,
            Some(my_gen),
        );
        (self.wake_ui)();

        let ctrl_c = Arc::clone(self);
        let text_clean = text.trim().to_owned();
        let first_band = first_sel.candidate.band.clone();
        let initial_utc_slot = first_sel.utc_slot;
        let spawn_res = thread::Builder::new()
            .name("ohf-ohfd-hop".into())
            .spawn(move || {
                let mut rng = seed_jitter_rng(my_gen ^ 0x484F_5050);
                let mut last_ui_tick = Instant::now();
                let mut last_visit_hop: HashMap<String, u32> = HashMap::new();
                last_visit_hop.insert(first_band, 1);
                let mut last_utc_slot: Option<u64> = initial_utc_slot;
                let mut tx_launch_started_at: Option<Instant> = None;
                let mut tx_confirmed_active: bool = false;
                let mut tx_prev_count: u64 = 0;

                loop {
                    if ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen {
                        break;
                    }

                    struct PendingHopSelect {
                        hop_cfg: crate::ohfd_hop::OhfdHopConfig,
                        my_grid: String,
                        solar: crate::advisor::SolarIndices,
                        pwr_dbm: f64,
                        spots: Vec<crate::advisor::SpotObservation>,
                        cur_band: Option<String>,
                        next_idx: u32,
                    }

                    let mut hop_qsy: Option<(f64, CallingMode)> = None;
                    let mut tx_dispatch: Option<(ControlCmd, u64)> = None;
                    let mut pending_select: Option<PendingHopSelect> = None;
                    let mut pending_abort_tx = false;
                    let mut should_exit = false;
                    let mut wake_now = false;

                    {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if !st.ohfd_hop.active
                            || ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen
                        {
                            if std::mem::take(&mut st.pending_ohfd_hop_gen_bump) {
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                            }
                            if std::mem::take(&mut st.pending_ohfd_hop_abort) {
                                pending_abort_tx = true;
                            }
                            should_exit = true;
                        } else {
                            let now = Instant::now();
                            let conn_ok = matches!(st.conn_state, ConnectionState::Connected { .. });
                            let ls_opt = st.link_status.clone();

                            if !conn_ok {
                                let h = st.ohfd_hop.hop_count;
                                st.ohfd_hop.stop(format!("Modem disconnected ({h} hops)"));
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                                st.set_last_notice("OHFD band hopping stopped: modem disconnected.");
                                should_exit = true;
                                wake_now = true;
                            } else if st.active_bandplan().profile.id != profile_snap.id {
                                let h = st.ohfd_hop.hop_count;
                                st.ohfd_hop.stop(format!("Bandplan changed ({h} hops)"));
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                                st.set_last_notice(
                                    "OHFD band hopping stopped: bandplan profile changed.",
                                );
                                should_exit = true;
                                wake_now = true;
                            } else if ls_opt.as_ref().is_some_and(|l| !l.cat_live.unwrap_or(false)) {
                                let h = st.ohfd_hop.hop_count;
                                st.ohfd_hop.stop(format!("CAT lost ({h} hops)"));
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                                st.set_last_notice(
                                    "OHFD band hopping stopped: live CAT connection lost.",
                                );
                                should_exit = true;
                                wake_now = true;
                            } else if ls_opt.as_ref().is_some_and(|l| l.state != "IDLE") {
                                let s_name = ls_opt
                                    .as_ref()
                                    .map(|l| l.state.clone())
                                    .unwrap_or_default();
                                let h = st.ohfd_hop.hop_count;
                                st.ohfd_hop.stop(format!("Link active ({s_name}, {h} hops)"));
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                                st.set_last_notice(format!(
                                    "OHFD band hopping stopped: link session is {s_name}."
                                ));
                                should_exit = true;
                                wake_now = true;
                            } else if st.ohfd_hop.config.tx_enabled
                                && ls_opt.as_ref().is_some_and(|l| l.unattended || l.tx_hold)
                            {
                                let why = if ls_opt.as_ref().is_some_and(|l| l.unattended) {
                                    "Unattended mode"
                                } else {
                                    "TX Hold active"
                                };
                                let h = st.ohfd_hop.hop_count;
                                st.ohfd_hop.stop(format!("{why} ({h} hops)"));
                                ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                                st.set_last_notice(format!("OHFD band hopping stopped: {why}."));
                                should_exit = true;
                                wake_now = true;
                            } else {
                                let ls_tx_active = ls_opt.as_ref().is_some_and(|l| l.ohfd_tx_active);
                                let any_tx_active = st.is_tx_active() || ls_tx_active;
                                let ls_tx_count = ls_opt.as_ref().map(|l| l.ohfd_tx_count).unwrap_or(0);
                                let settle_dur =
                                    Duration::from_secs(st.ohfd_hop.config.settle_sec as u64);

                                // 1. Settling -> Listening
                                if st.ohfd_hop.phase == OhfdHopPhase::Settling
                                    && st.ohfd_hop.qsy_issued_at.is_none_or(|t| {
                                        now.saturating_duration_since(t) >= settle_dur
                                    })
                                {
                                    st.ohfd_hop.phase = OhfdHopPhase::Listening;
                                    wake_now = true;
                                }

                                // 2. Transmitting completion tracking: stay in Transmitting until
                                //    daemon confirms TX finished (or hard safety cap elapses) so
                                //    we never QSY while an accepted OHFD_TX is still outstanding.
                                if st.ohfd_hop.phase == OhfdHopPhase::Transmitting {
                                    if ls_tx_active {
                                        tx_confirmed_active = true;
                                    }
                                    let elapsed = tx_launch_started_at
                                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                                        .unwrap_or(0.0);
                                    let dur_cap =
                                        ohfd_tier_duration_sec(&st.ohfd_hop.config.tx_tier) + 30.0;
                                    if (ls_tx_count > tx_prev_count && !ls_tx_active)
                                        || (tx_confirmed_active && !ls_tx_active)
                                        || elapsed > dur_cap
                                    {
                                        st.ohfd_hop.phase = OhfdHopPhase::Listening;
                                        tx_launch_started_at = None;
                                        tx_confirmed_active = false;
                                        wake_now = true;
                                    }
                                }

                            // 3. Optional single TX during Listening phase (after listen-in + stagger)
                            if st.ohfd_hop.phase == OhfdHopPhase::Listening
                                && !st.ohfd_hop.tx_done_this_dwell
                                && st.ohfd_hop.tx_scheduled_at.is_some_and(|t| now >= t)
                                && !any_tx_active
                            {
                                // Only defer band-hop OHFD TX for active TX/PTT, incoming L2
                                // sync, queued L2 traffic, or an in-flight Fast-QSO Chase wait —
                                // NOT passive passband BUSY.
                                let wf_mask = state_flags::PTT | state_flags::RX_SYNC;
                                let busy_now = (st.waterfall.state_flags & wf_mask) != 0
                                    || st.pota_qso.in_flight_peer().is_some()
                                    || ls_opt.as_ref().is_some_and(|l| {
                                        l.tx_waiting_busy
                                            || l.pending_dgrams > 0
                                            || l.tx_queue_bytes > 0
                                    });
                                let tier = st.ohfd_hop.config.tx_tier.clone();
                                let burst_sec = ohfd_tier_duration_sec(&tier).ceil() as u64;
                                let rem_sec = st
                                    .ohfd_hop
                                    .next_hop_at
                                    .map(|t| t.saturating_duration_since(now).as_secs())
                                    .unwrap_or(0);
                                if rem_sec < burst_sec + (OHFD_HOP_POST_TX_GUARD_SEC as u64) {
                                    st.ohfd_hop.tx_done_this_dwell = true;
                                    st.ohfd_hop.tx_scheduled_at = None;
                                    st.ohfd_hop.tx_skipped_reason =
                                        Some("Not enough dwell time left for TX".to_owned());
                                    wake_now = true;
                                } else if busy_now {
                                    st.ohfd_hop.tx_scheduled_at = Some(
                                        now + Duration::from_secs(OHFD_REPEAT_BUSY_RETRY_SEC as u64),
                                    );
                                    wake_now = true;
                                } else {
                                    let base_bk = st.config.ohfd_tx_backoff_db_clamped();
                                    let (step_bk, step_pwr) = compute_step_drive_and_power(
                                        base_bk,
                                        0.0,
                                        st.config.pwr_dbm.min(60) as i8,
                                        st.config.ohfd_tx_power_mode,
                                        st.config.ohfd_tx_power_dbm.clamp(-30, 60),
                                    );
                                    let callsign =
                                        st.config.callsign.trim().to_ascii_uppercase();
                                    if !callsign.is_empty()
                                        && callsign != "N0CALL"
                                        && ohfd_backoff_unsupported_notice(
                                            ls_opt.as_ref(),
                                            true,
                                            step_bk,
                                        )
                                        .is_none()
                                    {
                                        let (base_call, ssid) = split_callsign_ssid(&callsign);
                                        let grid = st.config.grid.trim().to_ascii_uppercase();
                                        let (schema, payload) = if is_short_text {
                                            (
                                                4u8,
                                                serde_json::json!({
                                                    "kind": "short_text",
                                                    "category": 0,
                                                    "text": text_clean,
                                                }),
                                            )
                                        } else {
                                            (
                                                0u8,
                                                serde_json::json!({
                                                    "kind": "beacon",
                                                    "caps": 0,
                                                    "tag": text_clean.to_ascii_uppercase(),
                                                }),
                                            )
                                        };
                                        let cmd = ControlCmd::OhfdTx {
                                            tier,
                                            callsign: Some(base_call),
                                            ssid,
                                            grid: if grid.is_empty() { None } else { Some(grid) },
                                            power_dbm: step_pwr,
                                            seq: None,
                                            schema,
                                            payload,
                                            offset_hz: None,
                                            tx_backoff_db: Some(step_bk),
                                        };
                                        tx_dispatch = Some((cmd, ls_tx_count));
                                    } else {
                                        st.ohfd_hop.tx_done_this_dwell = true;
                                        st.ohfd_hop.tx_scheduled_at = None;
                                    }
                                }
                            }

                            // 4. Dwell expiry -> sticky extension (ML) or hop to next band
                            //    Allow expiry to preempt `Settling` so short initial UTC slots
                            //    still hop cleanly on the UTC boundary.
                            if matches!(
                                st.ohfd_hop.phase,
                                OhfdHopPhase::Listening | OhfdHopPhase::Settling
                            ) && !any_tx_active
                                && st.pota_qso.in_flight_peer().is_none()
                                && st.ohfd_hop.next_hop_at.is_some_and(|t| now >= t)
                            {
                                let sticky_extend = st.ohfd_hop.config.mode == OhfdHopMode::MlSmart
                                    && st.ohfd_hop.config.sticky_on_activity
                                    && st.ohfd_hop.rx_decodes_this_dwell > 0
                                    && !st.ohfd_hop.extended_this_dwell;
                                if sticky_extend {
                                    let ext = st.ohfd_hop.config.dwell_sec as u64;
                                    let n_rx = st.ohfd_hop.rx_decodes_this_dwell;
                                    st.ohfd_hop.extended_this_dwell = true;
                                    st.ohfd_hop.next_hop_at =
                                        Some(now + Duration::from_secs(ext));
                                    st.ohfd_hop.current_reason =
                                        format!("Sticky +1 slot ({n_rx} RX)");
                                    wake_now = true;
                                } else {
                                    let utc_now = chrono::Utc::now();
                                    let hop_cfg = st.ohfd_hop.config.clone();
                                    let spots = if hop_cfg.mode == OhfdHopMode::MlSmart {
                                        crate::advisor::collect_live_spots(
                                            &st.heard,
                                            &st.ohfd_rx_log,
                                            utc_now,
                                        )
                                    } else {
                                        Vec::new()
                                    };
                                    pending_select = Some(PendingHopSelect {
                                        hop_cfg,
                                        my_grid: st.config.grid.clone(),
                                        solar: st.solar_indices.clone(),
                                        pwr_dbm: st.config.pwr_dbm as f64,
                                        spots,
                                        cur_band: st.ohfd_hop.current_band.clone(),
                                        next_idx: st.ohfd_hop.hop_count,
                                    });
                                }
                            }
                            }
                        }
                    }

                    if pending_abort_tx {
                        ctrl_c.send_cmd_async(ControlCmd::OhfdAbort);
                    }
                    if should_exit {
                        if wake_now {
                            (ctrl_c.wake_ui)();
                        }
                        break;
                    }

                    // Run ML scoring + next-band selection outside `self.state.lock()`.
                    if let Some(ps) = pending_select {
                        if ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen {
                            break;
                        }
                        let mut utc_now = chrono::Utc::now();
                        if ps.hop_cfg.mode == OhfdHopMode::CoordinatedUtc {
                            if let Some(prev_slot) = last_utc_slot {
                                let (cur_slot, _) = crate::ohfd_hop::coordinated_utc_slot_ms(
                                    utc_now,
                                    ps.hop_cfg.dwell_sec,
                                );
                                if cur_slot <= prev_slot {
                                    // Guard against minor NTP slew / timer jitter: step into next slot.
                                    utc_now += chrono::Duration::seconds(2);
                                }
                            }
                        }
                        let candidates = resolve_hop_candidates(&profile_snap, &ps.hop_cfg);
                        let scores = if ps.hop_cfg.mode == OhfdHopMode::MlSmart {
                            score_bands_for_ml_hop(
                                &profile_snap,
                                &ps.my_grid,
                                utc_now,
                                &ps.solar,
                                ps.pwr_dbm,
                                &ps.spots,
                            )
                        } else {
                            Vec::new()
                        };
                        let sel_opt = pick_next_hop_band(
                            ps.hop_cfg.mode,
                            &candidates,
                            ps.hop_cfg.dwell_sec,
                            utc_now,
                            &ps.my_grid,
                            ps.next_idx,
                            ps.cur_band.as_deref(),
                            &last_visit_hop,
                            &scores,
                            &mut rng,
                        );
                        let now_apply = Instant::now();
                        let mut st = ctrl_c.state.lock().unwrap();
                        if !st.ohfd_hop.active
                            || ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen
                        {
                            break;
                        }
                        if let Some(sel) = sel_opt {
                            let same_freq = st
                                .ohfd_hop
                                .current_dial_hz
                                .is_some_and(|f| (f - sel.candidate.dial_hz).abs() < 10.0)
                                && st.ohfd_hop.current_mode == Some(sel.candidate.mode);
                            let (tx_s, tx_sk) = if sel.candidate.tx_enabled {
                                match plan_dwell_tx_delay_sec(
                                    sel.dwell_sec,
                                    ps.hop_cfg.settle_sec,
                                    &ps.hop_cfg.tx_tier,
                                    &mut rng,
                                ) {
                                    Ok(d) => (
                                        Some(now_apply + Duration::from_secs(d as u64)),
                                        None,
                                    ),
                                    Err(r) => (None, Some(r)),
                                }
                            } else {
                                (None, None)
                            };
                            st.ohfd_hop.hop_count = st.ohfd_hop.hop_count.saturating_add(1);
                            last_visit_hop
                                .insert(sel.candidate.band.clone(), st.ohfd_hop.hop_count);
                            last_utc_slot = sel.utc_slot;
                            st.ohfd_hop.current_band = Some(sel.candidate.band.clone());
                            st.ohfd_hop.current_dial_hz = Some(sel.candidate.dial_hz);
                            st.ohfd_hop.current_mode = Some(sel.candidate.mode);
                            st.ohfd_hop.current_reason = sel.reason;
                            st.ohfd_hop.solar_period = sel.solar_period;
                            st.ohfd_hop.rx_decodes_this_dwell = 0;
                            st.ohfd_hop.extended_this_dwell = false;
                            st.ohfd_hop.tx_done_this_dwell = false;
                            st.ohfd_hop.tx_scheduled_at = tx_s;
                            st.ohfd_hop.tx_skipped_reason = tx_sk;
                            st.ohfd_hop.next_hop_at =
                                Some(now_apply + Duration::from_millis(sel.dwell_ms));
                            st.ohfd_hop.band_scores = scores;
                            if !same_freq {
                                st.ohfd_hop.phase = OhfdHopPhase::Settling;
                                st.ohfd_hop.qsy_issued_at = Some(now_apply);
                                hop_qsy = Some((sel.candidate.dial_hz, sel.candidate.mode));
                            } else {
                                st.ohfd_hop.phase = OhfdHopPhase::Listening;
                            }
                            wake_now = true;
                        } else {
                            st.ohfd_hop.stop("No enabled bands");
                            ctrl_c.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
                            should_exit = true;
                            wake_now = true;
                        }
                    }

                    if let Some((dial_hz, mode)) = hop_qsy {
                        if ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen {
                            break;
                        }
                        ctrl_c.select_calling_preset_internal(dial_hz, mode, Some(my_gen));
                    }

                    if let Some((cmd, prev_cnt)) = tx_dispatch {
                        if ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen {
                            break;
                        }
                        if ctrl_c
                            .state
                            .lock()
                            .unwrap()
                            .pota_qso
                            .in_flight_peer()
                            .is_some()
                        {
                            continue;
                        }
                        let captured_epoch = ctrl_c.state.lock().unwrap().conn_epoch;
                        let conn = ctrl_c.conn.lock().unwrap().clone();
                        if let Some(c) = conn {
                            let res = c.send_cmd(&cmd);
                            let cancelled_in_flight =
                                ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) != my_gen || {
                                    let st = ctrl_c.state.lock().unwrap();
                                    !st.ohfd_hop.active || st.pota_qso.in_flight_peer().is_some()
                                };
                            if cancelled_in_flight {
                                if let Ok(ref v) = res {
                                    if v.ok {
                                        ctrl_c.state.lock().unwrap().record_ohfd_tx_reply(
                                            &cmd,
                                            v,
                                            "Hop",
                                            false,
                                            captured_epoch,
                                        );
                                        let _ = c.send_cmd(&ControlCmd::OhfdAbort);
                                    }
                                }
                                break;
                            }
                            match res {
                                Ok(v) if v.ok => {
                                    let mut st = ctrl_c.state.lock().unwrap();
                                    if st.ohfd_hop.active
                                        && ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) == my_gen
                                    {
                                        st.record_ohfd_tx_reply(&cmd, &v, "Hop", false, captured_epoch);
                                        st.ohfd_hop.tx_count =
                                            st.ohfd_hop.tx_count.saturating_add(1);
                                        st.ohfd_hop.tx_done_this_dwell = true;
                                        st.ohfd_hop.tx_scheduled_at = None;
                                        st.ohfd_hop.tx_skipped_reason = None;
                                        st.ohfd_hop.phase = OhfdHopPhase::Transmitting;
                                        tx_launch_started_at = Some(Instant::now());
                                        tx_confirmed_active = false;
                                        tx_prev_count = prev_cnt;
                                    }
                                    wake_now = true;
                                }
                                Ok(v) => {
                                    let err = v
                                        .error
                                        .clone()
                                        .unwrap_or_else(|| "OHFD_TX refused".to_owned());
                                    let mut st = ctrl_c.state.lock().unwrap();
                                    if st.ohfd_hop.active
                                        && ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) == my_gen
                                    {
                                        if is_transient_ohfd_repeat_error(&err) {
                                            st.ohfd_hop.tx_scheduled_at = Some(
                                                Instant::now()
                                                    + Duration::from_secs(
                                                        OHFD_REPEAT_BUSY_RETRY_SEC as u64,
                                                    ),
                                            );
                                        } else {
                                            st.record_ohfd_tx_reply(&cmd, &v, "Hop", true, captured_epoch);
                                            st.ohfd_hop.tx_done_this_dwell = true;
                                            st.ohfd_hop.tx_scheduled_at = None;
                                            st.ohfd_hop.tx_skipped_reason = Some(err.clone());
                                            st.set_last_notice(format!(
                                                "OHFD hop TX skipped: {err}"
                                            ));
                                        }
                                    }
                                    wake_now = true;
                                }
                                Err(e) => {
                                    let mut st = ctrl_c.state.lock().unwrap();
                                    if st.ohfd_hop.active
                                        && ctrl_c.ohfd_hop_gen.load(Ordering::SeqCst) == my_gen
                                    {
                                        let es = e.to_string();
                                        if st.conn_epoch == captured_epoch {
                                            let err_resp = ohf_proto::ControlResp {
                                                ok: false,
                                                cmd: Some("OHFD_TX".into()),
                                                error: Some(es.clone()),
                                                extra: BTreeMap::new(),
                                            };
                                            st.record_ohfd_tx_reply(
                                                &cmd,
                                                &err_resp,
                                                "Hop",
                                                true,
                                                captured_epoch,
                                            );
                                        }
                                        st.ohfd_hop.tx_done_this_dwell = true;
                                        st.ohfd_hop.tx_scheduled_at = None;
                                        st.ohfd_hop.tx_skipped_reason = Some(es.clone());
                                        st.set_last_notice(format!("OHFD hop TX skipped: {es}"));
                                    }
                                    wake_now = true;
                                }
                            }
                        }
                    }

                    if wake_now || last_ui_tick.elapsed() >= Duration::from_secs(1) {
                        last_ui_tick = Instant::now();
                        (ctrl_c.wake_ui)();
                    }
                    if should_exit {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            });

        if let Err(e) = spawn_res {
            let mut st = self.state.lock().unwrap();
            let reason = format!("Failed to start OHFD band hopping thread: {e}");
            st.ohfd_hop.stop(reason.clone());
            st.set_last_notice(reason);
            drop(st);
            (self.wake_ui)();
        }
    }

    /// Stop an active OHFD Band Hopping session cleanly.
    pub fn stop_ohfd_hop(&self, reason: &str, abort_active_tx: bool) {
        self.ohfd_hop_gen.fetch_add(1, Ordering::SeqCst);
        let (was_active, in_tx) = {
            let mut st = self.state.lock().unwrap();
            let in_tx = st.link_status.as_ref().is_some_and(|l| l.ohfd_tx_active)
                || st.ohfd_hop.phase == crate::ohfd_hop::OhfdHopPhase::Transmitting;
            let was = if st.ohfd_hop.active {
                let h = st.ohfd_hop.hop_count;
                let tx = st.ohfd_hop.tx_count;
                st.ohfd_hop.stop(format!("{reason} ({h} hops, {tx} TX)"));
                st.set_last_notice(format!(
                    "OHFD band hopping stopped ({reason}; {h} hops, {tx} TX)."
                ));
                true
            } else {
                false
            };
            (was, in_tx)
        };
        if abort_active_tx && in_tx {
            self.send_cmd_async(ControlCmd::OhfdAbort);
        }
        if was_active {
            (self.wake_ui)();
        }
    }

    /// Update and optionally persist the OHFD-only TX audio drive backoff (`0..=30 dB`).
    pub fn set_ohfd_tx_backoff_db(&self, backoff_db: f32, persist: bool) -> f32 {
        let raw = if backoff_db.is_finite() {
            backoff_db.clamp(0.0, ohf_proto::OHFD_MAX_TX_BACKOFF_DB)
        } else {
            ohf_proto::OHFD_DEFAULT_TX_BACKOFF_DB
        };
        let clamped = if raw == 0.0 { 0.0 } else { raw };
        {
            let mut st = self.state.lock().unwrap();
            st.config.ohfd_tx_backoff_db = clamped;
        }
        if persist {
            self.save_config();
        }
        (self.wake_ui)();
        clamped
    }

    /// Update and persist how the `OHFD` payload `power_dbm` field is chosen (`Auto`, `Fixed(dbm)`, or `Omit`).
    pub fn set_ohfd_tx_power_setting(
        &self,
        mode: crate::config::OhfdTxPowerMode,
        fixed_dbm: Option<i8>,
    ) {
        {
            let mut st = self.state.lock().unwrap();
            st.config.ohfd_tx_power_mode = mode;
            if let Some(dbm) = fixed_dbm {
                st.config.ohfd_tx_power_dbm = ohf_proto::quantize_ohfd_power_dbm(dbm.clamp(-30, 60));
            }
        }
        self.save_config();
        (self.wake_ui)();
    }

    /// Clear the in-memory OHFD heard list (does not delete the durable JSONL log).
    pub fn clear_ohfd_rx_log(&self) {
        self.state.lock().unwrap().ohfd_rx_log.clear();
        (self.wake_ui)();
    }

    pub fn clear_ohfd_tx_log(&self) {
        self.state.lock().unwrap().ohfd_tx_log.clear();
        (self.wake_ui)();
    }

    /// Ask the running daemon to dump its rolling 800 Hz `OHFD` IQ buffer for debugging.
    pub fn dump_ohfd_capture(&self) {
        self.send_cmd_async(ControlCmd::OhfdDumpCapture);
    }

    /// Ask the running daemon to build a local scrubbed ML telemetry preview `.zip` (does not upload).
    pub fn ml_telemetry_preview(&self) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — start the modem first to preview a scrubbed ML bundle.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::MlTelemetryPreview) {
                Ok(resp) if resp.ok => {
                    let msg = if let Some(sum) = resp.extra.get("summary") {
                        let path = sum.get("bundle_path").and_then(|v| v.as_str()).unwrap_or("ml_telemetry_preview.zip");
                        let evs = sum.get("event_count").and_then(|v| v.as_u64()).unwrap_or(0);
                        let clips = sum.get("audio_clip_count").and_then(|v| v.as_u64()).unwrap_or(0);
                        let bytes = sum.get("zip_bytes").and_then(|v| v.as_u64()).unwrap_or(0);
                        format!(
                            "ML telemetry preview saved to {path} ({evs} events, {clips} audio clips, {:.1} KB — not uploaded)",
                            bytes as f64 / 1024.0
                        )
                    } else {
                        "ML telemetry preview bundle generated (not uploaded).".to_owned()
                    };
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(msg);
                    }
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(resp.error.unwrap_or_else(|| "ML telemetry preview failed".into()));
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(e.to_string());
                    }
                }
            }
            wake();
        });
    }

    /// Trigger an immediate flush & upload of spooled ML training telemetry bundles.
    pub fn ml_telemetry_upload_now(&self) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem is offline — start the modem first.");
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::MlTelemetryUploadNow) {
                Ok(resp) if resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice("ML telemetry upload queued — flushing spooled bundles in background.");
                    }
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(resp.error.unwrap_or_else(|| "ML telemetry upload rejected".into()));
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(e.to_string());
                    }
                }
            }
            wake();
        });
    }

    /// Switch ACM policy mode (`"classic"`, `"shadow"`, or `"ml"`) live on the running daemon
    /// and persist to `client.toml`. Serialized via `LIVE_SETTINGS_LOCK` + `LIVE_ACM_MODE_SEQ`
    /// so rapid toggles can never land out of order, and `link_status.acm_mode` only updates
    /// when the daemon confirms the switch.
    pub fn set_acm_mode_live(&self, mode: &str) {
        let norm = crate::config::normalize_acm_mode(mode);
        let edit = move |cfg: &mut ClientConfig| cfg.acm_mode = norm.to_owned();
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_ACM_MODE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_ACM_MODE_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let saved_note = if saved.is_ok() {
                ""
            } else {
                " (saving client.toml failed)"
            };
            let notice = match conn {
                None => format!(
                    "ACM policy mode set to {norm} and saved; applies on the next modem start{saved_note}."
                ),
                Some(c) => match c.send_cmd(&ControlCmd::SetAcmMode {
                    mode: norm.to_owned(),
                }) {
                    Ok(resp) if resp.ok => {
                        let actual = resp
                            .extra
                            .get("acm_mode")
                            .and_then(|v| v.as_str())
                            .unwrap_or(norm)
                            .to_owned();
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.acm_mode = Some(actual.clone());
                                if let Some(ver) = resp
                                    .extra
                                    .get("ml_acm_model_version")
                                    .and_then(|v| v.as_str())
                                {
                                    ls.ml_acm_model_version = Some(ver.to_owned());
                                }
                            }
                        }
                        format!("ACM policy mode set to {actual} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "ACM policy mode set to {norm} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "ACM policy mode set to {norm} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Switch channel-BUSY ML mode (`"classic"`, `"shadow"`, or `"ml"`) live on the running daemon
    /// and persist to `client.toml`. Serialized via `LIVE_SETTINGS_LOCK` + `LIVE_BUSY_ML_MODE_SEQ`
    /// so rapid toggles can never land out of order, and `link_status.busy_ml_mode` only updates
    /// when the daemon confirms the switch.
    pub fn set_busy_ml_mode_live(&self, mode: &str) {
        let norm = crate::config::normalize_busy_ml_mode(mode);
        let edit = move |cfg: &mut ClientConfig| cfg.busy_ml_mode = norm.to_owned();
        let (profile, portable_dir, fallback) = self.stage_settings_fields(&edit);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let seq = LIVE_BUSY_ML_MODE_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        thread::spawn(move || {
            let _guard = LIVE_SETTINGS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            if LIVE_BUSY_ML_MODE_SEQ.load(Ordering::SeqCst) != seq {
                return;
            }
            let saved = persist_settings_fields(
                profile.as_deref(),
                portable_dir.as_deref(),
                &fallback,
                &edit,
            );
            let saved_note = if saved.is_ok() {
                ""
            } else {
                " (saving client.toml failed)"
            };
            let notice = match conn {
                None => format!(
                    "Channel-BUSY policy mode set to {norm} and saved; applies on the next modem start{saved_note}."
                ),
                Some(c) => match c.send_cmd(&ControlCmd::SetBusyMlMode {
                    mode: norm.to_owned(),
                }) {
                    Ok(resp) if resp.ok => {
                        let actual = resp
                            .extra
                            .get("busy_ml_mode")
                            .and_then(|v| v.as_str())
                            .unwrap_or(norm)
                            .to_owned();
                        if let Ok(mut s) = st_c.lock() {
                            if let Some(ls) = s.link_status.as_mut() {
                                ls.busy_ml_mode = Some(actual.clone());
                                if let Some(ver) = resp
                                    .extra
                                    .get("ml_busy_model_version")
                                    .and_then(|v| v.as_str())
                                {
                                    ls.ml_busy_model_version = Some(ver.to_owned());
                                }
                            }
                        }
                        format!("Channel-BUSY policy mode set to {actual} on the running modem and saved{saved_note}.")
                    }
                    Ok(resp) => format!(
                        "Channel-BUSY policy mode set to {norm} and saved{saved_note}, but the running modem did not apply it ({}); restart the modem to apply.",
                        resp.error.unwrap_or_else(|| "rejected".into())
                    ),
                    Err(e) => format!(
                        "Channel-BUSY policy mode set to {norm} and saved{saved_note}, but the running modem did not answer ({e}); restart the modem to apply."
                    ),
                },
            };
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(notice);
            }
            wake();
        });
    }

    /// Run the strictly advisory Best-Band & Propagation Advisor (`prop-gbdt-v1`) against the
    /// operator's active regional bandplan profile, current solar indices, and live `SPOT_RX`/
    /// `OHFD` heard history. Never keys PTT or auto-QSYs.
    pub fn run_band_advisor(&self, query: &str) -> Result<crate::advisor::BandAdvisorReport, String> {
        let mut st = self.state.lock().unwrap();
        let target = match crate::advisor::resolve_target(
            query,
            &st.config.grid,
            &st.heard,
            &st.ohfd_rx_log,
        ) {
            Ok(t) => t,
            Err(e) => {
                st.band_advisor_error = Some(e.clone());
                return Err(e);
            }
        };
        let now = Utc::now();
        let live_spots = crate::advisor::collect_live_spots(&st.heard, &st.ohfd_rx_log, now);
        let profile = st.active_bandplan().profile.clone();
        // Use the regulatory/hardware ceiling (`narrow_locked`), not the transient session
        // `narrow_only` toggle — merely listening in 500 Hz Narrow on 30m should not force
        // Wide-capable bands (20m/17m/...) to Narrow in the advisor.
        let narrow_locked = st
            .link_status
            .as_ref()
            .is_some_and(|ls| ls.narrow_locked);
        let pwr_dbm = f64::from(st.config.pwr_dbm.clamp(20, 60));
        let rep = crate::advisor::advise_bands(
            &profile,
            &st.config.grid,
            target,
            now,
            &st.solar_indices,
            pwr_dbm,
            narrow_locked,
            &live_spots,
        );
        st.band_advisor_error = None;
        st.band_advisor_report = Some(rep.clone());
        Ok(rep)
    }

    /// Manually override solar SFI & Kp indices (for offline / field testing).
    pub fn set_solar_indices_manual(
        &self,
        sfi: f32,
        kp: f32,
    ) -> Result<crate::advisor::SolarIndices, String> {
        if !sfi.is_finite() || !(60.0..=300.0).contains(&sfi) {
            return Err(format!("SFI must be in 60..=300 (got {sfi})"));
        }
        if !kp.is_finite() || !(0.0..=9.0).contains(&kp) {
            return Err(format!("Kp must be in 0..=9 (got {kp})"));
        }
        let idx = crate::advisor::SolarIndices {
            sfi,
            kp,
            a_index: crate::advisor::kp_to_approx_a(kp),
            source: crate::advisor::SolarSource::ManualOverride,
            updated_utc: Some(Utc::now()),
        };
        {
            let mut st = self.state.lock().unwrap();
            st.solar_gen = st.solar_gen.wrapping_add(1);
            st.solar_indices = idx.clone();
            st.solar_last_error = None;
        }
        (self.wake_ui)();
        Ok(idx)
    }

    /// Fetch live SFI & Kp from NOAA SWPC off the UI thread (graceful offline fallback on error).
    /// Guarded by monotonic `solar_gen` so an in-flight fetch never overwrites a newer manual override.
    pub fn refresh_solar_indices(&self) {
        let my_gen = {
            let mut st = self.state.lock().unwrap();
            if st.solar_fetching {
                return;
            }
            st.solar_fetching = true;
            st.solar_last_error = None;
            st.solar_gen = st.solar_gen.wrapping_add(1);
            st.solar_gen
        };
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let res = crate::advisor::fetch_noaa_solar_indices();
            if let Ok(mut st) = st_c.lock() {
                st.solar_fetching = false;
                if st.solar_gen != my_gen {
                    // Operator manually overrode solar indices while fetch was in flight.
                    return;
                }
                match res {
                    Ok(idx) => {
                        let msg = format!(
                            "NOAA SWPC solar indices updated: SFI {:.0} | Kp {:.1} | A {}",
                            idx.sfi, idx.kp, idx.a_index
                        );
                        st.solar_indices = idx;
                        st.solar_last_error = None;
                        st.set_last_notice(msg);
                    }
                    Err(e) => {
                        st.solar_last_error = Some(e.clone());
                        st.set_last_notice(format!(
                            "NOAA solar fetch failed (keeping current indices): {e}"
                        ));
                    }
                }
            }
            wake();
        });
    }

    /// Attach an already-open daemon connection without the normal connect handshake.
    /// For frontend tests that run against a scripted fake daemon.
    #[doc(hidden)]
    pub fn attach_connection_for_test(&self, conn: OhfConnection) {
        *self.conn.lock().unwrap() = Some(Arc::new(conn));
    }

    /// Toggle 500 Hz Narrow Only mode live on the running daemon (without restarting).
    pub fn set_narrow_only_live(&self, enabled: bool) {
        let prev = {
            let mut st = self.state.lock().unwrap();
            let prev = st.link_status.as_mut().map(|ls| {
                let old = ls.narrow_only;
                ls.narrow_only = enabled;
                old
            });
            st.narrow_auto_cq_gear_if_needed();
            prev
        };
        (self.wake_ui)();
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let Some(c) = conn else {
                // No running modem: this is a *session* toggle, so there is nothing to switch.
                // Writing `config.narrow_only` here would turn it into Setup's permanent option,
                // which the next modem start passes as `--narrow-only` = a hard narrow lock.
                if let Ok(mut s) = st_c.lock() {
                    if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                        ls.narrow_only = old;
                    }
                    s.set_last_notice(
                        "No modem connected: narrow/wide session mode applies to a running modem. \
                         Use Setup → Narrow Only for a permanent 500 Hz lock.",
                    );
                }
                wake();
                return;
            };
            match c.send_cmd(&ControlCmd::SetNarrowOnly { enabled }) {
                Ok(resp) if resp.ok => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(actual)) = (
                            s.link_status.as_mut(),
                            resp.extra.get("narrow_only").and_then(|v| v.as_bool()),
                        ) {
                            ls.narrow_only = actual;
                        }
                        s.set_last_notice(if enabled {
                            "Switched session to 500 Hz Narrow Only (G0/N1–N3)."
                        } else {
                            "Switched session to Wide mode (G0–G7)."
                        });
                    }
                    wake();
                }
                Ok(resp) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                            ls.narrow_only = old;
                        }
                        s.set_last_notice(
                            resp.error
                                .unwrap_or_else(|| "Modem refused narrow/wide mode change".into()),
                        );
                    }
                    wake();
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev) {
                            ls.narrow_only = old;
                        }
                        s.set_last_notice(format!("Narrow/wide switch failed: {e}"));
                    }
                    wake();
                }
            }
        });
    }

    /// QSY to a calling preset and optionally auto-switch session narrow/wide mode
    /// (never overrides a hard `--narrow-only` lock or Setup's permanent `narrow_only`).
    ///
    /// PR #97 review: the two daemon commands are ordered by direction so no wide burst can key
    /// on the new band before the mode switch. Narrow TX is legal on any segment, wide TX on a
    /// narrow segment is not, and the engine services its TX queue as soon as a QSY completes:
    /// going narrow switches first and then tunes (reverting the switch if tuning fails); going
    /// wide tunes first and then switches. A failed QSY also restores the Auto-CQ gear.
    pub fn select_calling_preset(&self, dial_hz: f64, mode: CallingMode) {
        self.select_calling_preset_internal(dial_hz, mode, None);
    }

    fn select_calling_preset_internal(
        &self,
        dial_hz: f64,
        mode: CallingMode,
        expected_hop_gen: Option<u64>,
    ) {
        if !dial_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&dial_hz) {
            if let Ok(mut s) = self.state.lock() {
                s.set_last_notice(format!(
                    "Invalid QSY frequency ({:.4} MHz — expected 0.1–1500 MHz).",
                    dial_hz / 1e6
                ));
            }
            (self.wake_ui)();
            return;
        }
        if expected_hop_gen.is_none() {
            let was_tx_now = {
                let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                st.is_tx_active()
                    || st.link_status.as_ref().is_some_and(|l| l.ohfd_tx_active)
                    || st.ohfd_hop.phase == crate::ohfd_hop::OhfdHopPhase::Transmitting
            };
            self.stop_ohfd_hop("Manual QSY", true);
            if was_tx_now {
                if let Ok(mut s) = self.state.lock() {
                    s.set_last_notice(
                        "Cannot QSY while transmitting or calibrating TX (aborted any active OHFD hop TX).",
                    );
                }
                (self.wake_ui)();
                return;
            }
        }
        self.defer_auto_cq_for_qsy(QSY_AUTO_CQ_SETTLE);
        let my_gen = self.qsy_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let qsy_mu = Arc::clone(&self.qsy_mu);
        let qsy_gen = Arc::clone(&self.qsy_gen);
        let hop_gen_ref = Arc::clone(&self.ohfd_hop_gen);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let _qsy_guard = qsy_mu.lock().unwrap_or_else(|e| e.into_inner());
            if qsy_gen.load(Ordering::SeqCst) != my_gen {
                return;
            }
            if let Some(exp) = expected_hop_gen {
                if hop_gen_ref.load(Ordering::SeqCst) != exp
                    || !st_c.lock().unwrap_or_else(|e| e.into_inner()).ohfd_hop.active
                {
                    return;
                }
            }
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.config.manual_freq_hz = dial_hz;
                    s.set_last_notice(
                        "Modem is offline — click 'Start / Connect' or start the modem in Setup to QSY.",
                    );
                }
                wake();
                return;
            };
            let Some((switch_to, prev_narrow, prev_gear)) = ({
                let mut st = st_c.lock().unwrap_or_else(|e| e.into_inner());
                if st.is_tx_active()
                    || st.ohfd_hop.phase == crate::ohfd_hop::OhfdHopPhase::Transmitting
                {
                    st.set_last_notice("Cannot QSY while transmitting or calibrating TX.");
                    None
                } else {
                    let switch_to = if !st.config.auto_narrow_on_preset {
                        None
                    } else if let Some(ls) = &st.link_status {
                        if ls.narrow_locked {
                            None
                        } else if mode.is_narrow() && !ls.narrow_only {
                            Some(true)
                        } else if !mode.is_narrow() && ls.narrow_only && !st.config.narrow_only {
                            Some(false)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(en) = switch_to {
                        let prev_gear = st.auto_cq.gear.clone();
                        let old = st.link_status.as_mut().map(|ls| {
                            let prev_v = ls.narrow_only;
                            ls.narrow_only = en;
                            prev_v
                        });
                        st.narrow_auto_cq_gear_if_needed();
                        Some((switch_to, old, Some(prev_gear)))
                    } else {
                        Some((None, None, None))
                    }
                }
            }) else {
                wake();
                return;
            };
            wake();

            // Undo the optimistic narrow flag and any Auto-CQ gear change it caused.
            let restore = |s: &mut AppState| {
                if let (Some(ls), Some(old)) = (s.link_status.as_mut(), prev_narrow) {
                    ls.narrow_only = old;
                }
                if let Some(g) = &prev_gear {
                    s.auto_cq.gear = g.clone();
                }
            };
            if switch_to == Some(true) && !send_narrow_only_and_apply(&c, &st_c, true) {
                if let Ok(mut s) = st_c.lock() {
                    restore(&mut s);
                }
                wake();
                return;
            }
            if !send_set_freq_and_apply(&c, &st_c, dial_hz) {
                if switch_to == Some(true) {
                    // Tuning failed: put the daemon back in the mode it had on this band.
                    let _ = c.send_cmd(&ControlCmd::SetNarrowOnly { enabled: false });
                }
                if let Ok(mut s) = st_c.lock() {
                    restore(&mut s);
                    if let Some(exp) = expected_hop_gen {
                        if hop_gen_ref.load(Ordering::SeqCst) == exp && s.ohfd_hop.active {
                            hop_gen_ref.fetch_add(1, Ordering::SeqCst);
                            let h = s.ohfd_hop.hop_count;
                            s.ohfd_hop.stop(format!(
                                "CAT tune failed ({:.3} MHz, {h} hops)",
                                dial_hz / 1e6
                            ));
                            s.set_last_notice(format!(
                                "OHFD band hopping stopped: CAT tune to {:.3} MHz failed.",
                                dial_hz / 1e6
                            ));
                        }
                    }
                }
                wake();
                return;
            }
            // Re-anchor the Auto-CQ and OHFD-Hop settle windows to the QSY's completion: a slow
            // CAT QSY can outlast a window counted from the initial click/hop dispatch.
            if let Ok(mut s) = st_c.lock() {
                defer_auto_cq_locked(&mut s, QSY_AUTO_CQ_SETTLE);
                if let Some(exp) = expected_hop_gen {
                    if hop_gen_ref.load(Ordering::SeqCst) == exp && s.ohfd_hop.active {
                        s.ohfd_hop.qsy_issued_at = Some(Instant::now());
                    }
                }
            }
            if switch_to == Some(false) && !send_narrow_only_and_apply(&c, &st_c, false) {
                if let Ok(mut s) = st_c.lock() {
                    restore(&mut s);
                }
            }
            wake();
        });
    }

    /// Atomically QSY to a Live ACDS Node's dial frequency/mode and initiate `CONNECT` on a single
    /// serialized worker holding `qsy_mu` — preventing wrong-frequency or wrong-mode TX races.
    pub fn qsy_and_connect_node(&self, callsign: String, dial_hz: u64, narrow: bool) {
        let peer = callsign.trim().to_ascii_uppercase();
        if peer.is_empty() || dial_hz < 1_800_000 {
            self.state
                .lock()
                .unwrap()
                .set_last_notice("Live node entry is missing a valid callsign or dial frequency.");
            (self.wake_ui)();
            return;
        }
        {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice("Modem is offline — start/connect the daemon before connecting to a Live Node.");
                (self.wake_ui)();
                return;
            }
            if let Some(ref fq_peer) = st.pota_qso.active.as_ref().map(|a| a.peer_call.clone()) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase ACK wait to {fq_peer} is in progress — cancel or wait before QSY & Connect."
                ));
                (self.wake_ui)();
                return;
            }
            if st.is_tx_active() {
                st.set_last_notice("Cannot QSY & Connect while transmitting or calibrating TX.");
                (self.wake_ui)();
                return;
            }
            if !narrow {
                let locked = st
                    .link_status
                    .as_ref()
                    .is_some_and(|ls| ls.narrow_locked)
                    || st.config.narrow_only;
                if locked {
                    st.set_last_notice(format!(
                        "{peer} is a Wide (OHF2800) node, but Narrow Only lock is enabled in Setup."
                    ));
                    (self.wake_ui)();
                    return;
                }
            }
            let active_prof = st.active_bandplan().profile.clone();
            let enforce_bp = st
                .link_status
                .as_ref()
                .map(|ls| ls.enforce_bandplan)
                .unwrap_or(st.config.enforce_bandplan);
            if let Err(policy_err) =
                crate::nodes::validate_live_node_dial(&active_prof, enforce_bp, dial_hz, narrow)
            {
                st.set_last_notice(format!("Refused QSY & Connect to {peer}: {policy_err}"));
                (self.wake_ui)();
                return;
            }
        }

        let target_hz = dial_hz as f64;
        self.defer_auto_cq_for_qsy(QSY_AUTO_CQ_SETTLE);
        let my_gen = self.qsy_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let qsy_mu = Arc::clone(&self.qsy_mu);
        let qsy_gen = Arc::clone(&self.qsy_gen);
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || {
            let _qsy_guard = qsy_mu.lock().unwrap_or_else(|e| e.into_inner());
            if qsy_gen.load(Ordering::SeqCst) != my_gen {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice(format!(
                        "QSY & Connect to {peer} cancelled: superseded by another QSY."
                    ));
                }
                wake();
                return;
            }
            let Some(c) = conn else {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice("Modem disconnected before QSY & Connect could run.");
                }
                wake();
                return;
            };
            let (cur_narrow, cat_live) = {
                let st = st_c.lock().unwrap_or_else(|e| e.into_inner());
                if st.is_tx_active() {
                    drop(st);
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice("Cannot QSY & Connect while transmitting.");
                    }
                    wake();
                    return;
                }
                (
                    st.link_status.as_ref().is_some_and(|ls| ls.narrow_only),
                    st.link_status
                        .as_ref()
                        .and_then(|ls| ls.cat_live)
                        == Some(true),
                )
            };

            // PR #97 safe ordering: tighten to narrow BEFORE QSY; widen ONLY AFTER QSY succeeds.
            if narrow && !cur_narrow && !send_narrow_only_and_apply(&c, &st_c, true) {
                wake();
                return;
            }
            let Some((reported_hz, source)) = send_set_freq_and_apply_detail(&c, &st_c, target_hz)
            else {
                if narrow && !cur_narrow {
                    let _ = send_narrow_only_and_apply(&c, &st_c, false);
                }
                wake();
                return;
            };
            // Verify SET_FREQ actually reported a matching dial before widening or connecting.
            let qsy_matched = reported_hz.is_some_and(|a| (a - target_hz).abs() <= 100.0);
            if !qsy_matched {
                if narrow && !cur_narrow {
                    let _ = send_narrow_only_and_apply(&c, &st_c, false);
                }
                if let Ok(mut s) = st_c.lock() {
                    let got_str = reported_hz
                        .map(|a| format!("{:.4} MHz", a / 1e6))
                        .unwrap_or_else(|| "unknown".into());
                    s.set_last_notice(format!(
                        "QSY to {:.4} MHz was not confirmed (daemon reported {got_str}) — Connect to {peer} aborted.",
                        target_hz / 1e6
                    ));
                }
                wake();
                return;
            }
            if !narrow && cur_narrow && !send_narrow_only_and_apply(&c, &st_c, false) {
                wake();
                return;
            }
            let need_cat_verify = cat_live || source == "cat";
            if need_cat_verify {
                // Allow VFO/CAT relays and audio pipeline to settle before keying CONNECT.
                thread::sleep(Duration::from_millis(300));
            }
            if qsy_gen.load(Ordering::SeqCst) != my_gen {
                if let Ok(mut s) = st_c.lock() {
                    s.set_last_notice(format!(
                        "Connect to {peer} cancelled: superseded by another QSY during settle."
                    ));
                }
                wake();
                return;
            }
            if need_cat_verify {
                // Re-query live daemon STATUS after settle so we never key CONNECT on the old dial.
                match c.send_cmd(&ControlCmd::Status) {
                    Ok(resp) if resp.ok => {
                        let live_cat = resp
                            .extra
                            .get("cat_live")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let live_dial = resp.extra.get("dial_freq_hz").and_then(|v| v.as_f64());
                        let live_narrow = resp.extra.get("narrow_only").and_then(|v| v.as_bool());
                        let dial_ok = live_dial.is_some_and(|a| (a - target_hz).abs() <= 100.0);
                        let mode_ok = live_narrow.is_none_or(|n| n == narrow);
                        if !live_cat || !dial_ok || !mode_ok {
                            if let Ok(mut s) = st_c.lock() {
                                let got_str = live_dial
                                    .map(|a| format!("{:.4} MHz", a / 1e6))
                                    .unwrap_or_else(|| "unknown".into());
                                s.set_last_notice(format!(
                                    "CAT readback after QSY did not confirm {:.4} MHz ({}, cat_live={live_cat}, got {got_str}) — Connect to {peer} aborted.",
                                    target_hz / 1e6,
                                    if narrow { "OHF500" } else { "OHF2800" }
                                ));
                            }
                            wake();
                            return;
                        }
                    }
                    Ok(resp) => {
                        if let Ok(mut s) = st_c.lock() {
                            s.set_last_notice(format!(
                                "Could not verify CAT dial before Connect to {peer}: {}",
                                resp.error.as_deref().unwrap_or("STATUS refused")
                            ));
                        }
                        wake();
                        return;
                    }
                    Err(e) => {
                        if let Ok(mut s) = st_c.lock() {
                            s.set_last_notice(format!(
                                "Could not verify CAT dial before Connect to {peer}: {e}"
                            ));
                        }
                        wake();
                        return;
                    }
                }
            }
            let gear = if narrow { "N1" } else { "G2" };
            let cmd = ControlCmd::Connect {
                peer: peer.clone(),
                gear: Some(gear.to_owned()),
                carrier_hz: Some(ohf_proto::USB_CARRIER_HZ),
            };
            match c.send_cmd(&cmd) {
                Ok(resp) => {
                    if !resp.ok {
                        let err = resp.error.as_deref().unwrap_or("Connect refused");
                        if let Ok(mut s) = st_c.lock() {
                            s.set_last_notice(format!("QSY succeeded, but Connect to {peer} failed: {err}"));
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut s) = st_c.lock() {
                        s.set_last_notice(format!("Connect to {peer} failed: {e}"));
                    }
                }
            }
            wake();
        });
    }

    fn push_profile_to_daemon(&self, profile: BandplanProfile, enforce_bandplan: Option<bool>) {
        let conn = self.conn.lock().unwrap().clone();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        thread::spawn(move || push_profile_blocking(conn, &st_c, &wake, profile, enforce_bandplan));
    }

    /// Fetch and SHA-256-verify updated country/regional profiles from GitHub in the background.
    pub fn check_verified_profiles(&self) {
        let root_dir = {
            let mut st = self.state.lock().unwrap();
            if matches!(st.profile_sync_state, ProfileSyncState::Checking) {
                return;
            }
            st.profile_sync_state = ProfileSyncState::Checking;
            st.bandplan_registry
                .root_dir()
                .map(Path::to_path_buf)
                .unwrap_or_else(default_profiles_dir)
        };
        (self.wake_ui)();
        let st_c = Arc::clone(&self.state);
        let wake = Arc::clone(&self.wake_ui);
        let conn = self.conn.lock().unwrap().clone();
        thread::spawn(move || {
            let mut reg = ProfileRegistry::load_from_dir(&root_dir);
            let outcome = sync_verified_profiles_online(&mut reg);
            let to_push = st_c
                .lock()
                .ok()
                .and_then(|mut st| st.apply_profile_sync_outcome(outcome));
            wake();
            if let Some((profile, enf)) = to_push {
                push_profile_blocking(conn, &st_c, &wake, profile, Some(enf));
            }
        });
    }

    /// Validate and import a local `.toml` profile file into `<data_dir>/profiles/custom/`,
    /// then select it as the active profile.
    ///
    /// When `overwrite` is `false` and a custom profile with the same ID already exists,
    /// returns `Err(BandplanError::AlreadyExists(id))` without modifying disk.
    pub fn import_profile_file(
        &self,
        src: &Path,
        overwrite: bool,
    ) -> Result<(BandplanProfile, PathBuf), ohf_proto::BandplanError> {
        let (profile, dest) = {
            let mut st = self.state.lock().unwrap();
            let (p, path) = st.bandplan_registry.import_local_file(src, overwrite)?;
            st.config.bandplan_profile_id = p.id.clone();
            st.set_last_notice(format!(
                "Imported custom profile {} ({}) -> {}",
                p.name,
                p.id,
                path.display()
            ));
            (p, path)
        };
        self.save_config();
        (self.wake_ui)();
        let enf = self.state.lock().unwrap().config.enforce_bandplan;
        self.push_profile_to_daemon(profile.clone(), Some(enf));
        Ok((profile, dest))
    }

    /// Clone the currently active profile into `<data_dir>/profiles/custom/<new_id>.toml`
    /// and switch to it.
    pub fn duplicate_active_profile(
        &self,
        new_id: &str,
        new_name: &str,
    ) -> Result<(BandplanProfile, PathBuf), String> {
        let (cloned, dest) = {
            let mut st = self.state.lock().unwrap();
            let active = st.active_bandplan().profile.clone();
            let cloned = active
                .clone_as_custom(new_id, new_name)
                .map_err(|e| e.to_string())?;
            let path = st
                .bandplan_registry
                .save_custom(&cloned)
                .map_err(|e| e.to_string())?;
            st.config.bandplan_profile_id = cloned.id.clone();
            st.set_last_notice(format!(
                "Duplicated profile as {} -> {}",
                cloned.id,
                path.display()
            ));
            (cloned, path)
        };
        self.save_config();
        (self.wake_ui)();
        let enf = self.state.lock().unwrap().config.enforce_bandplan;
        self.push_profile_to_daemon(cloned.clone(), Some(enf));
        Ok((cloned, dest))
    }

    /// Save edits to a custom profile and re-push it live if it is currently active.
    pub fn save_custom_profile(&self, profile: BandplanProfile) -> Result<PathBuf, String> {
        let (path, is_active, enf) = {
            let mut st = self.state.lock().unwrap();
            let path = st
                .bandplan_registry
                .save_custom(&profile)
                .map_err(|e| e.to_string())?;
            let active = st.config.bandplan_profile_id == profile.id;
            st.set_last_notice(format!(
                "Saved custom profile {} ({})",
                profile.id,
                path.display()
            ));
            (path, active, st.config.enforce_bandplan)
        };
        if is_active {
            self.stop_ohfd_hop("Bandplan profile updated", false);
        }
        (self.wake_ui)();
        if is_active {
            self.push_profile_to_daemon(profile, Some(enf));
        }
        Ok(path)
    }

    /// Reload custom/verified profiles from disk (e.g. after editing a TOML file externally).
    pub fn reload_bandplan_profiles(&self) {
        self.stop_ohfd_hop("Bandplan profiles reloaded", false);
        let (profile, enf) = {
            let mut st = self.state.lock().unwrap();
            st.bandplan_registry.reload();
            let p = st.active_bandplan().profile.clone();
            let enf = st.config.enforce_bandplan;
            let n = st.bandplan_registry.list().len();
            st.set_last_notice(format!("Reloaded {n} bandplan profile(s) from disk."));
            (p, enf)
        };
        (self.wake_ui)();
        self.push_profile_to_daemon(profile, Some(enf));
    }

    /// Start periodic Auto-CQ calling with an operator safety timeout timer.
    #[allow(clippy::too_many_arguments)]
    /// Start periodic Auto-CQ for Rapid / Field QSO mode (`POTA` / `SOTA` / `Contest` / `Casual`),
    /// transmitting each tick via `send_fast_qso_cq` so Field modes use compact CBOR `QsoMessage`
    /// with the operator's live park/summit ref and narrow gear policy.
    pub fn start_fast_qso_auto_cq(
        self: &Arc<Self>,
        carrier_hz: f32,
        interval_sec: u32,
        timeout_min: u32,
        stop_on_reply: bool,
    ) {
        let (is_hunter, in_flight_peer, preview, gear) = {
            let st = self.state.lock().unwrap();
            let cfg = &st.config.pota_qso;
            let is_hunter = cfg.effective_role() == crate::pota_qso::FieldQsoRole::Hunter;
            let in_flight = st.pota_qso.in_flight_peer().map(str::to_owned);
            let my_call = st.config.callsign.trim().to_ascii_uppercase();
            let my_grid = st.config.grid.trim().to_ascii_uppercase();
            let preview = crate::pota_qso::format_field_cq_text(
                cfg,
                &st.config.rapid_qso_cq,
                &my_call,
                &my_grid,
            );
            let explicit_narrow = cfg.narrow_gear != crate::pota_qso::NarrowQsoGear::Auto;
            let is_narrow = explicit_narrow
                || st.effective_narrow_only()
                || (carrier_hz - ohf_proto::USB_CARRIER_HZ).abs() >= 40.0;
            let gear = if is_narrow {
                crate::pota_qso::select_narrow_qso_gear(cfg.narrow_gear, true, None, None)
            } else {
                "G2".to_owned()
            };
            (is_hunter, in_flight, preview, gear)
        };
        if is_hunter {
            self.state
                .lock()
                .unwrap()
                .set_last_notice("Switch Role to Activator before starting Field Auto-CQ.");
            (self.wake_ui)();
            return;
        }
        if let Some(peer) = in_flight_peer {
            self.state.lock().unwrap().set_last_notice(format!(
                "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX first."
            ));
            (self.wake_ui)();
            return;
        }
        self.start_auto_cq_impl(
            preview,
            ohf_proto::StreamId::Qso as u8,
            gear,
            carrier_hz,
            interval_sec,
            timeout_min,
            stop_on_reply,
            true,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_auto_cq(
        self: &Arc<Self>,
        message: String,
        stream_id: u8,
        gear: String,
        carrier_hz: f32,
        interval_sec: u32,
        timeout_min: u32,
        stop_on_reply: bool,
    ) {
        self.start_auto_cq_impl(
            message,
            stream_id,
            gear,
            carrier_hz,
            interval_sec,
            timeout_min,
            stop_on_reply,
            false,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_auto_cq_impl(
        self: &Arc<Self>,
        message: String,
        stream_id: u8,
        gear: String,
        carrier_hz: f32,
        interval_sec: u32,
        timeout_min: u32,
        stop_on_reply: bool,
        field_fast_qso: bool,
    ) {
        let msg = message.trim().to_owned();
        if msg.is_empty() {
            self.state.lock().unwrap().set_last_notice("Enter a CQ message before starting Auto-CQ.");
            (self.wake_ui)();
            return;
        }
        let interval = interval_sec.clamp(15, 600);
        let timeout = timeout_min.clamp(1, 240);
        let now = Instant::now();
        let my_gen = {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                st.set_last_notice("Modem is offline — start the modem in Setup before starting Auto-CQ.");
                (self.wake_ui)();
                return;
            }
            if st
                .link_status
                .as_ref()
                .map(|s| s.state != "IDLE")
                .unwrap_or(false)
            {
                st.set_last_notice("Already connected to a peer — disconnect before starting Auto-CQ.");
                (self.wake_ui)();
                return;
            }
            if st.config.pota_qso.effective_role() == crate::pota_qso::FieldQsoRole::Hunter {
                st.set_last_notice("Switch Role to Activator before starting Auto-CQ.");
                drop(st);
                (self.wake_ui)();
                return;
            }
            if let Some(peer) = st.pota_qso.in_flight_peer().map(str::to_owned) {
                st.set_last_notice(format!(
                    "Fast-QSO TX / Chase RV3 ACK wait to {peer} is in progress — wait for ACK/timeout or cancel TX first."
                ));
                drop(st);
                (self.wake_ui)();
                return;
            }
            // Bump generation under the state lock BEFORE updating `st.auto_cq` so any previous
            // Auto-CQ worker thread cannot wake up in the gap and fire a duplicate CQ.
            let gen = self.auto_cq_gen.fetch_add(1, Ordering::SeqCst) + 1;
            st.config.auto_cq_interval_sec = interval;
            st.config.auto_cq_timeout_min = timeout;
            st.config.auto_cq_stop_on_reply = stop_on_reply;
            let prof = st.profile_name.clone();
            let portable = st.portable_dir.clone();
            let _ = st
                .config
                .save_to_location(prof.as_deref(), portable.as_deref());

            let first_tx_at = match st.last_auto_cq_tx_at {
                Some(prev) if now.saturating_duration_since(prev) < AUTO_CQ_MIN_REFIRE_GUARD => {
                    prev + AUTO_CQ_MIN_REFIRE_GUARD
                }
                _ => now,
            };
            if field_fast_qso {
                st.pota_qso.active = None;
                st.pota_qso.clear_completed();
                st.pota_qso.activator_cooldown_until = None;
            }
            st.auto_cq = AutoCqStatus {
                active: true,
                message: msg.clone(),
                gear: gear.clone(),
                carrier_hz,
                stream_id,
                interval_sec: interval,
                timeout_min: timeout,
                stop_on_reply,
                started_at: Some(now),
                expires_at: Some(now + Duration::from_secs(timeout as u64 * 60)),
                next_tx_at: Some(first_tx_at),
                sent_count: 0,
                deferred_busy: false,
                last_stop_reason: None,
                field_fast_qso,
            };
            st.push_chat(
                "AUTO-CQ",
                format!("Started: calling every ~{interval}s on {gear} (auto-stop in {timeout}m)"),
                true,
                true,
            );
            gen
        };
        (self.wake_ui)();

        // Prevent Auto-CQ, Band Hopping, and OHFD Repeat from contending for PTT / CAT.
        self.stop_ohfd_repeat("Auto-CQ started", false);
        self.stop_ohfd_hop("Auto-CQ started", false);
        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-auto-cq".into())
            .spawn(move || {
                let mut last_ui_tick = Instant::now();
                loop {
                    if ctrl_c.auto_cq_gen.load(Ordering::SeqCst) != my_gen {
                        break;
                    }
                    let mut fire_cq: Option<(String, u8, String, f32, bool)> = None;
                    let mut should_exit = false;
                    let mut wake_now = false;
                    {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if ctrl_c.auto_cq_gen.load(Ordering::SeqCst) != my_gen || !st.auto_cq.active {
                            break;
                        }
                        let now = Instant::now();
                        if !matches!(st.conn_state, ConnectionState::Connected { .. }) {
                            st.auto_cq.stop("Modem disconnected");
                            st.push_chat("AUTO-CQ", "Stopped (modem disconnected)", false, true);
                            should_exit = true;
                            wake_now = true;
                        } else if st
                            .link_status
                            .as_ref()
                            .map(|s| s.state != "IDLE")
                            .unwrap_or(false)
                        {
                            st.auto_cq.stop("Link active");
                            st.push_chat("AUTO-CQ", "Stopped (link active)", false, true);
                            should_exit = true;
                            wake_now = true;
                        } else if st.auto_cq.expires_at.map(|e| now >= e).unwrap_or(true) {
                            let count = st.auto_cq.sent_count;
                            let mins = st.auto_cq.timeout_min;
                            let reason = format!("Timeout reached ({mins}m, {count} CQs sent)");
                            st.auto_cq.stop(reason.clone());
                            st.push_chat("AUTO-CQ", format!("Stopped: {reason}"), false, true);
                            st.set_last_notice(format!("Auto-CQ finished: {reason}"));
                            should_exit = true;
                            wake_now = true;
                        } else if st.auto_cq.next_tx_at.map(|t| now >= t).unwrap_or(false) {
                            let ignore_busy = st
                                .link_status
                                .as_ref()
                                .map(|s| s.ignore_busy)
                                .unwrap_or(false);
                            let wf_flags = st.waterfall.state_flags;
                            let wf_busy_mask = if ignore_busy {
                                state_flags::PTT | state_flags::RX_SYNC
                            } else {
                                state_flags::PTT | state_flags::BUSY | state_flags::RX_SYNC
                            };
                            let wf_busy = (wf_flags & wf_busy_mask) != 0;
                            let ls_busy = st
                                .link_status
                                .as_ref()
                                .map(|s| {
                                    s.tx_hold
                                        || (s.channel_busy && !s.ignore_busy)
                                        || !s.tx_pending.is_empty()
                                        || s.pending_dgrams > 0
                                        || s.tx_queue_bytes > 0
                                })
                                .unwrap_or(false);
                            if wf_busy || ls_busy {
                                st.auto_cq.deferred_busy = true;
                                let seed = auto_cq_entropy_seed(&st.config.callsign, st.auto_cq.sent_count);
                                st.auto_cq.next_tx_at = Some(now + auto_cq_busy_defer_delay(seed));
                                wake_now = true;
                            } else if st.auto_cq.field_fast_qso && st.pota_qso.active.is_some() {
                                // A QSO started while Auto-CQ was pending: stop cleanly rather
                                // than transmitting a stale CQ or clearing the active QSO.
                                st.auto_cq.stop("Fast-QSO active");
                                st.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
                                should_exit = true;
                                wake_now = true;
                            } else {
                                st.auto_cq.deferred_busy = false;
                                if st.auto_cq.field_fast_qso {
                                    let my_call = st.config.callsign.trim().to_ascii_uppercase();
                                    let my_grid = st.config.grid.trim().to_ascii_uppercase();
                                    let cfg = &st.config.pota_qso;
                                    let new_msg = crate::pota_qso::format_field_cq_text(
                                        cfg,
                                        &st.config.rapid_qso_cq,
                                        &my_call,
                                        &my_grid,
                                    );
                                    let explicit_narrow =
                                        cfg.narrow_gear != crate::pota_qso::NarrowQsoGear::Auto;
                                    let is_narrow = explicit_narrow
                                        || st.effective_narrow_only()
                                        || (st.auto_cq.carrier_hz - ohf_proto::USB_CARRIER_HZ).abs()
                                            >= 40.0;
                                    let new_gear = if is_narrow {
                                        crate::pota_qso::select_narrow_qso_gear(
                                            cfg.narrow_gear,
                                            true,
                                            None,
                                            None,
                                        )
                                    } else {
                                        "G2".to_owned()
                                    };
                                    st.auto_cq.message = new_msg;
                                    st.auto_cq.gear = new_gear;
                                } else {
                                    st.narrow_auto_cq_gear_if_needed();
                                }
                                fire_cq = Some((
                                    st.auto_cq.message.clone(),
                                    st.auto_cq.stream_id,
                                    st.auto_cq.gear.clone(),
                                    st.auto_cq.carrier_hz,
                                    st.auto_cq.field_fast_qso,
                                ));
                                wake_now = true;
                            }
                        }
                    }

                    if let Some((txt, sid, g, slot, is_field_fast)) = fire_cq {
                        let sent = if is_field_fast {
                            ctrl_c.send_fast_qso_cq_inner(Some(slot), Some(my_gen))
                        } else {
                            ctrl_c.send_dgram_inner("CQ", &txt, sid, Some(g), Some(slot), Some(my_gen))
                        };
                        if sent {
                            let mut st = ctrl_c.state.lock().unwrap();
                            if ctrl_c.auto_cq_gen.load(Ordering::SeqCst) == my_gen && st.auto_cq.active {
                                let now = Instant::now();
                                st.auto_cq.sent_count += 1;
                                st.last_auto_cq_tx_at = Some(now);
                                let iv = st.auto_cq.interval_sec;
                                let seed =
                                    auto_cq_entropy_seed(&st.config.callsign, st.auto_cq.sent_count);
                                st.auto_cq.next_tx_at =
                                    Some(now + auto_cq_jittered_interval(iv, seed));
                            }
                        }
                    }
                    if wake_now || last_ui_tick.elapsed() >= Duration::from_secs(1) {
                        last_ui_tick = Instant::now();
                        (ctrl_c.wake_ui)();
                    }
                    if should_exit {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            })
            .ok();
    }

    /// Stop periodic Auto-CQ calling cleanly.
    pub fn stop_auto_cq(&self, reason: &str) {
        self.auto_cq_gen.fetch_add(1, Ordering::SeqCst);
        let was_active = {
            let mut st = self.state.lock().unwrap();
            if st.auto_cq.active {
                let count = st.auto_cq.sent_count;
                st.auto_cq.stop(reason);
                st.push_chat(
                    "AUTO-CQ",
                    format!("Stopped ({reason}; {count} CQs sent)"),
                    false,
                    true,
                );
                true
            } else {
                false
            }
        };
        if was_active {
            (self.wake_ui)();
        }
    }

    /// Render the selected QSL template, save an archived copy, bump card serial, and transmit over HF Stream #2.
    pub fn send_qsl_card(
        &self,
        template_filename: &str,
        peer_override: Option<&str>,
    ) -> Result<(PathBuf, QslRenderResult), String> {
        let (rendered, sent_dir, is_connected) = {
            let st = self.state.lock().unwrap();
            let conn = st
                .link_status
                .as_ref()
                .map(|s| s.state == "CONNECTED")
                .unwrap_or(false);
            let res = render_qsl_for_state(&st, template_filename, peer_override);
            (res, PathBuf::from(&st.config.qsl_sent_dir), conn)
        };
        if !is_connected {
            return Err("Connect to a peer first before sending a QSL card over HF.".into());
        }
        fs::create_dir_all(&sent_dir).map_err(|e| format!("Failed to create qsl_sent folder: {e}"))?;
        let saved_path = sent_dir.join(&rendered.filename);
        fs::write(&saved_path, rendered.text.as_bytes())
            .map_err(|e| format!("Failed to archive QSL card: {e}"))?;

        {
            let mut st = self.state.lock().unwrap();
            st.config.qsl_selected_template = template_filename.to_owned();
            st.config.qsl_card_counter = st.config.qsl_card_counter.saturating_add(1);
            let prof = st.profile_name.clone();
            let portable = st.portable_dir.clone();
            let _ = st
                .config
                .save_to_location(prof.as_deref(), portable.as_deref());
        }

        self.send_file_bytes(
            &rendered.filename,
            rendered.text.as_bytes(),
            Some(saved_path.to_string_lossy().into_owned()),
        );
        Ok((saved_path, rendered))
    }

    /// Render the selected QSL template and save a `.txt` copy locally (without transmitting).
    pub fn save_qsl_card_copy(
        &self,
        template_filename: &str,
        peer_override: Option<&str>,
        dest_override: Option<&Path>,
    ) -> Result<(PathBuf, QslRenderResult), String> {
        let (rendered, sent_dir) = {
            let st = self.state.lock().unwrap();
            let res = render_qsl_for_state(&st, template_filename, peer_override);
            (res, PathBuf::from(&st.config.qsl_sent_dir))
        };
        let dest = match dest_override {
            Some(p) => {
                if let Some(parent) = p.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                p.to_path_buf()
            }
            None => {
                fs::create_dir_all(&sent_dir)
                    .map_err(|e| format!("Failed to create qsl_sent folder: {e}"))?;
                sent_dir.join(&rendered.filename)
            }
        };
        fs::write(&dest, rendered.text.as_bytes())
            .map_err(|e| format!("Failed to save QSL card: {e}"))?;
        {
            let mut st = self.state.lock().unwrap();
            st.config.qsl_selected_template = template_filename.to_owned();
            st.set_last_notice(format!("Saved QSL card -> {}", dest.display()));
            let prof = st.profile_name.clone();
            let portable = st.portable_dir.clone();
            let _ = st
                .config
                .save_to_location(prof.as_deref(), portable.as_deref());
        }
        (self.wake_ui)();
        Ok((dest, rendered))
    }

    /// Check GitHub Releases in a background thread for a newer version of `open-hf-2800`.
    /// When `manual` is false (startup check), transient network errors remain silent so
    /// offline / field-day operators are never interrupted.
    pub fn check_for_updates(self: &Arc<Self>, manual: bool) {
        let include_pre = {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.update_state,
                UpdateState::Checking
                    | UpdateState::Downloading { .. }
                    | UpdateState::LaunchingInstaller { .. }
            ) {
                return;
            }
            if manual {
                st.update_state = UpdateState::Checking;
            }
            st.config.update_include_prereleases
        };
        if manual {
            (self.wake_ui)();
        }

        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-update-check".into())
            .spawn(move || {
                match check_latest_release(include_pre) {
                    Ok(UpdateCheckOutcome::UpdateAvailable(info)) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Available(info);
                    }
                    Ok(UpdateCheckOutcome::UpToDate { latest_tag, .. }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        if manual || !matches!(st.update_state, UpdateState::Available(_)) {
                            st.update_state = UpdateState::UpToDate { latest_tag };
                        }
                    }
                    Err(e) => {
                        if manual {
                            let mut st = ctrl_c.state.lock().unwrap();
                            st.update_state = UpdateState::Error(e);
                        }
                    }
                }
                (ctrl_c.wake_ui)();
            })
            .ok();
    }

    /// Choose whether an applied update restarts this program automatically (default `true`).
    /// Terminal frontends should pass `false` and tell the user to start them again.
    pub fn set_update_relaunch(&self, relaunch: bool) {
        self.update_relaunch
            .store(relaunch, std::sync::atomic::Ordering::Relaxed);
    }

    /// Download, SHA-256 verify, and apply an available release update across Windows, Linux, and macOS.
    ///
    /// Stops any supervised `ohf-modemd` cleanly (unkeying PTT and releasing file locks) right
    /// before replacing binaries or launching the platform installer.
    pub fn install_available_update(self: &Arc<Self>, release: ReleaseInfo) {
        let install_kind = detect_install_kind();
        let ver = release.version.clone();
        {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.update_state,
                UpdateState::Downloading { .. } | UpdateState::LaunchingInstaller { .. }
            ) {
                return;
            }
            st.update_state = UpdateState::Downloading {
                version: ver.clone(),
                stage: "Fetching SHA-256 checksums & downloading update...".into(),
            };
        }
        (self.wake_ui)();

        let ctrl_c = Arc::clone(self);
        thread::Builder::new()
            .name("ohf-update-install".into())
            .spawn(move || {
                let stage_root = match default_update_stage_root() {
                    Ok(p) => p,
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                        (ctrl_c.wake_ui)();
                        return;
                    }
                };
                let Some(asset) = release.asset_for(&install_kind) else {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Error(format!(
                        "This release does not contain a matching package for '{}' yet. Open the GitHub Releases page to download manually.",
                        install_kind.label()
                    ));
                    (ctrl_c.wake_ui)();
                    return;
                };

                {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Downloading {
                        version: ver.clone(),
                        stage: format!("Downloading & SHA-256 verifying {}...", asset.name),
                    };
                }
                (ctrl_c.wake_ui)();

                let verified_path = match download_and_verify_release_asset_for(
                    &release,
                    &install_kind,
                    &asset,
                    &stage_root,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                        (ctrl_c.wake_ui)();
                        return;
                    }
                };

                let apply_stage = match &install_kind {
                    InstallKind::LinuxDeb { .. } | InstallKind::LinuxArchPkg { .. } => {
                        format!(
                            "SHA-256 verified! Waiting for administrator authorization to install v{ver}..."
                        )
                    }
                    _ => format!("SHA-256 verified! Applying v{ver} update..."),
                };
                {
                    let mut st = ctrl_c.state.lock().unwrap();
                    st.update_state = UpdateState::Downloading {
                        version: ver.clone(),
                        stage: apply_stage,
                    };
                }
                (ctrl_c.wake_ui)();

                // Remember whether we took the modem down, so a canceled or failed apply
                // (pkexec dismissed, partial tarball replace, ...) can bring it back up.
                let mut modem_stopped_was_active = None;
                let relaunch = ctrl_c
                    .update_relaunch
                    .load(std::sync::atomic::Ordering::Relaxed);
                let res = apply_verified_update(
                    &install_kind,
                    &ver,
                    &verified_path,
                    &stage_root,
                    relaunch,
                    || {
                        let was_active = matches!(
                            ctrl_c.state.lock().unwrap().conn_state,
                            ConnectionState::Connected { .. } | ConnectionState::Connecting
                        );
                        modem_stopped_was_active = Some(was_active);
                        ctrl_c.save_config();
                        ctrl_c.stop_or_disconnect();
                    },
                );
                let restore_modem = !matches!(res, Ok(ApplyUpdateResult::Relaunching { .. }))
                    && modem_stopped_was_active == Some(true);

                match res {
                    Ok(ApplyUpdateResult::Relaunching { detail }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::LaunchingInstaller {
                            version: ver,
                            detail,
                        };
                        st.update_restart_requested = true;
                    }
                    Ok(ApplyUpdateResult::ManualAction {
                        file_path,
                        command_hint,
                        guidance,
                    }) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::ManualInstallReady {
                            version: ver,
                            file_path,
                            command_hint,
                            guidance,
                        };
                    }
                    Err(e) => {
                        let mut st = ctrl_c.state.lock().unwrap();
                        st.update_state = UpdateState::Error(e);
                    }
                }
                (ctrl_c.wake_ui)();
                if restore_modem {
                    ctrl_c.start_or_connect();
                }
            })
            .ok();
    }
}

/// Send `SET_PROFILE` on `conn` (if connected) and mirror the daemon's answer into `state`.
fn push_profile_blocking(
    conn: Option<Arc<OhfConnection>>,
    st_c: &Arc<Mutex<AppState>>,
    wake: &Arc<dyn Fn() + Send + Sync>,
    profile: BandplanProfile,
    enforce_bandplan: Option<bool>,
) {
    let Some(c) = conn else {
        return;
    };
    let cmd = ControlCmd::SetProfile {
        profile_id: Some(profile.id.clone()),
        profile: Some(Box::new(profile)),
        enforce_bandplan,
    };
    match c.send_cmd(&cmd) {
        Ok(resp) if resp.ok => {
            if let Ok(mut s) = st_c.lock() {
                if let Some(ls) = s.link_status.as_mut() {
                    if let Some(id) = resp.extra.get("profile_id").and_then(|v| v.as_str())
                    {
                        ls.profile_id = id.to_owned();
                    }
                    if let Some(name) =
                        resp.extra.get("profile_name").and_then(|v| v.as_str())
                    {
                        ls.profile_name = name.to_owned();
                    }
                    if let Some(enf) = resp
                        .extra
                        .get("enforce_bandplan")
                        .and_then(|v| v.as_bool())
                    {
                        ls.enforce_bandplan = enf;
                    }
                }
            }
            wake();
        }
        Ok(resp) => {
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(
                    resp.error
                        .unwrap_or_else(|| "Daemon refused bandplan profile change".into()),
                );
            }
            wake();
        }
        Err(e) => {
            if let Ok(mut s) = st_c.lock() {
                s.set_last_notice(format!("Failed to apply bandplan profile: {e}"));
            }
            wake();
        }
    }
}

/// Read a bulletin file, refusing anything over `MAX_BULLETIN_BYTES` *before* reading it, so a
/// large file picked by mistake does not stall the UI thread or load gigabytes into memory.
/// The read itself is also capped, for files whose metadata size is 0 or wrong (pipes, `/dev/*`).
pub fn read_bulletin_file(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read as _;
    let max = ohf_proto::MAX_BULLETIN_BYTES;
    let too_large = |n: u64| {
        format!(
            "Bulletin file {} is too large ({n} B; max {max} B / 64 KiB).",
            path.display()
        )
    };
    let meta = fs::metadata(path)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    if meta.len() > max as u64 {
        return Err(too_large(meta.len()));
    }
    let f = fs::File::open(path)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    f.take(max as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read bulletin file {}: {e}", path.display()))?;
    if bytes.len() > max {
        return Err(too_large(bytes.len() as u64));
    }
    Ok(bytes)
}

impl Drop for AppController {
    fn drop(&mut self) {
        self.stop_or_disconnect();
    }
}

/// Replace old numeric `audio_in` / `audio_out` settings with the matching device's
/// stable `"<name>, <host API>"` id, in memory only; the next save writes it to disk.
fn migrate_saved_audio_devices(s: &mut AppState) {
    use crate::audio_select::migrate_audio_setting;
    if let Some(id) = migrate_audio_setting(&s.config.audio_in, &s.audio_inputs) {
        if let Some(lc) = &mut s.launched_config {
            if lc.audio_in == s.config.audio_in {
                lc.audio_in = id.clone();
            }
        }
        s.config.audio_in = id;
    }
    if let Some(id) = migrate_audio_setting(&s.config.audio_out, &s.audio_outputs) {
        if let Some(lc) = &mut s.launched_config {
            if lc.audio_out == s.config.audio_out {
                lc.audio_out = id.clone();
            }
        }
        s.config.audio_out = id;
    }
}

/// Cap software-rendered (`llvmpipe` / WARP) UI repaint wakeups so CPU rasterizers stay cool
/// and leave ample CPU headroom for real-time 48 kHz audio/DSP on RDP, VMs, and older laptops.
pub const SOFTWARE_RENDERER_MAX_WAKE_FPS: u16 = 10;

/// Compute the minimum interval between telemetry-triggered UI repaint requests.
pub fn telemetry_wake_interval(waterfall_fps: u16, gpu_is_software: bool) -> Duration {
    let mut target_fps = waterfall_fps.clamp(5, 240);
    if gpu_is_software {
        target_fps = target_fps.min(SOFTWARE_RENDERER_MAX_WAKE_FPS);
    }
    // Slight 0.9x headroom so jittery socket arrivals don't skip every other frame.
    let nanos = (900_000_000u64) / u64::from(target_fps);
    Duration::from_nanos(nanos)
}

/// Coalesces rapid back-to-back telemetry frames (e.g. `FftRow` + `AudioMeter` during TX,
/// or socket burst reads) into at most one UI repaint per target frame interval.
pub struct TelemetryWakePacer {
    last_wake: Option<Instant>,
}

impl TelemetryWakePacer {
    pub fn new() -> Self {
        Self { last_wake: None }
    }

    pub fn should_wake(
        &mut self,
        now: Instant,
        waterfall_fps: u16,
        gpu_is_software: bool,
        urgent: bool,
    ) -> bool {
        if urgent {
            self.last_wake = Some(now);
            return true;
        }
        let min_dt = telemetry_wake_interval(waterfall_fps, gpu_is_software);
        let due = self
            .last_wake
            .map(|prev| now.saturating_duration_since(prev) >= min_dt)
            .unwrap_or(true);
        if due {
            self.last_wake = Some(now);
        }
        due
    }
}

impl Default for TelemetryWakePacer {
    fn default() -> Self {
        Self::new()
    }
}

/// fix11: serializes live Setup saves + daemon commands, newest edit wins (rapid edits can't land out of order).
static LIVE_SETTINGS_LOCK: Mutex<()> = Mutex::new(());
static LIVE_BUSY_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_EXPIRE_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_NARROW_SLOTS_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_MONITOR_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_CW_ID_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_NARROW_ONLY_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_ACM_MODE_SEQ: AtomicU64 = AtomicU64::new(0);
static LIVE_BUSY_ML_MODE_SEQ: AtomicU64 = AtomicU64::new(0);

/// fix11: write only the edited fields into the profile file as it is on disk (blocking file I/O; call it from
/// a worker thread, never with the state mutex held).
fn persist_settings_fields(
    profile: Option<&str>,
    portable_dir: Option<&std::path::Path>,
    fallback: &ClientConfig,
    edit: &dyn Fn(&mut ClientConfig),
) -> Result<PathBuf, std::io::Error> {
    let path = ClientConfig::config_path_for_location(profile, portable_dir);
    let mut to_save = if path.exists() {
        ClientConfig::load_from_location(profile, portable_dir)
    } else {
        fallback.clone()
    };
    edit(&mut to_save);
    to_save.save_to_location(profile, portable_dir)
}

/// Extract a 4- or 6-character Maidenhead grid locator (e.g. `CN85` or `CN85kb`) from a QSO/CQ
/// datagram payload so `Heard Stations` displays grids even before a micro-beacon arrives.
fn extract_maidenhead_grid(text: &str) -> Option<String> {
    for raw in text.split_whitespace().rev() {
        let tok = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        if tok.len() != 4 && tok.len() != 6 {
            continue;
        }
        let b = tok.as_bytes();
        let f0 = b[0].to_ascii_uppercase();
        let f1 = b[1].to_ascii_uppercase();
        if !(b'A'..=b'R').contains(&f0) || !(b'A'..=b'R').contains(&f1) {
            continue;
        }
        if !b[2].is_ascii_digit() || !b[3].is_ascii_digit() {
            continue;
        }
        // Explicitly exclude common QSO shorthand that happens to match `[A-R]{2}[0-9]{2}`.
        if tok.eq_ignore_ascii_case("RR73") {
            continue;
        }
        if tok.len() == 6 {
            let s4 = b[4].to_ascii_lowercase();
            let s5 = b[5].to_ascii_lowercase();
            if !(b'a'..=b'x').contains(&s4) || !(b'a'..=b'x').contains(&s5) {
                continue;
            }
            return Some(format!(
                "{}{}{}{}{}{}",
                f0 as char, f1 as char, b[2] as char, b[3] as char, s4 as char, s5 as char
            ));
        }
        return Some(format!(
            "{}{}{}{}",
            f0 as char, f1 as char, b[2] as char, b[3] as char
        ));
    }
    None
}

/// Flush all queued `pending_auto_logs` to disk outside the `AppState` mutex using a two-phase
/// `flushing_auto_logs` + `tombstoned_auto_logs` protocol so `undo_last_auto_qso` can never race
/// with an in-flight async ADIF append.
pub(crate) fn flush_pending_auto_logs_with<F>(state: &Mutex<AppState>, mut writer: F)
where
    F: FnMut(&Path, &QsoLogEntry) -> Result<(), std::io::Error>,
{
    let (auto_logs, adif_path) = {
        let Ok(mut s) = state.lock() else {
            return;
        };
        let logs = std::mem::take(&mut s.pending_auto_logs);
        if logs.is_empty() {
            return;
        }
        s.flushing_auto_logs.extend(logs.iter().cloned());
        (logs, s.config.adif_log_path.clone())
    };
    for entry in auto_logs {
        // Phase 1: if Undo tombstoned this entry before the write started, skip disk write cleanly.
        let skipped = {
            let Ok(mut s) = state.lock() else {
                return;
            };
            if let Some(tpos) = s.tombstoned_auto_logs.iter().position(|e| e == &entry) {
                s.tombstoned_auto_logs.remove(tpos);
                if let Some(fpos) = s.flushing_auto_logs.iter().position(|e| e == &entry) {
                    s.flushing_auto_logs.remove(fpos);
                }
                true
            } else {
                false
            }
        };
        if skipped {
            continue;
        }

        let write_res = if adif_path.is_empty() {
            Ok(())
        } else {
            writer(Path::new(&adif_path), &entry)
        };

        // Phase 2: remove from `flushing_auto_logs` and check if Undo tombstoned it during write.
        let was_tombstoned_during_write = {
            let Ok(mut s) = state.lock() else {
                return;
            };
            if let Some(fpos) = s.flushing_auto_logs.iter().position(|e| e == &entry) {
                s.flushing_auto_logs.remove(fpos);
            }
            if let Err(ref e) = write_res {
                s.set_last_notice(format!("Auto-log ADIF write error: {e}"));
            }
            if let Some(tpos) = s.tombstoned_auto_logs.iter().position(|e| e == &entry) {
                s.tombstoned_auto_logs.remove(tpos);
                true
            } else {
                false
            }
        };
        if was_tombstoned_during_write && write_res.is_ok() && !adif_path.is_empty() {
            if let Err(e) = crate::adif::remove_adif_record(Path::new(&adif_path), &entry) {
                if let Ok(mut s) = state.lock() {
                    s.set_last_notice(format!("Auto-log ADIF undo cleanup error: {e}"));
                }
            }
        }
    }
}

#[cfg(test)]
mod wake_pacer_tests {
    use super::*;

    #[test]
    fn coalesces_back_to_back_telemetry_frames() {
        let mut p = TelemetryWakePacer::new();
        let t0 = Instant::now();
        assert!(p.should_wake(t0, 60, false, false));
        // Back-to-back AudioMeter right after FftRow should coalesce into the same frame.
        assert!(!p.should_wake(t0 + Duration::from_millis(1), 60, false, false));
        // Urgent constellation/tag frame wakes immediately.
        assert!(p.should_wake(t0 + Duration::from_millis(2), 60, false, true));
        // Next frame due after ~15 ms at 60 Hz.
        assert!(!p.should_wake(t0 + Duration::from_millis(10), 60, false, false));
        assert!(p.should_wake(t0 + Duration::from_millis(18), 60, false, false));
    }

    #[test]
    fn caps_software_renderer_wake_rate() {
        let mut p = TelemetryWakePacer::new();
        let t0 = Instant::now();
        assert!(p.should_wake(t0, 60, true, false));
        // Even if configured for 60 Hz, software renderer caps wakes at 10 Hz (~90 ms).
        assert!(!p.should_wake(t0 + Duration::from_millis(45), 60, true, false));
        assert!(p.should_wake(t0 + Duration::from_millis(95), 60, true, false));
    }

    #[test]
    fn maidenhead_extraction_and_beacon_rx_grid_and_mode_formatting() {
        assert_eq!(extract_maidenhead_grid("CQ POTA DE NT7S-2 CN85"), Some("CN85".into()));
        assert_eq!(extract_maidenhead_grid("NT7S-1 DE NT7S-2 +14 cn85KB"), Some("CN85kb".into()));
        assert_eq!(extract_maidenhead_grid("NT7S-1 DE NT7S-2 RR73"), None);
        assert_eq!(extract_maidenhead_grid("HELLO WORLD"), None);

        let mut st = AppState::new(ClientConfig::default(), None);
        // Narrow G0 beacon with WIDE station capability populates 6-char grid and clearly distinguishes
        // the beacon's own 500 Hz mode from the station's `caps: WIDE` flag.
        st.apply_event(ServerEvent::BeaconRx {
            src: "NT7S-2".into(),
            grid: "CN85kb".into(),
            pwr_dbm: Some(40),
            caps: ohf_proto::beacon_caps::WIDE,
            caps_names: vec!["WIDE".into()],
            beacon_seq: 2,
            gear: "G0".into(),
            snr_db: Some(23.7),
            evm_db: Some(-14.2),
            carrier_hz: Some(600.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
        });
        let h = st.heard.get("NT7S-2").expect("heard entry from beacon");
        assert_eq!(h.grid, "CN85kb");
        let bcn_item = st.qso_feed.back().expect("beacon feed item");
        assert_eq!(bcn_item.text, "Beacon (500 Hz) CN85kb 40 dBm · caps: WIDE");

        // Subsequent 4-char QSO datagram from same square must not downgrade the 6-char grid.
        st.apply_event(ServerEvent::DgramRx {
            src: "NT7S-2".into(),
            dst: "CQ".into(),
            addressed_to_us: false,
            stream_id: StreamId::Qso as u8,
            seq: 100,
            gear: "N2".into(),
            snr_db: Some(25.0),
            evm_db: Some(-14.5),
            cfo_hz: Some(-10.6),
            carrier_hz: Some(600.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
            data_b64: B64.encode(b"CQ POTA DE NT7S-2 CN85"),
        });
        assert_eq!(st.heard.get("NT7S-2").unwrap().grid, "CN85kb");

        // A station heard ONLY via QSO datagram still gets its 4-char grid populated.
        st.apply_event(ServerEvent::DgramRx {
            src: "W7AW-1".into(),
            dst: "CQ".into(),
            addressed_to_us: false,
            stream_id: StreamId::Qso as u8,
            seq: 101,
            gear: "G2".into(),
            snr_db: Some(15.0),
            evm_db: Some(-13.0),
            cfo_hz: Some(0.0),
            carrier_hz: Some(1500.0),
            rf_freq_hz: Some(14_115_000.0),
            delay_spread_ms: Some(0.0),
            coherence: Some(1.0),
            data_b64: B64.encode(b"CQ POTA DE W7AW-1 CN87"),
        });
        assert_eq!(st.heard.get("W7AW-1").unwrap().grid, "CN87");
    }
}

#[cfg(test)]
mod rapid_qso_gear_tests {
    use super::*;

    #[test]
    fn narrow_session_or_off_center_slot_uses_rugged_n1_for_gui_and_tui() {
        let c = ohf_proto::USB_CARRIER_HZ;
        assert_eq!(rapid_qso_gear(false, c, "G2"), "G2");
        assert_eq!(rapid_qso_gear(false, c + 39.0, "G3"), "G3");
        assert_eq!(rapid_qso_gear(true, c, "G2"), NARROW_QSO_GEAR);
        for slot in ohf_proto::DEFAULT_NARROW_SLOTS_HZ {
            assert_eq!(rapid_qso_gear(false, slot, "G2"), "N1", "slot {slot} Hz must use N1");
            assert_eq!(rapid_qso_gear(true, slot, "G4"), "N1");
        }
    }

    #[test]
    fn band_change_queues_saved_tx_gain_push() {
        let mut cfg = ClientConfig {
            tx_gain: 0.40,
            ..Default::default()
        };
        cfg.set_tx_gain_for_band(Some("10m"), 0.10);
        cfg.set_tx_gain_for_band(Some("17m"), 0.05);
        let mut st = AppState::new(cfg, None);

        let mut ls: LinkStatus = serde_json::from_value(serde_json::json!({
            "callsign": "NT7S",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "last_disconnect_reason": null,
            "tx_gear": "G2",
            "tx_bps": 1800,
            "narrow_only": false,
            "narrow_locked": false,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 21_165_000.0,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "no_reports", "reports": 0 },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 0,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 0,
            "frames_rx": 0,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0,
            "tx_gain": 0.40
        }))
        .unwrap();
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), None);

        ls.dial_freq_hz = Some(28_110_000.0); // 10m -> saved 0.10
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), Some(("10m".into(), 0.10)));
        assert_eq!(st.config.tx_gain, 0.10);

        // Staying on 10m does not re-queue a push.
        ls.tx_gain = Some(0.10);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.pending_band_tx_gain.take(), None);

        ls.dial_freq_hz = Some(18_095_000.0); // 17m -> saved 0.05
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls)));
        assert_eq!(st.pending_band_tx_gain.take(), Some(("17m".into(), 0.05)));
        assert_eq!(st.config.tx_gain, 0.05);
    }

    #[test]
    fn qsy_defers_active_auto_cq_past_settle_window() {
        let ctrl = AppController::new(ClientConfig::default(), Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.auto_cq.active = true;
            st.auto_cq.next_tx_at = Some(Instant::now());
        }
        let before = Instant::now();
        ctrl.defer_auto_cq_for_qsy(Duration::from_millis(2500));
        let next = ctrl
            .state
            .lock()
            .unwrap()
            .auto_cq
            .next_tx_at
            .expect("next_tx_at set");
        assert!(
            next.saturating_duration_since(before) >= Duration::from_millis(2000),
            "QSY must hold Auto-CQ TX past the settle window"
        );
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn concurrent_start_or_connect_spawns_only_one_daemon() {
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Barrier;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral test port");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        let srv_thread = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut held = Vec::new();
            while !stop_srv_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => held.push(stream),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        let cfg = ClientConfig {
            daemon_mode: DaemonMode::ManagedLocal,
            ..Default::default()
        };
        let ctrl = Arc::new(AppController::new(cfg, Arc::new(|| {})));
        let spawns = Arc::new(AtomicUsize::new(0));
        let busy_observed = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(4));

        let mut handles = Vec::new();
        for _ in 0..4 {
            let c = Arc::clone(&ctrl);
            let sp = Arc::clone(&spawns);
            let bo = Arc::clone(&busy_observed);
            let bar = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                bar.wait();
                c.start_or_connect_with_spawner(|_cfg, _logs, _wake| {
                    sp.fetch_add(1, Ordering::SeqCst);
                    if c.is_lifecycle_busy() {
                        bo.store(true, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(150));
                    Ok((None, "127.0.0.1".to_owned(), port, 0))
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            spawns.load(Ordering::SeqCst),
            1,
            "concurrent start_or_connect calls must spawn only one daemon"
        );
        assert!(
            busy_observed.load(Ordering::SeqCst),
            "lifecycle_busy must be true while starting"
        );
        assert!(
            !ctrl.is_lifecycle_busy(),
            "lifecycle_busy must clear after start completes"
        );
        assert!(
            !ctrl.state.lock().unwrap().lifecycle_busy,
            "AppState::lifecycle_busy must clear after start completes"
        );

        ctrl.stop_or_disconnect();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = srv_thread.join();
    }

    fn make_test_link_status(narrow_only: bool, narrow_locked: bool) -> LinkStatus {
        serde_json::from_value(serde_json::json!({
            "callsign": "NT7S",
            "state": "IDLE",
            "peer": null,
            "session_id": 0,
            "last_disconnect_reason": null,
            "tx_gear": "G2",
            "tx_bps": 1800,
            "narrow_only": narrow_only,
            "narrow_locked": narrow_locked,
            "unattended": false,
            "regulatory_blocks": 0,
            "channel_busy": false,
            "ignore_busy": false,
            "session_carrier_hz": 1500.0,
            "narrow_slots_hz": [],
            "monitor_dgrams": false,
            "dial_freq_hz": 14_105_000.0,
            "rx_snr_db": null,
            "rx_evm_db": null,
            "tx_check": { "state": "no_reports", "reports": 0 },
            "rx_cfo_hz": 0.0,
            "hum_freq_hz": 0.0,
            "delay_spread_ms": 0.0,
            "doppler_coherence": 1.0,
            "tx_queue_bytes": 0,
            "pending_dgrams": 0,
            "pending_beacons": 0,
            "heard_count": 0,
            "in_flight_seq": null,
            "in_flight_rv": null,
            "frames_tx": 0,
            "frames_rx": 0,
            "harq_repairs_tx": 0,
            "harq_repairs_rx": 0,
            "bytes_tx_app": 0,
            "bytes_rx_app": 0,
            "bytes_tx_wire": 0
        }))
        .unwrap()
    }

    #[test]
    fn run_band_advisor_uses_narrow_locked_not_session_narrow_only() {
        let cfg = ClientConfig {
            grid: "CN85kc".into(),
            bandplan_profile_id: "us-fcc".into(),
            ..Default::default()
        };
        let ctrl = AppController::new(cfg, Arc::new(|| {}));
        {
            let mut st = ctrl.state.lock().unwrap();
            // Session is currently in 500 Hz Narrow (e.g., sitting on 30m), NOT narrow_locked.
            st.link_status = Some(make_test_link_status(true, false));
            // Strong live target spot on 20m guarantees Wide recommendation regardless of UTC hour.
            st.heard.insert(
                "W5TEST".into(),
                HeardEntry {
                    callsign: "W5TEST".into(),
                    last_seen: Utc::now(),
                    snr_db: 18.0,
                    evm_db: -18.0,
                    carrier_hz: 1500.0,
                    rf_freq_hz: Some(14_105_000.0),
                    gear: "G4".into(),
                    grid: "EM12ab".into(),
                    caps: vec![],
                    last_kind: "DATA".into(),
                    rx_count: 1,
                },
            );
        }
        let rep = ctrl.run_band_advisor("EM12").expect("advisor report");
        let b20 = rep.bands.iter().find(|b| b.band == "20m").expect("20m");
        assert_eq!(
            b20.calling_mode,
            CallingMode::Wide,
            "session narrow_only=true without narrow_locked must not force 20m to Narrow"
        );

        // When narrow_locked=true, every band MUST stay Narrow.
        ctrl.state.lock().unwrap().link_status = Some(make_test_link_status(true, true));
        let rep_locked = ctrl.run_band_advisor("EM12").expect("advisor locked report");
        assert!(!rep_locked.bands.is_empty());
        assert!(
            rep_locked
                .bands
                .iter()
                .all(|b| b.calling_mode == CallingMode::Narrow),
            "narrow_locked=true must force every band to Narrow"
        );
    }

    #[test]
    fn select_calling_preset_refuses_without_changing_narrow_mode_while_tx_active() {
        use std::io::Read;
        use std::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral test port");
        let port = listener.local_addr().unwrap().port();
        let stop_srv = Arc::new(AtomicBool::new(false));
        let stop_srv_c = Arc::clone(&stop_srv);
        let received = Arc::new(Mutex::new(String::new()));
        let received_c = Arc::clone(&received);
        let srv_thread = thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let mut clients = Vec::new();
            let mut buf = [0u8; 4096];
            while !stop_srv_c.load(Ordering::Relaxed) {
                if let Ok((stream, _)) = listener.accept() {
                    let _ = stream.set_nonblocking(true);
                    clients.push(stream);
                }
                for c in &mut clients {
                    if let Ok(n) = c.read(&mut buf) {
                        if n > 0 {
                            received_c
                                .lock()
                                .unwrap()
                                .push_str(&String::from_utf8_lossy(&buf[..n]));
                        }
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
        });

        let cfg = ClientConfig {
            daemon_mode: DaemonMode::ManagedLocal,
            auto_narrow_on_preset: true,
            ..Default::default()
        };
        let ctrl = AppController::new(cfg, Arc::new(|| {}));
        ctrl.start_or_connect_with_spawner(|_cfg, _logs, _wake| {
            Ok((None, "127.0.0.1".to_owned(), port, 0))
        });
        {
            let mut st = ctrl.state.lock().unwrap();
            st.link_status = Some(make_test_link_status(false, false));
            st.waterfall.state_flags = state_flags::PTT;
        }

        ctrl.select_calling_preset(10_142_000.0, CallingMode::Narrow);
        thread::sleep(Duration::from_millis(120));

        {
            let st = ctrl.state.lock().unwrap();
            assert!(
                !st.link_status.as_ref().unwrap().narrow_only,
                "narrow_only must not toggle during active PTT"
            );
            assert!(
                st.last_notice
                    .as_deref()
                    .is_some_and(|n| n.contains("Cannot QSY while transmitting")),
                "expected TX-active QSY refusal notice, got {:?}",
                st.last_notice
            );
        }
        let wire = received.lock().unwrap().clone();
        assert!(
            !wire.contains("SET_NARROW_ONLY") && !wire.contains("SET_FREQ"),
            "must not send SET_NARROW_ONLY or SET_FREQ while PTT is active, got: {wire}"
        );

        ctrl.stop_or_disconnect();
        stop_srv.store(true, Ordering::SeqCst);
        let _ = srv_thread.join();
    }

    #[test]
    fn portable_mode_live_settings_and_direct_saves_write_only_to_portable_dir_issue_111() {
        let dir = std::env::temp_dir().join(format!(
            "ohf_state_portable_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ClientConfig::default_for_portable_dir(&dir);
        cfg.set_winlink_ctrl_port(8340).unwrap();
        cfg.save_to_location(None, Some(&dir)).unwrap();

        let ctrl = AppController::with_config_location(
            cfg,
            None,
            Some(dir.clone()),
            Arc::new(|| {}),
        );
        // Direct save (set_waterfall_fps) + background persist_settings_fields (set_busy_settings_live)
        // must both persist into `<dir>/client.toml`.
        ctrl.set_waterfall_fps(45);
        ctrl.set_busy_settings_live("low".to_owned(), 2.5);
        // Wait for the background live-settings save thread to finish.
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let reloaded = ClientConfig::load_from_location(None, Some(&dir));
            if reloaded.waterfall_fps == 45
                && reloaded.busy_sensitivity == "low"
                && (reloaded.busy_threshold_offset_db - 2.5).abs() < 1e-3
            {
                assert_eq!(
                    (reloaded.winlink_ctrl_port, reloaded.winlink_data_port),
                    (8340, 8341)
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for portable live-settings persistence: {reloaded:?}"
            );
            thread::sleep(Duration::from_millis(20));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn queued_outgoing_files_advance_in_fifo_order_issue_133() {
        let mut st = AppState::new(ClientConfig::default(), None);
        st.transfers.push(FileTransferItem {
            id: 1,
            dir: TransferDir::Outgoing,
            name: "one.txt".into(),
            peer: "W2BBB".into(),
            size: 6000,
            bytes_done: 0,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: false,
            error: None,
            started_utc: Utc::now(),
            completed_utc: None,
        });
        st.transfers.push(FileTransferItem {
            id: 2,
            dir: TransferDir::Outgoing,
            name: "two.txt".into(),
            peer: "W2BBB".into(),
            size: 400,
            bytes_done: 0,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: false,
            error: None,
            started_utc: Utc::now(),
            completed_utc: None,
        });

        let mut ls = make_test_link_status(false, false);
        ls.state = "CONNECTED".into();
        // Mid-way through file 1 (3000 acked, 3000 + 400 unacked): must advance file 1, NOT file 2!
        ls.stream_tx_acked.insert("2".into(), 3000);
        ls.stream_tx_unacked.insert("2".into(), 3400);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.transfers[0].bytes_done, 3000);
        assert!(!st.transfers[0].done);
        assert_eq!(st.transfers[1].bytes_done, 0);
        assert!(!st.transfers[1].done);

        // File 1 finishes (6000 acked, 400 remaining for queued file 2): file 1 completes, file 2 still pending.
        ls.stream_tx_acked.insert("2".into(), 6000);
        ls.stream_tx_unacked.insert("2".into(), 400);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls.clone())));
        assert_eq!(st.transfers[0].bytes_done, 6000);
        assert!(st.transfers[0].done);
        assert!(!st.transfers[1].done);

        // File 2 promotes and finishes (400 acked, 0 unacked): file 2 completes.
        ls.stream_tx_acked.insert("2".into(), 400);
        ls.stream_tx_unacked.insert("2".into(), 0);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls)));
        assert_eq!(st.transfers[1].bytes_done, 400);
        assert!(st.transfers[1].done);
    }

    #[test]
    fn outgoing_file_progress_handles_disconnect_stale_acked_and_fast_1burst_promotion_issue_133() {
        // 1. Link disconnect (IDLE, acked=0, unacked=0) must mark partial file FAILED, never 100% done!
        let mut st = AppState::new(ClientConfig::default(), None);
        st.transfers.push(FileTransferItem {
            id: 1,
            dir: TransferDir::Outgoing,
            name: "partial.bin".into(),
            peer: "W2BBB".into(),
            size: 6000,
            bytes_done: 3000,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: false,
            error: None,
            started_utc: Utc::now(),
            completed_utc: None,
        });
        let mut idle_ls = make_test_link_status(false, false);
        idle_ls.state = "IDLE".into();
        idle_ls.stream_tx_acked.insert("2".into(), 0);
        idle_ls.stream_tx_unacked.insert("2".into(), 0);
        st.apply_event(ServerEvent::LinkStatus(Box::new(idle_ls)));
        assert!(!st.transfers[0].done, "IDLE LinkStatus must never falsely mark partial file done");
        st.apply_event(ServerEvent::State {
            state: "IDLE".into(),
            peer: None,
        });
        assert!(st.transfers[0].done);
        assert!(st.transfers[0].error.is_some(), "disconnect must mark unfinished file as errored");

        // 2. Stale (acked=6000, unacked=0) from prior file must NOT complete newly queued File 2
        //    while its StreamData RPC is still unsubmitted (`stream2_unsubmitted_bytes == 400`).
        let mut st2 = AppState::new(ClientConfig::default(), None);
        st2.transfers.push(FileTransferItem {
            id: 2,
            dir: TransferDir::Outgoing,
            name: "two.bin".into(),
            peer: "W2BBB".into(),
            size: 400,
            bytes_done: 0,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: false,
            error: None,
            started_utc: Utc::now(),
            completed_utc: None,
        });
        st2.stream2_unsubmitted_bytes = 400;
        let mut stale_ls = make_test_link_status(false, false);
        stale_ls.state = "CONNECTED".into();
        stale_ls.stream_tx_acked.insert("2".into(), 6000);
        stale_ls.stream_tx_unacked.insert("2".into(), 0);
        st2.apply_event(ServerEvent::LinkStatus(Box::new(stale_ls)));
        assert!(!st2.transfers[0].done, "unsubmitted File 2 must not complete on stale acked");
        assert_eq!(st2.transfers[0].bytes_done, 0);

        // 3. Fast 1-burst File 1 (500 B, bytes_done==0) finishes AND promotes File 2 (300 B)
        //    before LinkStatus fires (acked=0, unacked=300): File 1 completes cleanly, no deadlock!
        let mut st3 = AppState::new(ClientConfig::default(), None);
        for (id, sz) in [(1, 500u64), (2, 300u64)] {
            st3.transfers.push(FileTransferItem {
                id,
                dir: TransferDir::Outgoing,
                name: format!("f{id}.bin"),
                peer: "W2BBB".into(),
                size: sz,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
        }
        let mut race_ls = make_test_link_status(false, false);
        race_ls.state = "CONNECTED".into();
        race_ls.stream_tx_acked.insert("2".into(), 0);
        race_ls.stream_tx_unacked.insert("2".into(), 300);
        st3.apply_event(ServerEvent::LinkStatus(Box::new(race_ls.clone())));
        assert!(st3.transfers[0].done && st3.transfers[0].bytes_done == 500);
        assert!(!st3.transfers[1].done && st3.transfers[1].bytes_done == 0);
        // File 2 finishes:
        race_ls.stream_tx_acked.insert("2".into(), 300);
        race_ls.stream_tx_unacked.insert("2".into(), 0);
        st3.apply_event(ServerEvent::LinkStatus(Box::new(race_ls)));
        assert!(st3.transfers[1].done && st3.transfers[1].bytes_done == 300);
    }

    #[test]
    fn canceled_or_disconnected_file_job_cannot_send_on_same_socket_epoch_issue_136() {
        // 1. TX StreamAbort bumps stream2_gen (same conn_epoch): held job MUST NOT send or debit new file.
        let st = Arc::new(Mutex::new(AppState::new(ClientConfig::default(), None)));
        let (ep1, gen1) = {
            let mut s = st.lock().unwrap();
            s.transfers.push(FileTransferItem {
                id: 1,
                dir: TransferDir::Outgoing,
                name: "aborted.bin".into(),
                peer: "PEER1".into(),
                size: 500,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 500;
            (s.conn_epoch, s.stream2_gen)
        };
        {
            let mut s = st.lock().unwrap();
            s.apply_event(ServerEvent::StreamAbort {
                stream_id: 2,
                side: "tx".into(),
                by: "local".into(),
            });
            assert!(s.transfers[0].done && s.transfers[0].error.is_some());
            assert_eq!(s.conn_epoch, ep1, "TX abort does not change socket conn_epoch");
            assert_ne!(s.stream2_gen, gen1, "TX abort must bump stream2_gen");
            // Queue a brand-new file after the abort:
            s.transfers.push(FileTransferItem {
                id: 2,
                dir: TransferDir::Outgoing,
                name: "fresh.bin".into(),
                peer: "PEER1".into(),
                size: 300,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 300;
        }
        let mut rpc_called = false;
        execute_stream2_job_with(
            &st,
            Stream2RpcJob::SendFile {
                conn_epoch: ep1,
                stream2_gen: gen1,
                transfer_id: 1,
                wire_len: 500,
                stream_bytes: vec![b'A'; 500],
                conn: None,
            },
            |_| {
                rpc_called = true;
                Ok(Some(1))
            },
        );
        assert!(!rpc_called, "aborted file job must not invoke StreamData RPC");
        assert_eq!(
            st.lock().unwrap().stream2_unsubmitted_bytes,
            300,
            "aborted file job must not debit fresh file's unsubmitted bytes"
        );

        // 2. Radio disconnect (STATE->IDLE) + reconnect to PEER2 on the SAME socket (same conn_epoch):
        //    held job from PEER1 MUST NOT submit old bytes to PEER2 or debit PEER2's new file!
        let (ep2, gen2) = {
            let s = st.lock().unwrap();
            (s.conn_epoch, s.stream2_gen)
        };
        {
            let mut s = st.lock().unwrap();
            s.apply_event(ServerEvent::State {
                state: "IDLE".into(),
                peer: None,
            });
            s.apply_event(ServerEvent::State {
                state: "CONNECTING".into(),
                peer: Some("PEER2".into()),
            });
            s.apply_event(ServerEvent::State {
                state: "CONNECTED".into(),
                peer: Some("PEER2".into()),
            });
            assert!(s.transfers[1].done && s.transfers[1].error.is_some());
            assert_eq!(s.conn_epoch, ep2, "radio disconnect keeps same socket conn_epoch");
            assert_ne!(s.stream2_gen, gen2, "radio disconnect must bump stream2_gen");
            s.transfers.push(FileTransferItem {
                id: 3,
                dir: TransferDir::Outgoing,
                name: "peer2.bin".into(),
                peer: "PEER2".into(),
                size: 250,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 250;
        }
        let mut rpc_called2 = false;
        execute_stream2_job_with(
            &st,
            Stream2RpcJob::SendFile {
                conn_epoch: ep2,
                stream2_gen: gen2,
                transfer_id: 2,
                wire_len: 300,
                stream_bytes: vec![b'B'; 300],
                conn: None,
            },
            |_| {
                rpc_called2 = true;
                Ok(Some(2))
            },
        );
        assert!(!rpc_called2, "disconnected session job must not send to next peer");
        assert_eq!(
            st.lock().unwrap().stream2_unsubmitted_bytes,
            250,
            "disconnected session job must not debit PEER2's unsubmitted bytes"
        );

        // 3. Valid job records daemon transfer_id and ServerEvent::StreamTxDone completes that exact card!
        let (ep3, gen3) = {
            let s = st.lock().unwrap();
            (s.conn_epoch, s.stream2_gen)
        };
        execute_stream2_job_with(
            &st,
            Stream2RpcJob::SendFile {
                conn_epoch: ep3,
                stream2_gen: gen3,
                transfer_id: 3,
                wire_len: 250,
                stream_bytes: vec![b'C'; 250],
                conn: None,
            },
            |_| Ok(Some(42)),
        );
        {
            let mut s = st.lock().unwrap();
            assert_eq!(s.stream2_unsubmitted_bytes, 0);
            assert!(!s.transfers[2].done);
            s.apply_event(ServerEvent::StreamTxDone {
                stream_id: 2,
                transfer_id: 42,
                bytes: 250,
            });
            assert!(s.transfers[2].done && s.transfers[2].bytes_done == 250);
        }
    }

    #[test]
    fn stream2_file_submissions_preserve_card_order_when_first_is_delayed_issue_136() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let received: Arc<Mutex<Vec<Vec<u8>>>> = Arc::new(Mutex::new(Vec::new()));
        let recv_c = Arc::clone(&received);
        let first_seen = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let first_seen_s = Arc::clone(&first_seen);
        let release_first = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let release_first_s = Arc::clone(&release_first);

        let srv = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut writer = stream.try_clone().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            for idx in 0..2 {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                assert!(n > 0);
                let val: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
                let raw = B64
                    .decode(val["data_b64"].as_str().unwrap())
                    .unwrap();
                recv_c.lock().unwrap().push(raw);
                if idx == 0 {
                    // Signal that A reached the daemon, then hold A's response until B is queued!
                    {
                        let mut seen = first_seen_s.0.lock().unwrap();
                        *seen = true;
                        first_seen_s.1.notify_all();
                    }
                    let mut rel = release_first_s.0.lock().unwrap();
                    while !*rel {
                        rel = release_first_s.1.wait(rel).unwrap();
                    }
                }
                writeln!(writer, r#"{{"ok":true,"cmd":"STREAM_DATA"}}"#).unwrap();
                writer.flush().unwrap();
            }
        });

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ctrl = AppController::new(ClientConfig::default(), wake);
        let conn = OhfConnection::connect(
            "127.0.0.1",
            port,
            0,
            10,
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            Arc::new(|_| {}),
        )
        .unwrap();
        *ctrl.conn.lock().unwrap() = Some(Arc::new(conn));
        {
            let mut st = ctrl.state.lock().unwrap();
            let mut ls = make_test_link_status(false, false);
            ls.state = "CONNECTED".into();
            ls.peer = Some("W2BBB".into());
            st.link_status = Some(ls);
        }

        // Queue file A, wait until A is blocked mid-RPC on the server, then queue file B.
        ctrl.send_file_bytes("first.bin", b"FIRST-PAYLOAD-AAA", None);
        {
            let mut seen = first_seen.0.lock().unwrap();
            while !*seen {
                seen = first_seen.1.wait(seen).unwrap();
            }
        }
        ctrl.send_file_bytes("second.bin", b"SECOND-PAYLOAD-BB", None);
        {
            let mut rel = release_first.0.lock().unwrap();
            *rel = true;
            release_first.1.notify_all();
        }
        srv.join().unwrap();

        // Wait briefly for worker post-RPC state updates to drain.
        let deadline = Instant::now() + Duration::from_secs(2);
        while ctrl.state.lock().unwrap().stream2_unsubmitted_bytes > 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }

        let got = received.lock().unwrap();
        assert_eq!(got.len(), 2);
        let (a_wire, _, _) = pack_file_bytes_payload("first.bin", b"FIRST-PAYLOAD-AAA").unwrap();
        let (b_wire, _, _) = pack_file_bytes_payload("second.bin", b"SECOND-PAYLOAD-BB").unwrap();
        assert_eq!(got[0], a_wire, "file A must reach daemon strictly before file B");
        assert_eq!(got[1], b_wire, "file B must follow file A");
        assert_eq!(ctrl.state.lock().unwrap().stream2_unsubmitted_bytes, 0);
    }

    #[test]
    fn modem_disconnect_retires_transfers_and_blocks_late_rpc_callback_issue_136() {
        let st = Arc::new(Mutex::new(AppState::new(ClientConfig::default(), None)));
        let (old_epoch, old_gen) = {
            let mut s = st.lock().unwrap();
            let ep = s.conn_epoch;
            let gen = s.stream2_gen;
            s.transfers.push(FileTransferItem {
                id: 1,
                dir: TransferDir::Outgoing,
                name: "old_out.bin".into(),
                peer: "PEER1".into(),
                size: 500,
                bytes_done: 100,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 500;
            s.transfers.push(FileTransferItem {
                id: 2,
                dir: TransferDir::Incoming,
                name: "old_in.bin".into(),
                peer: "PEER1".into(),
                size: 400,
                bytes_done: 50,
                sha256: String::new(),
                sha_ok: None,
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            (ep, gen)
        };

        // Control socket drops without an IDLE ServerEvent::State.
        {
            let mut s = st.lock().unwrap();
            s.on_modem_disconnected("modem disconnected", false);
            assert!(s.transfers[0].done && s.transfers[0].error.is_some());
            assert!(s.transfers[1].done && s.transfers[1].error.is_some());
            assert_eq!(s.stream2_unsubmitted_bytes, 0);
            assert!(s.conn_epoch > old_epoch);
            assert_ne!(s.stream2_gen, old_gen);

            // Reconnect to a different peer with empty Stream #2 counters and a new unsubmitted file.
            s.transfers.push(FileTransferItem {
                id: 3,
                dir: TransferDir::Outgoing,
                name: "new_peer.bin".into(),
                peer: "PEER2".into(),
                size: 300,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 300;
            let mut ls = make_test_link_status(false, false);
            ls.state = "CONNECTED".into();
            ls.peer = Some("PEER2".into());
            ls.stream_tx_acked.insert("2".into(), 0);
            ls.stream_tx_unacked.insert("2".into(), 0);
            s.apply_event(ServerEvent::LinkStatus(Box::new(ls)));
            // Old file stays failed; new unsubmitted file stays pending!
            assert!(s.transfers[0].error.is_some());
            assert!(!s.transfers[2].done);
        }

        // Late RPC callback carrying old_epoch/old_gen must be ignored (must not send or touch new session).
        let mut rpc_called = false;
        execute_stream2_job_with(
            &st,
            Stream2RpcJob::SendFile {
                conn_epoch: old_epoch,
                stream2_gen: old_gen,
                transfer_id: 1,
                wire_len: 500,
                stream_bytes: vec![b'X'; 500],
                conn: None,
            },
            |_| {
                rpc_called = true;
                Ok(None)
            },
        );
        assert!(!rpc_called, "stale conn_epoch job must not invoke RPC");
        assert_eq!(
            st.lock().unwrap().stream2_unsubmitted_bytes,
            300,
            "stale conn_epoch callback must not decrement new session's unsubmitted bytes"
        );
    }

    #[test]
    fn auto_cq_jitter_bounds_spread_and_refire_guard() {
        // 30 s interval jitters within [25.0 s, 35.0 s] and spreads across seeds so two Auto-CQ
        // stations never stay phase-locked.
        let mut saw_below = false;
        let mut saw_above = false;
        for seed in 0u64..64 {
            let d = auto_cq_jittered_interval(30, seed);
            assert!(
                d >= Duration::from_secs(25) && d <= Duration::from_secs(35),
                "30s interval jitter out of [25s, 35s]: {d:?}"
            );
            if d < Duration::from_secs(30) {
                saw_below = true;
            }
            if d > Duration::from_secs(30) {
                saw_above = true;
            }
        }
        assert!(saw_below && saw_above, "30s jitter must span both sides of base interval");

        // 15 s minimum interval never drops below the 15 s floor and spreads uniformly across [15s, 17.5s]
        // without piling up at the exact 15.000 s boundary.
        let mut exact_floor_hits = 0usize;
        for seed in 0u64..64 {
            let d = auto_cq_jittered_interval(15, seed);
            assert!(
                d >= Duration::from_secs(15) && d <= Duration::from_millis(17_500),
                "15s interval jitter out of [15s, 17.5s]: {d:?}"
            );
            if d == Duration::from_secs(15) {
                exact_floor_hits += 1;
            }
            let bd = auto_cq_busy_defer_delay(seed);
            assert!(
                bd >= Duration::from_millis(1_500) && bd <= Duration::from_millis(3_500),
                "busy defer jitter out of [1.5s, 3.5s]: {bd:?}"
            );
        }
        assert!(
            exact_floor_hits <= 2,
            "15s jitter must distribute uniformly instead of piling up at 15.000s (hits={exact_floor_hits})"
        );

        // Rapid restart within AUTO_CQ_MIN_REFIRE_GUARD defers first TX instead of double-firing.
        let tmp = std::env::temp_dir().join(format!(
            "ohf_app_autocq_test_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let ctrl = Arc::new(AppController::new(ClientConfig::default(), Arc::new(|| {})));
        {
            let mut st = ctrl.state.lock().unwrap();
            st.portable_dir = Some(tmp.clone());
            st.conn_state = ConnectionState::Connected {
                host: "127.0.0.1".into(),
                api_port: 7350,
                telemetry_port: 7351,
                managed: false,
            };
            st.last_auto_cq_tx_at = Some(Instant::now());
        }
        ctrl.start_auto_cq("CQ CQ DE NT7S".into(), 1, "G1".into(), 1500.0, 30, 5, true);
        let next = ctrl.state.lock().unwrap().auto_cq.next_tx_at.unwrap();
        let rem = next.saturating_duration_since(Instant::now());
        assert!(
            rem >= Duration::from_secs(3),
            "restarting Auto-CQ right after a CQ send must defer instead of double-firing: {rem:?}"
        );
        ctrl.stop_auto_cq("test done");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn file_transfer_age_and_timestamp_formatting() {
        use chrono::TimeZone;

        assert_eq!(format_compact_age_secs(i64::MIN), "0s");
        assert_eq!(format_compact_age_secs(-15), "0s");
        assert_eq!(format_compact_age_secs(0), "0s");
        assert_eq!(format_compact_age_secs(42), "42s");
        assert_eq!(format_compact_age_secs(59), "59s");
        assert_eq!(format_compact_age_secs(60), "1m");
        assert_eq!(format_compact_age_secs(240), "4m");
        assert_eq!(format_compact_age_secs(3_599), "59m");
        assert_eq!(format_compact_age_secs(3_600), "1h");
        assert_eq!(format_compact_age_secs(4_500), "1h 15m");
        assert_eq!(format_compact_age_secs(86_400), "1d");
        assert_eq!(format_compact_age_secs(97_200), "1d 3h");

        let now = Utc.with_ymd_and_hms(2026, 12, 27, 17, 32, 4).unwrap();

        // Completed RX transfer on the same UTC day
        let rx_done = FileTransferItem {
            id: 1,
            dir: TransferDir::Incoming,
            name: "wx.png".into(),
            peer: "AA7US".into(),
            size: 12_000,
            bytes_done: 12_000,
            sha256: String::new(),
            sha_ok: Some(true),
            path: Some("/tmp/wx.png".into()),
            done: true,
            error: None,
            started_utc: Utc.with_ymd_and_hms(2026, 12, 27, 17, 26, 46).unwrap(),
            completed_utc: Some(Utc.with_ymd_and_hms(2026, 12, 27, 17, 28, 4).unwrap()),
        };
        assert_eq!(
            rx_done.format_timestamp_and_age(now),
            "17:28:04 UTC · 4m ago"
        );
        let tip = rx_done.format_timestamp_tooltip(now);
        assert!(tip.contains("Received: 2026-12-27 17:28:04 UTC (4m ago)"), "{tip}");
        assert!(tip.contains("Local:"), "{tip}");
        assert!(tip.contains("Duration: 1m 18s"), "{tip}");
        assert!(tip.contains("From: AA7US"), "{tip}");

        // Completed RX transfer from a prior UTC day shows MM-DD HH:MM UTC (including across midnight)
        let rx_old = FileTransferItem {
            started_utc: Utc.with_ymd_and_hms(2026, 12, 26, 23, 44, 0).unwrap(),
            completed_utc: Some(Utc.with_ymd_and_hms(2026, 12, 26, 23, 45, 0).unwrap()),
            ..rx_done.clone()
        };
        assert_eq!(
            rx_old.format_timestamp_and_age(now),
            "12-26 23:45 UTC · 17h 47m ago"
        );
        let midnight_now = Utc.with_ymd_and_hms(2026, 12, 28, 0, 0, 5).unwrap();
        let rx_before_midnight = FileTransferItem {
            started_utc: Utc.with_ymd_and_hms(2026, 12, 27, 23, 59, 40).unwrap(),
            completed_utc: Some(Utc.with_ymd_and_hms(2026, 12, 27, 23, 59, 50).unwrap()),
            ..rx_done.clone()
        };
        assert_eq!(
            rx_before_midnight.format_timestamp_and_age(midnight_now),
            "12-27 23:59 UTC · 15s ago"
        );
        assert!(
            rx_before_midnight
                .format_timestamp_tooltip(midnight_now)
                .contains("Duration: 10s")
        );

        // Completed Outgoing transfer with >1h duration and empty peer
        let tx_long = FileTransferItem {
            id: 2,
            dir: TransferDir::Outgoing,
            name: "archive.bin".into(),
            peer: String::new(),
            size: 100_000,
            bytes_done: 100_000,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: true,
            error: None,
            started_utc: Utc.with_ymd_and_hms(2026, 12, 27, 16, 0, 0).unwrap(),
            completed_utc: Some(Utc.with_ymd_and_hms(2026, 12, 27, 17, 2, 5).unwrap()),
        };
        let tx_long_tip = tx_long.format_timestamp_tooltip(now);
        assert!(tx_long_tip.contains("Sent: 2026-12-27 17:02:05 UTC (29m ago)"), "{tx_long_tip}");
        assert!(tx_long_tip.contains("Duration: 1h 02m 05s"), "{tx_long_tip}");
        assert!(!tx_long_tip.contains("To:"), "{tx_long_tip}");

        // Negative duration (clock stepped backward between start and complete) omits Duration line
        let rx_skew = FileTransferItem {
            started_utc: Utc.with_ymd_and_hms(2026, 12, 27, 17, 30, 0).unwrap(),
            completed_utc: Some(Utc.with_ymd_and_hms(2026, 12, 27, 17, 29, 0).unwrap()),
            ..rx_done.clone()
        };
        assert!(!rx_skew.format_timestamp_tooltip(now).contains("Duration:"));

        // Active outgoing transfer displays start timestamp + live elapsed time
        let tx_active = FileTransferItem {
            id: 3,
            dir: TransferDir::Outgoing,
            name: "qsl.txt".into(),
            peer: "W7AW".into(),
            size: 4_000,
            bytes_done: 1_500,
            sha256: String::new(),
            sha_ok: None,
            path: None,
            done: false,
            error: None,
            started_utc: Utc.with_ymd_and_hms(2026, 12, 27, 17, 31, 22).unwrap(),
            completed_utc: None,
        };
        assert_eq!(
            tx_active.format_timestamp_and_age(now),
            "Started 17:31:22 UTC · 42s"
        );
        let tx_tip = tx_active.format_timestamp_tooltip(now);
        assert!(tx_tip.contains("Started: 2026-12-27 17:31:22 UTC (42s elapsed)"), "{tx_tip}");
        assert!(tx_tip.contains("To: W7AW"), "{tx_tip}");

        // Failed transfer tooltip uses "Ended:" verb and completed_utc fallback works if None
        let rx_err = FileTransferItem {
            done: true,
            error: Some("Aborted by peer".into()),
            completed_utc: None,
            ..rx_done
        };
        assert_eq!(
            rx_err.format_timestamp_and_age(now),
            "17:26:46 UTC · 5m ago"
        );
        let err_tip = rx_err.format_timestamp_tooltip(now);
        assert!(err_tip.contains("Ended: 2026-12-27 17:26:46 UTC"), "{err_tip}");
    }

    #[test]
    fn file_transfer_lifecycle_sets_started_and_completed_utc() {
        use chrono::TimeZone;

        let mut st = AppState::new(ClientConfig::default(), None);

        // 1. Incoming start -> complete
        let before = Utc::now();
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("chart.png".into()),
            size: Some(4096),
            bytes_rx: Some(0),
            pct: None,
            path: None,
            sha256: Some("abc".into()),
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        assert_eq!(st.transfers.len(), 1);
        assert!(st.transfers[0].started_utc >= before);
        assert!(st.transfers[0].completed_utc.is_none());

        st.apply_event(ServerEvent::FileRx {
            phase: "complete".into(),
            name: Some("chart.png".into()),
            size: Some(4096),
            bytes_rx: Some(4096),
            pct: Some(100.0),
            path: Some("/tmp/chart.png".into()),
            sha256: Some("abc".into()),
            sha_ok: Some(true),
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        assert!(st.transfers[0].done);
        let done_ts = st.transfers[0]
            .completed_utc
            .expect("completed incoming transfer must record completed_utc");
        assert!(done_ts >= st.transfers[0].started_utc);

        // Existing completed_utc must not be overwritten by later retire/disconnect
        let pinned_done = Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap();
        st.transfers[0].completed_utc = Some(pinned_done);

        // 2. Incoming error (even with error: None) and incoming aborted both set completed_utc
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("err.bin".into()),
            size: Some(1000),
            bytes_rx: Some(0),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        st.apply_event(ServerEvent::FileRx {
            phase: "error".into(),
            name: Some("err.bin".into()),
            size: Some(1000),
            bytes_rx: Some(200),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        assert!(st.transfers[1].done && st.transfers[1].completed_utc.is_some());
        assert!(st.transfers[1].error.is_some());

        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("abort_rx.bin".into()),
            size: Some(1000),
            bytes_rx: Some(0),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        st.apply_event(ServerEvent::FileRx {
            phase: "aborted".into(),
            name: Some("abort_rx.bin".into()),
            size: Some(1000),
            bytes_rx: Some(100),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: Some("Peer aborted".into()),
        });
        assert!(st.transfers[2].done && st.transfers[2].completed_utc.is_some());

        // 3. Incoming replaced by a new transfer sets completed_utc on the replaced item
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("first.bin".into()),
            size: Some(1000),
            bytes_rx: Some(0),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        st.apply_event(ServerEvent::FileRx {
            phase: "start".into(),
            name: Some("second.bin".into()),
            size: Some(1000),
            bytes_rx: Some(0),
            pct: None,
            path: None,
            sha256: None,
            sha_ok: None,
            snr_db: None,
            peer: Some("AA7US".into()),
            error: None,
        });
        assert!(st.transfers[3].done && st.transfers[3].completed_utc.is_some());
        assert!(!st.transfers[4].done && st.transfers[4].completed_utc.is_none());

        // 4. ServerEvent::State -> IDLE retires unfinished Outgoing transfers with completed_utc
        //    (leaving Incoming transfers active until FileRx or modem disconnect).
        st.transfers.push(FileTransferItem {
            id: 98,
            dir: TransferDir::Outgoing,
            name: "state_idle_out.bin".into(),
            peer: "AA7US".into(),
            size: 512,
            bytes_done: 100,
            sha256: String::new(),
            sha_ok: Some(true),
            path: None,
            done: false,
            error: None,
            started_utc: Utc::now(),
            completed_utc: None,
        });
        st.apply_event(ServerEvent::State {
            state: "IDLE".into(),
            peer: None,
        });
        assert!(!st.transfers[4].done && st.transfers[4].completed_utc.is_none());
        assert!(st.transfers[5].done && st.transfers[5].completed_utc.is_some());
        assert_eq!(st.transfers[0].completed_utc, Some(pinned_done));

        // 5. Outgoing StreamTxDone, LinkStatus FIFO ACK, and StreamAbort all set completed_utc
        for (id, name, sz) in [(99, "out_done.bin", 512), (100, "out_ls.bin", 300), (101, "out_abort.bin", 400)] {
            st.transfers.push(FileTransferItem {
                id,
                dir: TransferDir::Outgoing,
                name: name.into(),
                peer: "AA7US".into(),
                size: sz,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
        }
        st.stream2_daemon_tids.insert(7, 99);
        st.apply_event(ServerEvent::StreamTxDone {
            stream_id: StreamId::File as u8,
            transfer_id: 7,
            bytes: 512,
        });
        assert!(st.transfers[6].done && st.transfers[6].completed_utc.is_some());

        let mut ls = make_test_link_status(false, false);
        ls.state = "CONNECTED".into();
        ls.stream_tx_acked.insert("2".into(), 300);
        ls.stream_tx_unacked.insert("2".into(), 400);
        st.apply_event(ServerEvent::LinkStatus(Box::new(ls)));
        assert!(st.transfers[7].done && st.transfers[7].completed_utc.is_some());
        assert!(!st.transfers[8].done && st.transfers[8].completed_utc.is_none());

        st.apply_event(ServerEvent::StreamAbort {
            stream_id: StreamId::File as u8,
            side: "tx".into(),
            by: "local".into(),
        });
        assert!(st.transfers[8].done && st.transfers[8].completed_utc.is_some());

        // 6. execute_stream2_job_with RPC failure sets completed_utc
        let shared = Arc::new(Mutex::new(st));
        let (ep, gen) = {
            let mut s = shared.lock().unwrap();
            s.transfers.push(FileTransferItem {
                id: 102,
                dir: TransferDir::Outgoing,
                name: "rpc_fail.bin".into(),
                peer: "AA7US".into(),
                size: 200,
                bytes_done: 0,
                sha256: String::new(),
                sha_ok: Some(true),
                path: None,
                done: false,
                error: None,
                started_utc: Utc::now(),
                completed_utc: None,
            });
            s.stream2_unsubmitted_bytes = 200;
            (s.conn_epoch, s.stream2_gen)
        };
        execute_stream2_job_with(
            &shared,
            Stream2RpcJob::SendFile {
                conn_epoch: ep,
                stream2_gen: gen,
                transfer_id: 102,
                wire_len: 200,
                stream_bytes: vec![b'X'; 200],
                conn: None,
            },
            |_| Err("daemon rejected".into()),
        );
        {
            let s = shared.lock().unwrap();
            assert!(s.transfers[9].done && s.transfers[9].completed_utc.is_some());
            assert_eq!(s.transfers[9].error.as_deref(), Some("daemon rejected"));
        }

        // 7. on_modem_disconnected sets completed_utc on remaining incoming transfer without overwriting earlier completed_utc
        {
            let mut s = shared.lock().unwrap();
            s.on_modem_disconnected("disconnect", false);
            assert!(s.transfers[4].done && s.transfers[4].completed_utc.is_some());
            assert_eq!(s.transfers[0].completed_utc, Some(pinned_done));
        }
    }

    #[test]
    fn format_ohfd_payload_summary_covers_all_v1_schemas_including_reserved_control() {
        assert_eq!(
            format_ohfd_payload_summary(
                7,
                &serde_json::json!({"kind": "control_reserved", "sub_id": 4, "bits35_hex": "0x1"})
            ),
            "CTRL 7.4 RSVD"
        );
        assert_eq!(
            format_ohfd_payload_summary(
                5,
                &serde_json::json!({"kind": "self_spot", "freq_hz": 14_062_300, "mode": "CW", "activity": "JP-0123"})
            ),
            "SPOT 14.0623MHz CW JP-0123"
        );
        assert_eq!(
            format_ohfd_payload_summary(
                7,
                &serde_json::json!({"kind": "page_ack", "sub_id": 0, "target_call": "NT7S", "reason_label": "SPOT_OK"})
            ),
            "PAGE NT7S SPOT_OK"
        );
    }
}
