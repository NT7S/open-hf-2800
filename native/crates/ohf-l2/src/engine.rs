//! Half-duplex Layer 2 ARQ / IR-HARQ / ACM / Multiplexed Stream Engine (`OpenHFLinkEngine`).
//!
//! Direct port of `modem/open_hf_l2/link_engine.py` (`v0.4.0-beta.9` parity), including:
//! - 1-RTT session setup (`CONNECT` <-> `CONN_ACK`), `CONN_BUSY` & silent-peer liveness probe
//! - Type-II IR-HARQ (`RV0 -> RV1 -> RV2 -> RV3`) and selective multi-subframe `DATA_BURST`
//! - Closed-loop ACM (`G0..G7` wide / `G0, N1..N3` 500 Hz narrow) with exact-offset downshift re-chunking
//! - Strict priority multiplexing (`URGENT` Stream #1 chat preempts bulk files)
//! - Resumable streams (`STREAM_RESUME`), `zstd`/`zlib` compression negotiation, connectionless `DGRAM`s
//! - Operator TX Hold, held-TX auto-expiry, stale-context QSY drop, `ABORT`, and `CALIBRATE_TX`
//! - Mandatory 47 CFR § 97.119 Station ID (audio CW ID + `ID_FRAME`) and Part 97 policy enforcement

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::f64::consts::PI;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use ciborium::Value as CborValue;
use ohf_phy::{
    cw_callsign_text, generate_cw_audio, CwAudioParams, HarqPhyModem, HarqRxResult, ShortSack,
    CW_ID_DEFAULT_TONE_HZ, CW_ID_DEFAULT_WPM,
};
use ohf_proto::{
    default_profile, validate_profile, BandplanProfile, GearId, LinkStatus, StreamId,
    TxHistoryItem, TxQueueItem, AUDIO_FS_HZ, USB_CARRIER_HZ,
};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;

use crate::acm::{
    recommend_narrow_gear_for_channel, recommend_narrow_gear_for_channel_ext, AcmController,
};
use crate::ml_acm::{
    ml_recommend_gear_ext, AcmMode, MlAcmDecision, RxChannelTracker, ML_ACM_MODEL_VERSION,
};
use crate::backend::{L2RigBackend, RxBurstPacket};
use crate::bulletin::{
    unpack_bulletin_op, BulletinEvent, BulletinManager, BulletinOp, TxBulletin,
    DEFAULT_BULLETIN_BLOCK_NARROW, DEFAULT_BULLETIN_BLOCK_WIDE,
};
use crate::callsign::{CallsignAddress, CallsignError, StationIdTracker};
use crate::cbor::{
    cbor_as_bool, cbor_as_f64, cbor_as_i64, cbor_as_str, cbor_kv, cbor_loads, compress_payload,
    decompress_payload, supported_comp_names, COMP_NONE,
};
use crate::clock::{Clock, MonoTime, WallClock};
use crate::frames::{
    pack_l2_frame, unpack_l2_frame, unpack_partial_data_burst, FrameFlags, FrameType, L2Frame,
    SubFrame, MAX_BURST_SUBFRAMES,
};
use crate::mac::{
    nav_reservation_for_overheard, normalize_talkgroup, pack_relay_envelope, unpack_relay_envelope,
    RelayEnvelope, SharedChannelMac, RELAY_BACKOFF_MIN_SEC, RELAY_BACKOFF_SPAN_SEC,
    RELAY_DEDUP_TTL_SEC, RELAY_MIN_INTERVAL_SEC,
};
use crate::qsy::{
    freq_to_band_name, normalize_auto_bands, pack_qsy_ack_meta, pack_qsy_req_meta,
    qsy_proposal_timing, unpack_qsy_ack_meta, unpack_qsy_req_meta, QsyAckPayload, QsyAckStage,
    QsyConfig, QsyCommitGuard, QsyPhaseEvent, QsyReqPayload, QsyRole, QsyState,
    QSY_ACCEPT_TX_TIMEOUT_SEC, QSY_APPROVAL_TIMEOUT_SEC, QSY_DEFAULT_FALLBACK_SEC,
    QSY_MAX_FALLBACK_SEC, QSY_MIN_FALLBACK_SEC, QSY_SAME_BAND_AUTO_MAX_DELTA_HZ,
    QSY_SETTLE_DELAY_SEC,
};
use crate::regulatory::{
    evaluate_bandplan_advisory, evaluate_tx_policy_with_profile, in_profile_acds_narrow,
    in_profile_acds_wide, TxPolicyDecision, TxPolicyInput,
};
use crate::telemetry::FieldTrialLogger;
use crate::tx_quality::TxQualityMonitor;

pub const NARROW_SNR_OFFSET_DB: f64 = 7.8;
pub const NARROW_EST_SNR_FOR_G1_DB: f64 = 7.8;
pub const NARROW_EST_SNR_FOR_N1_DB: f64 = 5.0;
/// Our outbound-path SNR (peer reports on our bursts) is trusted for the asymmetric SACK gear
/// upgrade only if the latest report is at most this old.
pub const SACK_UPGRADE_MAX_REPORT_AGE_SEC: f64 = 120.0;
/// CONNECT / CONN_ACK header flag: this station's wide ACM ladder includes the N1 bridge, so it
/// acts on a `rec_gear` of N1 in a wide session (peers without it ignore that recommendation).
/// Reuses the FIN bit, which has no meaning on these frames, so the handshake costs no extra
/// bytes (a meta entry would push CONNECT / CONN_ACK into a longer G1 burst).
pub const FLAG_WIDE_N1_BRIDGE: u8 = crate::frames::FLAG_FIN;

pub const PEER_SILENT_PROBE_SEC: f64 = 30.0;
pub const PEER_PROBE_ATTEMPTS: u32 = 3;
/// Cap post-TX `CONNECT` retry listen gaps for Winlink / BPQ32 scanning gateways (typically 3–4 s
/// dwell per frequency, Issue #111). Because the retry timer starts *after* TX ends, a full
/// capability-bearing `CONNECT` burst (~1.73–2.05 s on `G1`, ~6.74–7.5 s on `N1`) yields a
/// preamble-to-preamble cycle of ~3.73–4.05 s on `G1` (~4.2–4.6 s with radio tails) and
/// ~9.74–10.5 s on `N1`. Scanners arriving mid-burst past the preamble, using 3 s dwells, or
/// landing during a long narrow burst can still miss that dwell pass and catch a subsequent pass
/// over the 15-attempt connect window. The 2.0 s / 3.0 s listen gaps preserve turnaround margin
/// for `CONN_ACK` while LBT + the pre-TX RX-queue gate defer retries.
pub const CONNECT_RETRY_WIDE_SEC: f64 = 2.0;
pub const CONNECT_RETRY_NARROW_OR_ROBUST_SEC: f64 = 3.0;
/// Maximum queued RX bursts drained per engine tick before committing timeouts/TX (bounded so
/// continuous unrelated traffic cannot starve the watchdog, while ensuring ACKs behind noise
/// bursts are decoded before a final timeout tears down the link).
pub const MAX_RX_DRAIN_PER_TICK: usize = 8;
/// Cap HARQ retries on consecutive zero-response timeout cycles (no NACK / no RV0 heard)
/// to RV0 + RV3 (2 bursts) so a vanished/aborted narrow peer drops in ~60-90 s while live weak
/// peers that send HARQ NACKs still get full `max_harq_attempts`.
pub const SILENT_CYCLE_HARQ_ATTEMPTS: u32 = 2;
pub const CONN_BUSY_COOLDOWN_SEC: f64 = 4.0;
pub const ID_DROP_RETRY_SEC: f64 = 15.0;
/// Maximum time an active session teardown (`DISCONNECT` or EOT `ID_FRAME` / CW ID) may stay held
/// (e.g. under `tx_hold`, continuous incoming burst, or `Connecting` busy channel) before closing locally.
pub const DISCONNECT_MAX_HOLD_SEC: f64 = 5.0;
/// Minimum/maximum flush window when `disconnect()` is called while a small stream message (such as
/// Winlink `FQ\r` or a final chat line) is still queued or unacked in-flight (#154).
pub const GRACEFUL_DISCONNECT_MIN_FLUSH_SEC: f64 = 2.0;
pub const GRACEFUL_DISCONNECT_MAX_FLUSH_SEC: f64 = 15.0;
/// Maximum pending stream TX bytes to flush before sending `DISCONNECT` (larger bulk transfers
/// tear down immediately when the operator requests disconnect; small closing messages flush cleanly).
pub const GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES: u64 = 2048;

/// Gears that occur exclusively in 500 Hz narrow sessions (excludes `G0` and `N1`, which also
/// appear on the wide ladder's weak-signal survival fallback).
fn is_narrow_only_gear(g: GearId) -> bool {
    matches!(
        g,
        GearId::N0 | GearId::N1H | GearId::N2 | GearId::N2H | GearId::N3 | GearId::N4 | GearId::N5
    )
}

/// Gears that occur exclusively in OHF500 Phase B (`FLAG_NARROW_V2`) narrow sessions.
fn is_narrow_v2_only_gear(g: GearId) -> bool {
    matches!(
        g,
        GearId::N0 | GearId::N1H | GearId::N2H | GearId::N4 | GearId::N5
    )
}
/// Maximum busy-hold window for a connectionless stale-`DISCONNECT` interrogation reply sent while `IDLE`.
pub const STALE_DISCONNECT_MAX_HOLD_SEC: f64 = 30.0;
pub const BUSY_RELEARN_QSY_HZ: f64 = 100.0;
/// Maximum passive Heard List entries retained (oldest evicted beyond this cap or after `HEARD_TTL_SEC`).
pub const MAX_HEARD_STATIONS: usize = 256;
pub const HEARD_TTL_SEC: f64 = 86_400.0;
/// Maximum out-of-order RX bytes buffered per stream before rejecting further future-offset chunks.
pub const MAX_RX_OOO_BYTES_PER_STREAM: usize = 1_048_576;

const BUSY_BAND_EDGES_HZ: &[(&str, f64, f64)] = &[
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_300_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
];

/// Amateur band key (`"20m"`, `"40m|narrow"`, etc.) for per-band BUSY noise memory (`fix11`).
pub fn busy_band_key(dial_hz: Option<f64>, narrow: bool) -> Option<String> {
    let f = dial_hz?;
    for &(name, lo, hi) in BUSY_BAND_EDGES_HZ {
        if (lo..=hi).contains(&f) {
            return Some(if narrow {
                format!("{name}|narrow")
            } else {
                name.to_owned()
            });
        }
    }
    None
}

/// Effective BUSY detector parameters derived from a preset (`"normal"` / `"low"`) + extra dB offset.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BusySensitivitySettings {
    pub offset_db: f64,
    pub votes_needed: usize,
    pub votes_window: usize,
}

/// Resolve a BUSY sensitivity preset (`"normal"` or `"low"`) + extra offset dB (`fix11`).
/// Returns `None` if `preset` is unknown.
pub fn busy_sensitivity_settings(
    preset: &str,
    extra_offset_db: f64,
) -> Option<BusySensitivitySettings> {
    let (base_offset, votes_needed, votes_window) = match preset.trim().to_ascii_lowercase().as_str()
    {
        "normal" => (0.0, 5, 7),
        "low" => (3.0, 7, 9),
        _ => return None,
    };
    let extra = if extra_offset_db.is_finite() {
        extra_offset_db
    } else {
        0.0
    };
    Some(BusySensitivitySettings {
        offset_db: base_offset + extra,
        votes_needed,
        votes_window,
    })
}

const SOLO_STREAM_IDS: [u8; 2] = [StreamId::Voice as u8, StreamId::Image as u8];
const DEFAULT_PEAK_DBFS: f64 = -1.5;
// RX decode settings: must match the Python engine, which calls HARQPhyModem.decode_harq_baseband /
// decode_harq_usb_audio with their defaults (max_cfo_hz=250, turbo_passes=3). The 120 Hz figure in
// rig_io.py applies only to the narrow streaming detectors, not to decoding.
const DEFAULT_MAX_CFO_HZ: f64 = 250.0;
const DEFAULT_TURBO_PASSES: usize = 3;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Callsign(#[from] CallsignError),
    #[error("regulatory block: {0}")]
    Regulatory(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("PHY error: {0}")]
    Phy(String),
    /// A session is already Connecting/Connected: `connect()` never takes it over silently.
    #[error("link busy: {0}")]
    Busy(String),
}

/// Link layer FSM state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkState {
    Idle,
    Connecting,
    Connected,
    Disconnecting,
}

impl LinkState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Connecting => "CONNECTING",
            Self::Connected => "CONNECTED",
            Self::Disconnecting => "DISCONNECTING",
        }
    }
}

/// Build a seamless 48 kHz loopable calibration waveform (`burst_g4` or `tone`).
pub fn build_calibration_waveform(
    mode: &str,
    callsign: &str,
    narrow_only: bool,
    phy: Option<&HarqPhyModem>,
) -> Result<(Vec<f64>, GearId), EngineError> {
    let m = if mode.trim().is_empty() {
        "burst_g4".to_owned()
    } else {
        mode.trim().to_ascii_lowercase()
    };
    let cal_gear = if narrow_only { GearId::N1 } else { GearId::G4 };
    if m == "tone" {
        let n = AUDIO_FS_HZ as usize;
        let fs = AUDIO_FS_HZ as f64;
        let f_hz = USB_CARRIER_HZ as f64;
        let tone: Vec<f64> = (0..n)
            .map(|i| 0.50 * (2.0 * PI * f_hz * (i as f64) / fs).sin())
            .collect();
        return Ok((tone, cal_gear));
    }
    if m != "burst_g4" {
        return Err(EngineError::InvalidArgument(format!(
            "Unsupported calibration mode: {mode:?} (expected 'burst_g4' or 'tone')"
        )));
    }
    let owned_phy;
    let modem = match phy {
        Some(p) => p,
        None => {
            owned_phy = HarqPhyModem::default();
            &owned_phy
        }
    };
    let msg_len = if narrow_only { 64 } else { 320 };
    let unit = format!("DE {} OPEN-HF-2800 CALIBRATION 73! ", callsign.to_ascii_uppercase());
    let mut msg = Vec::with_capacity(msg_len);
    while msg.len() < msg_len {
        let remain = msg_len - msg.len();
        let bytes = unit.as_bytes();
        msg.extend_from_slice(&bytes[..remain.min(bytes.len())]);
    }
    let tx = modem
        .encode_harq_burst(
            &msg,
            cal_gear,
            &callsign.to_ascii_uppercase(),
            1,
            0,
            USB_CARRIER_HZ as f64,
            DEFAULT_PEAK_DBFS,
        )
        .map_err(|e| EngineError::Phy(e.to_string()))?;
    let mut wav = tx.usb_audio;
    let first_nz = wav.iter().position(|&v| v.abs() > 1e-4);
    let last_nz = wav.iter().rposition(|&v| v.abs() > 1e-4);
    if let (Some(s), Some(e)) = (first_nz, last_nz) {
        wav = wav[s..=e].to_vec();
    }
    let xfade = ((0.005 * AUDIO_FS_HZ as f64) as usize).min(wav.len() / 4);
    if xfade >= 8 {
        let denom = (xfade - 1) as f64;
        let len = wav.len();
        let mut out = Vec::with_capacity(len - xfade);
        for i in 0..xfade {
            let w = 0.5 * (1.0 - (PI * (i as f64) / denom).cos());
            out.push(wav[i] * w + wav[len - xfade + i] * (1.0 - w));
        }
        out.extend_from_slice(&wav[xfade..len - xfade]);
        wav = out;
    }
    Ok((wav, cal_gear))
}

/// Configuration parameters for `OpenHFLinkEngine`.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub callsign: String,
    pub initial_gear: GearId,
    pub min_gear: GearId,
    pub max_gear: GearId,
    pub control_gear: GearId,
    pub ack_timeout_sec: f64,
    pub max_harq_attempts: u32,
    pub max_link_timeouts: u32,
    pub id_interval_sec: f64,
    pub capabilities: Vec<String>,
    pub narrow_only: bool,
    pub narrow_locked: Option<bool>,
    pub unattended: bool,
    pub monitor_dgrams: bool,
    pub ignore_busy: bool,
    pub auto_ack_anycast_dgrams: bool,
    pub dgram_dedup_ttl_sec: f64,
    pub tx_expire_sec: f64,
    pub cw_id_enabled: bool,
    pub cw_id_wpm: f64,
    pub cw_id_tone_hz: f64,
    /// Regional bandplan & regulatory profile (defaults to built-in `us-fcc`).
    pub bandplan_profile: BandplanProfile,
    /// When true, voluntary `bandplan` segment limits are hard-enforced like statutory `legal` limits.
    pub enforce_bandplan: bool,
    /// Coordinated CAT QSY auto-accept policy (same-band & `auto_bands` antenna/ATU whitelist).
    pub qsy_config: QsyConfig,
    /// Optional deterministic seed for internal L2 sequence/session PRNG (tests & virtual-time benchmarks).
    pub deterministic_seed: Option<u64>,
    /// ACM policy mode (`Classic`, `Shadow`, or `Ml`; defaults to `Classic`).
    pub acm_mode: AcmMode,
    /// ML channel-busy policy mode (`"classic"`, `"shadow"`, or `"ml"`; defaults to `"classic"`).
    pub busy_ml_mode: String,
}

/// Station-ID tracker interval for `profile`: one minute of margin under its legal ID interval.
fn profile_id_interval_sec(profile: &BandplanProfile) -> f64 {
    (profile.rules.id_interval_sec as f64 - 60.0).max(60.0)
}

impl EngineConfig {
    pub fn new(callsign: impl Into<String>) -> Self {
        Self {
            callsign: callsign.into(),
            initial_gear: GearId::G2,
            min_gear: GearId::G0,
            max_gear: GearId::G7,
            control_gear: GearId::G1,
            ack_timeout_sec: 4.0,
            max_harq_attempts: 5,
            max_link_timeouts: 3,
            id_interval_sec: 540.0,
            capabilities: vec!["chat".to_owned(), "file".to_owned(), "qso".to_owned()],
            narrow_only: false,
            narrow_locked: None,
            unattended: false,
            monitor_dgrams: false,
            ignore_busy: false,
            auto_ack_anycast_dgrams: false,
            dgram_dedup_ttl_sec: 300.0,
            tx_expire_sec: 0.0,
            cw_id_enabled: true,
            cw_id_wpm: CW_ID_DEFAULT_WPM,
            cw_id_tone_hz: CW_ID_DEFAULT_TONE_HZ,
            bandplan_profile: default_profile(),
            enforce_bandplan: false,
            qsy_config: QsyConfig::default(),
            deterministic_seed: None,
            acm_mode: AcmMode::Classic,
            busy_ml_mode: "classic".to_owned(),
        }
    }
}

/// Structured datagram metadata passed to `on_dgram_rx_meta`.
#[derive(Debug, Clone)]
pub struct DgramRxMeta {
    pub src: String,
    pub dst: String,
    pub addressed_to_us: bool,
    pub broadcast: bool,
    pub stream_id: u8,
    pub seq: u16,
    pub gear: GearId,
    pub rv: u8,
    pub harq_combined: bool,
    pub ack_req: bool,
    pub snr_db: f64,
    pub evm_db: f64,
    pub cfo_hz: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub delay_spread_ms: f64,
    pub coherence: f64,
    pub ts_utc: String,
    pub payload: Vec<u8>,
}

/// Structured 1-shot datagram ACK event passed to `on_dgram_ack`.
#[derive(Debug, Clone)]
pub struct DgramAckInfo {
    pub src: String,
    pub ack_seq: u16,
    pub ok: bool,
    pub snr_db: Option<f64>,
    pub evm_db: Option<f64>,
    pub rec_gear: Option<String>,
}

/// Structured beacon RX event passed to `on_beacon_rx`.
#[derive(Debug, Clone)]
pub struct BeaconRxInfo {
    pub spot: JsonValue,
    pub beacon_seq: u8,
    pub caps_names: Vec<String>,
}

/// Delivered `#TALKGROUP` roundtable broadcast message (direct or 1-hop relayed).
#[derive(Debug, Clone)]
pub struct TalkgroupRxEvent {
    pub group: String,
    pub orig: String,
    pub via: Option<String>,
    pub hop: u8,
    pub seq: u16,
    pub gear: GearId,
    pub snr_db: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub text: String,
}

pub type StreamDataCb = Arc<dyn Fn(u8, u64, Vec<u8>, bool) + Send + Sync>;
pub type DgramRxCb = Arc<dyn Fn(CallsignAddress, u8, Vec<u8>, f64) + Send + Sync>;
pub type StateChangeCb = Arc<dyn Fn(&str, Option<&str>) + Send + Sync>;
pub type StreamAbortCb = Arc<dyn Fn(u8, String, String) + Send + Sync>;
pub type StreamTxDoneCb = Arc<dyn Fn(u8, u64, u64) + Send + Sync>;

/// Upper-layer event callbacks registered on `OpenHFLinkEngine`.
#[derive(Default, Clone)]
pub struct EngineCallbacks {
    pub on_stream_data: Option<StreamDataCb>,
    pub on_dgram_rx: Option<DgramRxCb>,
    pub on_dgram_rx_meta: Option<Arc<dyn Fn(DgramRxMeta) + Send + Sync>>,
    pub on_dgram_ack: Option<Arc<dyn Fn(DgramAckInfo) + Send + Sync>>,
    pub on_beacon_rx: Option<Arc<dyn Fn(BeaconRxInfo) + Send + Sync>>,
    pub on_spot_rx: Option<Arc<dyn Fn(JsonValue) + Send + Sync>>,
    pub on_talkgroup_rx: Option<Arc<dyn Fn(TalkgroupRxEvent) + Send + Sync>>,
    pub on_bulletin_rx: Option<Arc<dyn Fn(BulletinEvent) + Send + Sync>>,
    pub on_qsy_event: Option<Arc<dyn Fn(QsyPhaseEvent) + Send + Sync>>,
    pub on_burst_telemetry: Option<Arc<dyn Fn(HarqRxResult, JsonValue) + Send + Sync>>,
    pub on_state_change: Option<StateChangeCb>,
    pub on_status_update: Option<Arc<dyn Fn(LinkStatus) + Send + Sync>>,
    pub on_stream_resume_req: Option<Arc<dyn Fn(u8, u64) + Send + Sync>>,
    /// Fired when a FIN-terminated outgoing stream transfer has been 100% ACKed: `(stream_id, transfer_id, bytes)`.
    pub on_stream_tx_done: Option<StreamTxDoneCb>,
    /// Fired when a stream transfer is aborted locally or by peer: `(stream_id, side: "tx"|"rx", by: "local"|"peer")`.
    pub on_stream_abort: Option<StreamAbortCb>,
    pub on_ptt_change: Option<Arc<dyn Fn(bool) + Send + Sync>>,
    pub on_rx_burst_done: Option<Arc<dyn Fn() + Send + Sync>>,
    pub on_trace: Option<Arc<dyn Fn(String) + Send + Sync>>,
}

/// Passive link/propagation cache entry updated on every decoded burst.
#[derive(Debug, Clone)]
pub struct HeardStation {
    pub callsign: String,
    pub last_seen_utc: String,
    pub last_seen_mono: MonoTime,
    pub snr_db: f64,
    pub evm_db: f64,
    pub cfo_hz: f64,
    pub carrier_hz: f64,
    pub rf_freq_hz: Option<f64>,
    pub gear_id: GearId,
    pub rec_wide_gear: GearId,
    pub rec_narrow_gear: GearId,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub grid: String,
    pub pwr_dbm: Option<u8>,
    pub caps: u8,
    pub last_ftype: String,
    pub last_dst: String,
    pub rx_count: u64,
}

impl HeardStation {
    pub fn to_json_value(&self, now: MonoTime) -> JsonValue {
        let age = now.saturating_duration_since(self.last_seen_mono).as_secs_f64();
        json!({
            "callsign": self.callsign,
            "last_seen_utc": self.last_seen_utc,
            "age_sec": round1(age.max(0.0)),
            "snr_db": round2(self.snr_db),
            "evm_db": round2(self.evm_db),
            "cfo_hz": round2(self.cfo_hz),
            "carrier_hz": round1(self.carrier_hz),
            "rf_freq_hz": self.rf_freq_hz.map(round1),
            "gear": self.gear_id.as_str(),
            "rec_wide_gear": self.rec_wide_gear.as_str(),
            "rec_narrow_gear": self.rec_narrow_gear.as_str(),
            "delay_spread_ms": round3(self.delay_spread_ms),
            "coherence": round3(self.doppler_coherence),
            "grid": self.grid,
            "pwr_dbm": self.pwr_dbm,
            "caps": self.caps,
            "last_ftype": self.last_ftype,
            "last_dst": self.last_dst,
            "rx_count": self.rx_count,
        })
    }
}

/// Optional periodic LBT-gated micro-beacon configuration.
#[derive(Debug, Clone)]
pub struct BeaconConfig {
    pub enabled: bool,
    pub grid: String,
    pub pwr_dbm: u8,
    pub caps: u8,
    pub interval_sec: f64,
    pub narrow_mode: bool,
    pub carrier_hz: f64,
    pub next_tx_mono: Option<MonoTime>,
}

impl Default for BeaconConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            grid: String::new(),
            pwr_dbm: 37,
            caps: 0,
            interval_sec: 0.0,
            narrow_mode: true,
            carrier_hz: USB_CARRIER_HZ as f64,
            next_tx_mono: None,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingDatagram {
    id: u64,
    frame: L2Frame,
    gear_id: GearId,
    rv: u8,
    carrier_hz: f64,
    ready_at: MonoTime,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
    max_retries: u8,
    retry_timeout_sec: f64,
    /// `true` when queued by the `3d` Chase retry timer (must only re-arm an existing
    /// `pending_ack_dgrams` entry post-TX and never resurrect a SACKed/canceled entry).
    is_retry: bool,
}

/// Active unacknowledged `FLAG_ACK_REQ` datagram awaiting peer `SACK` with bounded automatic
/// `rv = 3` Chase turn-retry (used for 2-turn OHF500 POTA / SOTA / Contest Fast-QSO exchanges).
#[derive(Debug, Clone)]
struct PendingAckDgram {
    frame: L2Frame,
    gear_id: GearId,
    carrier_hz: f64,
    retries_left: u8,
    attempts: u8,
    retry_timeout_sec: f64,
    /// Timeout deadline (`None` while a retry is currently queued in `pending_dgrams_tx` awaiting TX).
    deadline: Option<MonoTime>,
    created_at: MonoTime,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct PendingBeacon {
    id: u64,
    grid: String,
    pwr_dbm: u8,
    caps: u8,
    seq_num: u16,
    narrow_mode: bool,
    carrier_hz: f64,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct PendingControl {
    id: u64,
    frame: L2Frame,
    gear_id: GearId,
    carrier_hz: f64,
    session_bound: bool,
    /// True when this queued frame is an explicit interrogation reply (e.g. stale-DATA DISCONNECT #39).
    is_interrogation_reply: bool,
    /// True when sending this SACK expects an immediate peer burst (mid-file DATA_BURST or HARQ NACK).
    expect_peer_followup: bool,
    /// True when completing/dropping this control frame finishes a `Disconnecting -> Idle` transition
    /// (local `DISCONNECT` or remote-disconnect EOT `ID_FRAME`).
    ends_disconnect: bool,
    /// True for periodic 9-minute `ID_FRAME`s queued during an active link (stripped on teardown so
    /// they never key PTT after transitioning to `Idle`).
    is_periodic_id: bool,
    /// When set, transmit as a Compact Narrow Short-SACK (`1.48 s` QPSK or `1.88 s` `pi/2-BPSK`)
    /// instead of a full L2 `SACK` frame.
    short_sack: Option<ShortSack>,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    ctx_ignore_busy: bool,
    ctx_narrow: bool,
}

#[derive(Debug, Clone)]
struct SubframeState {
    stream_id: u8,
    stream_offset: u64,
    raw_data: Vec<u8>,
    was_fin: bool,
    urgent: bool,
    epoch: u8,
}

/// CONNECT / CONN_ACK capability advertising that this station understands the
/// `StreamResume {abort: true, side, epoch}` file-transfer abort signal. Aborts are only sent to
/// peers that advertise it: older peers read the frame as a plain resume request and would clear
/// the wrong side of the stream.
pub const CAP_STREAM_ABORT: &str = "stream_abort";

/// CONNECT / CONN_ACK header bit advertising [`CAP_STREAM_ABORT`]. URGENT has no meaning on these
/// frames (no peer reads it), so the handshake costs no extra bytes, exactly like
/// [`FLAG_WIDE_N1_BRIDGE`]. Older peers ignore the bit and are therefore never sent an abort.
pub const FLAG_STREAM_ABORT_CAP: u8 = crate::frames::FLAG_URGENT;

/// CONNECT / CONN_ACK capability advertising OHF500 Phase B support: Compact Narrow Short-SACK
/// (`1.48 s` QPSK / `1.88 s` `pi/2-BPSK`) and extended 500 Hz narrow gears (`N0`, `N1H`, `N2H`,
/// `N4`, `N5`). Older peers do not set this flag and continue receiving legacy `G0`/`N1`–`N3`
/// bursts and full L2 SACKs.
pub const CAP_NARROW_V2: &str = "narrow_v2";

/// CONNECT / CONN_ACK header bit advertising [`CAP_NARROW_V2`] (`0x20`, unused RV bit 0 on
/// handshake frames — zero extra bytes on the wire).
pub use crate::frames::FLAG_NARROW_V2;

/// CONNECT / CONN_ACK capability advertising trimmed TX-tail fast turnaround and progressive
/// long-burst SRO tracking (`0x40`, unused RV bit 1 on handshake frames).
pub const CAP_FAST_TURN: &str = "fast_turn";
pub use crate::frames::FLAG_FAST_TURN;

/// CONNECT / CONN_ACK capability advertising v0.7 intermediate wide gear `G1H` (1,200 bps QPSK
/// R=1/3, encoded at L1 `(narrow=0, idx=8)` and wide SACK `(FLAG_NARROW=0, FLAG_NARROW_V2=1, 0)`).
pub const CAP_WIDE_G1H: &str = "wide_g1h";
pub use crate::frames::FLAG_WIDE_G1H;

/// Retransmissions of an unacknowledged STREAM_RESUME abort (after the first send).
const MAX_ABORT_RETRIES: u32 = 3;

/// `handle_stream_resume` marker for a re-sent abort (same seq) that was already applied, or a
/// peer RX abort that crossed our own newer TX abort: it is SACKed but changes no stream state
/// and fires no callback.
const DUPLICATE_ABORT: &str = "duplicate";

/// A STREAM_RESUME abort we sent and keep re-sending until the peer SACKs its `seq`: a lost abort
/// would otherwise leave the two sides on different stream epochs.
#[derive(Debug, Clone)]
struct UnackedAbort {
    seq: u16,
    frame: L2Frame,
    /// When the frame left the control queue (`None` while it is still queued).
    sent_at: Option<MonoTime>,
    retries: u32,
}

#[derive(Debug, Clone)]
struct InFlightFrame {
    seq: u16,
    frame: L2Frame,
    wire_bytes: Vec<u8>,
    gear_id: GearId,
    rv: u8,
    attempts: u32,
    last_tx_time: Option<MonoTime>,
    raw_payload_len: usize,
    raw_data: Vec<u8>,
    was_fin: bool,
    subframes: Vec<SubframeState>,
    nack_ready: bool,
    peer_has_rv0: bool,
    had_harq_nack: bool,
    blocked_until: Option<MonoTime>,
    blocked_since: Option<MonoTime>,
    is_probe: bool,
    retry_timeout_sec: f64,
}

#[derive(Debug, Clone)]
pub struct PendingStreamTransfer {
    pub data: Vec<u8>,
    pub fin: bool,
    pub compressible: Option<bool>,
    pub urgent: Option<bool>,
    pub transfer_id: Option<u64>,
}

const MAX_STREAM_TX_HISTORY_BYTES: usize = ohf_proto::MAX_FILE_SIZE_BYTES + 4096;

#[derive(Debug, Clone)]
pub struct StreamState {
    pub stream_id: u8,
    pub name: String,
    pub compressible: bool,
    pub urgent: bool,
    pub tx_offset: u64,
    pub tx_acked_offset: u64,
    pub rx_offset: u64,
    pub rx_closed: bool,
    /// True when `rx_closed` came from an abort (local RX abort or peer TX abort), so any further
    /// bursts arriving on `rx_epoch` re-emit `StreamResume {abort: true, side: "rx"}` instead of
    /// silently SACKing them into `/dev/null`.
    pub rx_aborted: bool,
    pub rx_fin_offset: Option<u64>,
    pub rx_epoch: u8,
    pub tx_closed: bool,
    pub tx_epoch: u8,
    pub tx_buf: Vec<u8>,
    /// Full payload of the active transfer on this stream (starting at `tx_history_base`),
    /// retained until completion/promotion/abort/disconnect so the daemon can satisfy mid-transfer
    /// `STREAM_RESUME` requests atomically without client races (#136).
    pub tx_active_history: Vec<u8>,
    pub tx_history_base: u64,
    pub tx_active_transfer_id: Option<u64>,
    /// Queued follow-up transfers submitted after `tx_closed` was set while the active transfer is
    /// still draining or awaiting final SACK (#133). Promoted one at a time onto a flipped
    /// `tx_epoch` once the active transfer has 0 un-ACKed bytes.
    pub pending_transfers: std::collections::VecDeque<PendingStreamTransfer>,
    /// Options (`compressible`, `urgent`) from a `STREAM_OPEN` received while the current
    /// FIN-terminated transfer was still draining, waiting for the upcoming `STREAM_DATA` (#136).
    pub pending_open_opts: Option<(bool, bool)>,
    pub rx_ooo: BTreeMap<u64, Vec<u8>>,
}

impl StreamState {
    fn new(
        stream_id: u8,
        name: String,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) -> Self {
        Self {
            stream_id,
            name,
            compressible,
            urgent,
            tx_offset: resume_offset,
            tx_acked_offset: resume_offset,
            rx_offset: resume_offset,
            rx_closed: false,
            rx_aborted: false,
            rx_fin_offset: None,
            rx_epoch: 0,
            tx_closed: false,
            tx_epoch: 0,
            tx_buf: Vec::new(),
            tx_active_history: Vec::new(),
            tx_history_base: resume_offset,
            tx_active_transfer_id: None,
            pending_transfers: std::collections::VecDeque::new(),
            pending_open_opts: None,
            rx_ooo: BTreeMap::new(),
        }
    }

    pub fn pending_tx_bytes(&self) -> u64 {
        self.pending_transfers
            .iter()
            .map(|t| t.data.len() as u64)
            .sum()
    }

    pub fn total_queued_tx_bytes(&self) -> u64 {
        self.tx_buf.len() as u64 + self.pending_tx_bytes()
    }

    pub fn has_tx_data(&self) -> bool {
        !self.tx_buf.is_empty() || self.pending_transfers.iter().any(|t| !t.data.is_empty())
    }
}

#[derive(Debug, Clone)]
struct PendingCwId {
    reason: String,
    text: String,
    not_before: MonoTime,
    expires: MonoTime,
    /// True when completing/expiring/cancelling this CW ID finishes `Disconnecting -> Idle`.
    /// Inherited if `send_cw_id_now()` overwrites an in-flight disconnect CW ID so manual ID never wedges teardown.
    ends_disconnect: bool,
}

#[derive(Debug, Clone)]
enum DroppedItem {
    Datagram(PendingDatagram),
    Beacon(PendingBeacon),
    Control(PendingControl),
}

#[derive(Debug, Clone)]
struct LastRelayableMsg {
    group: String,
    orig: String,
    seq: u16,
    stream_id: u8,
    payload: Vec<u8>,
    gear_id: GearId,
    carrier_hz: f64,
}

/// Upper bound on queued (backed-off or rate-limited) automatic 1-hop relays.
const MAX_PENDING_AUTO_RELAYS: usize = 32;

#[derive(Debug, Clone)]
struct PendingAutoRelay {
    msg: LastRelayableMsg,
    ready_at: MonoTime,
}

/// Simple deterministic/seeded xorshift64 PRNG (zero extra crate dependencies).
struct FastRng {
    state: u64,
}

impl FastRng {
    fn from_entropy() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0xA5A5_5A5A_1234_5678);
        let c = COUNTER.fetch_add(0xBF58_476D_1CE4_E5B9, Ordering::Relaxed);
        let seed = (nanos ^ c ^ 0xD1B5_4A32_D192_ED03).max(1);
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn gen_u16_nonzero(&mut self) -> u16 {
        let v = (self.next_u64() % 0xFFFF) as u16;
        v + 1
    }

    fn gen_uniform(&mut self, lo: f64, hi: f64) -> f64 {
        let u = ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64);
        lo + (hi - lo) * u
    }
}

#[derive(Clone)]
struct LastSentSack {
    sack_seq: u16,
    ack_seq: u16,
    ok: bool,
    ack_bitmap: Option<u16>,
    sub_count: u8,
    frame: L2Frame,
    carrier_hz: f64,
    sess_bound: bool,
    gear_id: GearId,
    /// `Some(false)` = Fast QPSK Short-SACK (`1.48 s`), `Some(true)` = Robust BPSK Short-SACK
    /// (`1.88 s`), `None` = legacy full L2 SACK.
    short_sack_robust: Option<bool>,
    /// True only when `force_robust` stepped Short-SACK down to Robust BPSK due to a lost SACK
    /// (separate from one-off HARQ NACKs or transient `< 6.5 dB` bursts so clean bursts recover
    /// immediately back to Fast QPSK).
    short_sack_stepped_down: bool,
    retried: bool,
}

/// Half-width (Hz) of a 500 Hz narrow slot's occupied signal (about 400 Hz wide).
const NARROW_SLOT_OCC_HALF_HZ: f64 = 200.0;

/// BUSY exclusion band for the current mode: the OHFD guard band in Narrow mode only, and never
/// when a configured narrow slot's signal overlaps it (that slot would otherwise be BUSY-blind).
/// Rust-only: the Python reference has no OHFD receiver, so it never excludes a sub-band.
fn effective_busy_exclude_band(
    narrow_only: bool,
    guard: Option<(f64, f64)>,
    slots_hz: &[f32],
) -> Option<(f64, f64)> {
    let (lo, hi) = guard.filter(|_| narrow_only)?;
    let overlaps = slots_hz.iter().any(|&f| {
        let f = f64::from(f);
        f + NARROW_SLOT_OCC_HALF_HZ > lo && f - NARROW_SLOT_OCC_HALF_HZ < hi
    });
    (!overlaps).then_some((lo, hi))
}

struct EngineState {
    local_addr: CallsignAddress,
    local_aliases: Vec<CallsignAddress>,
    active_called_addr: Option<CallsignAddress>,
    capabilities: Vec<String>,
    peer_capabilities: Vec<String>,
    /// Peer set [`FLAG_WIDE_N1_BRIDGE`] on its CONNECT / CONN_ACK.
    peer_wide_n1_bridge: bool,
    /// Peer set [`FLAG_NARROW_V2`] on its CONNECT / CONN_ACK (Compact Narrow Short-SACK +
    /// extended narrow gears `N0`, `N1H`, `N2H`, `N4`, `N5`).
    peer_narrow_v2: bool,
    /// Peer set [`FLAG_WIDE_G1H`] on its CONNECT / CONN_ACK (intermediate wide gear `G1H`).
    peer_wide_g1h: bool,
    /// Gear used for our most recent `CONN_ACK` in the active session so duplicate `CONNECT`s
    /// over asymmetric paths (e.g. 100 W hunter calling 5 W QRP POTA) step `CONN_ACK` down
    /// (`N1 -> N0 -> G0` for Phase B, `N1 -> G0` for legacy, `G1 -> N1 -> G0` in wide mode).
    last_conn_ack_gear: Option<GearId>,
    narrow_only: bool,
    base_narrow_only: bool,
    session_forced_narrow: bool,
    narrow_locked: bool,
    ohfd_guard_band: Option<(f64, f64)>,
    /// BUSY exclusion last pushed to the backend (`None` = never pushed). Lets `emit_status` skip
    /// the backend call, which locks the BUSY detector, unless the exclusion actually changed.
    applied_busy_exclude: Option<Option<(f64, f64)>>,
    unattended: bool,
    ignore_busy: bool,
    profile: Arc<BandplanProfile>,
    enforce_bandplan: bool,
    /// True when the ID interval follows the active profile (no explicit `--id-interval-sec`).
    id_interval_from_profile: bool,
    regulatory_blocks: u64,
    last_interrogation_mono: Option<MonoTime>,
    last_peer_rx_mono: Option<MonoTime>,
    busy_tx_wait_since: Option<MonoTime>,
    /// Start of uninterrupted pre-TX RX-backlog deferral with no TX or peer progress; prevents
    /// sustained unrelated RX traffic from starving retries forever without keying over RX.
    rx_defer_wait_since: Option<MonoTime>,
    id_retry_after: Option<MonoTime>,
    busy_ctx: Option<(Option<f64>, bool)>,

    init_initial_gear: GearId,
    init_min_gear: GearId,
    init_max_gear: GearId,
    init_control_gear: GearId,
    acm_mode: AcmMode,
    busy_ml_mode: String,
    acm: AcmController,
    rx_channel_tracker: RxChannelTracker,
    last_ml_decision: Option<MlAcmDecision>,
    control_gear: GearId,

    ack_timeout_sec: f64,
    max_harq_attempts: u32,
    max_link_timeouts: u32,
    id_tracker: StationIdTracker,
    cw_id_enabled: bool,
    cw_id_wpm: f64,
    cw_id_tone_hz: f64,
    cw_id_tx_count: u64,
    session_had_tx: bool,
    pending_cw_id: Option<PendingCwId>,

    monitor_dgrams: bool,
    auto_ack_anycast_dgrams: bool,
    dgram_dedup_ttl_sec: f64,

    link_state: LinkState,
    peer_addr: Option<CallsignAddress>,
    /// Learned L1 `BurstHeader` callsign for the active peer when it differs from `peer_addr`
    /// (e.g. an unpatched gateway using a `MYCALL` alias such as `HB9AK-1` on L2 with primary
    /// callsign `HB9AK-13` in L1 headers).
    peer_l1_callsign: Option<String>,
    session_id: u16,
    last_disconnect_reason: String,
    connect_originator: String,
    session_carrier_hz: f64,
    last_connect_seq: Option<u16>,
    last_conn_ack_reemit_at: Option<MonoTime>,
    last_sent_sack: Option<LastSentSack>,
    /// When the peer last reported SNR on one of our bursts (feeds `acm.snr_ewma_db`).
    outbound_report_at: Option<MonoTime>,
    /// A faster-than-reply SACK was lost (peer repeated the frame): no SACK upgrade until a
    /// newer outbound report than this arrives.
    sack_upgrade_blocked_at: Option<MonoTime>,
    /// Latest incoming peer burst SNR normalized to 2500 Hz wide scale (used to stamp a zero-byte
    /// 2-bit reverse-SACK gear hint into `DATA`/`DATA_BURST` `flags` bits 5..6 for `FLAG_FAST_TURN` peers).
    last_peer_rx_wide_snr_db: Option<f64>,
    last_peer_rx_coh: f64,
    last_peer_rx_tau_ms: f64,
    /// Latest 2-bit reverse-SACK gear hint (`0=none, 1=robust, 2=G1, 3=G2`) received from our peer.
    peer_sack_hint: u8,
    last_data_ack_seq: Option<u16>,
    accept_inbound_connects: bool,
    peer_supports_zstd: bool,
    conn_ack_received: bool,

    rng: FastRng,
    next_seq: u16,
    next_item_id: u64,
    next_tx_transfer_id: u64,
    beacon_seq: u16,
    in_flight: Option<InFlightFrame>,
    retry_subframes: Vec<SubframeState>,
    /// Bounded ring of recently re-chunked/replaced in-flight `(seq, gear, subframes)` so a late
    /// `ok=true` SACK for the just-abandoned sequence still advances the sender instead of
    /// livelocking on offset 0 under tight `ack_timeout` / slow decode.
    recent_rechunked_seqs: VecDeque<(u16, GearId, Vec<SubframeState>)>,
    busy_reply_sent: HashMap<String, MonoTime>,
    last_disconnected_session: Option<(String, u16, MonoTime)>,
    stale_disc_reply_mono: Option<MonoTime>,
    /// Deadline for graceful `disconnect()` to finish flushing a small pending stream TX (e.g. Winlink `FQ\r`)
    /// before transmitting `DISCONNECT` (#154).
    pending_graceful_disconnect: Option<MonoTime>,
    consecutive_link_timeouts: u32,
    streams: BTreeMap<u8, StreamState>,
    rx_delivered_seqs: VecDeque<(u16, i16)>,
    pending_control_tx: Vec<PendingControl>,
    unacked_aborts: Vec<UnackedAbort>,
    /// `(stream_id, seq)` of the peer's most recent STREAM_RESUME aborts, so a re-send (same seq,
    /// our SACK lost) is SACKed without being applied a second time.
    peer_abort_seqs: Vec<(u8, u16)>,
    pending_dgrams_tx: Vec<PendingDatagram>,
    pending_beacons_tx: Vec<PendingBeacon>,

    busy_hold_started: Option<MonoTime>,
    busy_hold_logged: Option<MonoTime>,
    busy_hold_items: Vec<String>,
    /// Timestamp when the most recent RF burst arrived (used for real-radio RX->TX turnaround guard).
    last_rx_burst_mono: Option<MonoTime>,
    /// Consecutive final-timeout deferrals while `has_pending_rx()` was true (bounded by
    /// `MAX_RX_DRAIN_PER_TICK` so continuous unrelated traffic can never stall the watchdog).
    rx_timeout_defers: usize,
    /// True when the most recently processed RF burst decoded a valid L1 header from another station
    /// (`HDR_ONLY`, non-beacon) whose payload CRC failed without partial salvage. Used by the
    /// Winlink TNC shim to hold `PENDING` briefly for a scanning-gateway `CONNECT` retry (#111).
    last_rx_was_hdr_only: bool,
    /// Half-duplex yield deadline after SACKing a mid-transfer DATA_BURST or sending a HARQ NACK.
    sack_yield_until: Option<MonoTime>,
    /// Trace lines produced while the state lock is held; `EngineCore::flush_deferred_traces` emits them.
    deferred_traces: Vec<String>,

    tx_hold: bool,
    tx_expire_sec: f64,
    busy_sensitivity: String,
    busy_threshold_offset_db: f64,
    tx_history: Vec<TxHistoryItem>,
    tx_event_seq: u64,
    active_tx_item: Option<TxQueueItem>,
    calibrating_tx: bool,
    mac: SharedChannelMac,
    joined_talkgroups: BTreeSet<String>,
    relay_enabled: bool,
    relay_tx_count: u64,
    last_auto_relay_mono: Option<MonoTime>,
    rx_relay_dedup: HashMap<(String, u16, String), MonoTime>,
    last_relayable_msg: Option<LastRelayableMsg>,
    pending_auto_relays: Vec<PendingAutoRelay>,
    bulletins: BulletinManager,
    qsy_config: QsyConfig,
    qsy_state: QsyState,
    next_qsy_qid: u16,
    /// Last committed transaction and our role in it. Initiator and responder allocate qids
    /// independently, so the role is part of the key.
    last_committed_qsy: Option<(QsyRole, u16)>,
    /// Responder-side post-commit guard (see [`QsyCommitGuard`]).
    qsy_guard: Option<QsyCommitGuard>,
    /// A non-idle QSY that a session reset interrupted; `service_qsy_timers` rolls the rig back
    /// (if it had already retuned) and reports it, outside the state lock.
    qsy_aborted: Option<QsyState>,
    cal_mode: Option<String>,

    recent_ack_req_dgrams: HashMap<u16, (MonoTime, GearId, CallsignAddress)>,
    pending_ack_dgrams: HashMap<u16, PendingAckDgram>,
    rx_dgram_dedup: HashMap<(String, u16), MonoTime>,
    heard: HashMap<String, HeardStation>,
    beacon_cfg: BeaconConfig,

    last_rx_snr_db: Option<f64>,
    last_rx_evm_db: Option<f64>,
    last_rx_cfo_hz: f64,
    last_hum_freq_hz: f64,
    last_delay_spread_ms: f64,
    last_doppler_coherence: f64,
    rx_channel_seq: u64,
    last_rx_doppler_hz: f64,
    last_rx_blanked_frac: f64,
    last_rx_h_profile_db: Vec<f32>,
    last_rx_h_profile_wide: bool,
    peer_report_seq: u64,
    last_peer_rx_snr_db: Option<f64>,
    last_peer_rx_evm_db: Option<f64>,
    last_peer_tx_gear: Option<GearId>,
    frames_tx: u64,
    frames_rx: u64,
    harq_repairs_tx: u64,
    harq_repairs_rx: u64,
    bytes_tx_app: u64,
    bytes_rx_app: u64,
    bytes_tx_wire: u64,
}

impl EngineState {
    fn alloc_seq(&mut self) -> u16 {
        let s = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        if self.next_seq == 0 {
            self.next_seq = 1;
        }
        s
    }

    fn alloc_item_id(&mut self) -> u64 {
        self.next_item_id = self.next_item_id.wrapping_add(1);
        self.next_item_id
    }

    fn alloc_session_id(&mut self) -> u16 {
        self.rng.gen_u16_nonzero()
    }

    fn is_addressed_to_us(&self, dst: &CallsignAddress) -> bool {
        if dst.callsign == self.local_addr.callsign && dst.ssid == self.local_addr.ssid {
            return true;
        }
        self.local_aliases
            .iter()
            .any(|a| dst.callsign == a.callsign && dst.ssid == a.ssid)
    }

    /// True if an L1 header source callsign matches our own station or any registered `MYCALL` alias.
    fn is_local_l1_call(&self, hdr_call: &str) -> bool {
        if self.local_addr.format_call().eq_ignore_ascii_case(hdr_call) {
            return true;
        }
        self.local_aliases
            .iter()
            .any(|a| a.format_call().eq_ignore_ascii_case(hdr_call))
    }

    fn session_local_addr(&self) -> CallsignAddress {
        self.active_called_addr
            .clone()
            .unwrap_or_else(|| self.local_addr.clone())
    }

    /// True if `hdr_call` (from an L1 `BurstHeader`) belongs to our active peer — matching either
    /// the peer's L2 session address or a learned L1 callsign (e.g. a peer using a `MYCALL` alias).
    fn is_peer_l1_call(&self, hdr_call: &str) -> bool {
        self.peer_addr
            .as_ref()
            .is_some_and(|p| p.format_call().eq_ignore_ascii_case(hdr_call))
            || self
                .peer_l1_callsign
                .as_deref()
                .is_some_and(|c| c.eq_ignore_ascii_case(hdr_call))
    }

    fn expire_setting(&self) -> Option<f64> {
        if self.tx_expire_sec > 0.0 {
            Some(self.tx_expire_sec)
        } else {
            None
        }
    }

    /// Return the existing [`StreamState`] for `stream_id` without mutating its TX offsets,
    /// epoch, or `urgent`/`compressible` flags — or insert a fresh default state if absent.
    ///
    /// Unlike [`Self::open_stream_locked`], this is safe to call from `abort_stream` and
    /// `handle_stream_resume`: calling `open_stream_locked` on an existing stream whose `tx_buf`
    /// is drained into `in_flight` (`tx_closed && tx_buf.is_empty()`) would prematurely flip
    /// `tx_epoch` and wipe active TX state.
    fn get_or_create_stream_locked(&mut self, stream_id: u8) -> &mut StreamState {
        let urgent = stream_id == StreamId::Chat as u8;
        self.streams
            .entry(stream_id)
            .or_insert_with(|| StreamState::new(stream_id, String::new(), true, urgent, 0))
    }

    /// Queue a `StreamResume {rx_offset: 0, abort: true, side: "rx", epoch: next_epoch}` control
    /// frame unless an identical abort for `stream_id` is already queued.
    fn queue_rx_abort_reply_locked(
        &mut self,
        stream_id: u8,
        next_epoch: u8,
        dial_hz: Option<f64>,
    ) {
        if self.link_state != LinkState::Connected {
            return;
        }
        let Some(peer) = self.peer_addr.clone() else {
            return;
        };
        if !self.peer_capabilities.iter().any(|c| c == CAP_STREAM_ABORT) {
            return;
        }
        let already_queued = self.pending_control_tx.iter().any(|p| {
            p.frame.ftype == FrameType::StreamResume
                && p.frame.stream_id == stream_id
                && p.frame.meta_get("abort").and_then(cbor_as_bool).unwrap_or(false)
                && p.frame
                    .meta_get("side")
                    .and_then(cbor_as_str)
                    .is_some_and(|s| s.eq_ignore_ascii_case("rx"))
        });
        if already_queued {
            return;
        }
        // Reuse the pending `UnackedAbort` frame (same seq) if one is already tracked for this
        // stream's RX abort so SACKing the reply clears the retry entry and never leaves a
        // different-seq retry dangling to wipe a later transfer.
        let existing = self
            .unacked_aborts
            .iter()
            .find(|u| {
                u.frame.stream_id == stream_id
                    && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx")
            })
            .map(|u| u.frame.clone());
        let frame = if let Some(f) = existing {
            f
        } else {
            let seq = self.alloc_seq();
            let mut f = L2Frame::new(FrameType::StreamResume, self.session_local_addr(), peer);
            f.seq = seq;
            f.stream_id = stream_id;
            f.session_id = self.session_id;
            f.meta = vec![
                cbor_kv("rx_offset", CborValue::Integer(0.into())),
                cbor_kv("abort", CborValue::Bool(true)),
                cbor_kv("side", CborValue::Text("rx".to_owned())),
                cbor_kv("epoch", CborValue::Integer(i64::from(next_epoch & 1).into())),
            ];
            f
        };
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        self.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
    }

    fn open_stream_locked(
        &mut self,
        stream_id: u8,
        name: &str,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) -> &mut StreamState {
        if let std::collections::btree_map::Entry::Vacant(e) = self.streams.entry(stream_id) {
            e.insert(StreamState::new(
                stream_id,
                name.to_owned(),
                compressible,
                urgent,
                resume_offset,
            ));
        } else {
            let active_unacked = self.active_stream_tx_unacked_bytes_locked(stream_id);
            let st = self.streams.get_mut(&stream_id).unwrap();
            if !name.is_empty() {
                st.name = name.to_owned();
            }
            if resume_offset > 0 {
                st.compressible = compressible;
                st.urgent = urgent;
                st.tx_offset = resume_offset;
                st.tx_acked_offset = resume_offset;
                st.tx_closed = false;
                st.tx_active_history.clear();
                st.tx_history_base = resume_offset;
                // Preserve any queued follow-up transfers (`pending_transfers`) so resuming file A
                // does not silently discard file B queued behind it (#136).
            } else if st.tx_closed
                && st.tx_buf.is_empty()
                && active_unacked == 0
                && st.pending_transfers.is_empty()
            {
                st.compressible = compressible;
                st.urgent = urgent;
                st.tx_offset = 0;
                st.tx_acked_offset = 0;
                st.tx_closed = false;
                st.tx_epoch ^= 1;
                st.tx_active_history.clear();
                st.tx_history_base = 0;
                st.tx_active_transfer_id = None;
                st.pending_open_opts = None;
            } else if !st.tx_closed {
                st.compressible = compressible;
                st.urgent = urgent;
                st.pending_open_opts = None;
            } else {
                // Active FIN-terminated transfer is still draining/un-ACKed: preserve its options
                // and remember the next transfer's `STREAM_OPEN` options until its data arrives (#136).
                st.pending_open_opts = Some((compressible, urgent));
            }
        }
        self.streams.get_mut(&stream_id).unwrap()
    }

    /// Active-epoch un-ACKed bytes on `stream_id` (excluding queued follow-up transfers in
    /// `pending_transfers`).
    fn active_stream_tx_unacked_bytes_locked(&self, stream_id: u8) -> u64 {
        let queued = self
            .streams
            .get(&stream_id)
            .map(|s| s.tx_buf.len() as u64)
            .unwrap_or(0);
        let retry_b: u64 = self
            .retry_subframes
            .iter()
            .filter(|sf| sf.stream_id == stream_id)
            .map(|sf| sf.raw_data.len() as u64)
            .sum();
        let inflight: u64 = match &self.in_flight {
            Some(inf) => {
                if !inf.subframes.is_empty() {
                    inf.subframes
                        .iter()
                        .filter(|sf| sf.stream_id == stream_id)
                        .map(|sf| sf.raw_data.len() as u64)
                        .sum()
                } else if inf.frame.ftype == FrameType::Data && inf.frame.stream_id == stream_id {
                    inf.raw_payload_len as u64
                } else {
                    0
                }
            }
            None => 0,
        };
        queued + retry_b + inflight
    }

    fn stream_tx_unacked_bytes_locked(&self, stream_id: u8) -> u64 {
        let pending = self
            .streams
            .get(&stream_id)
            .map(StreamState::pending_tx_bytes)
            .unwrap_or(0);
        self.active_stream_tx_unacked_bytes_locked(stream_id) + pending
    }

    fn alloc_tx_transfer_id(&mut self) -> u64 {
        let id = self.next_tx_transfer_id;
        self.next_tx_transfer_id = self.next_tx_transfer_id.wrapping_add(1).max(1);
        id
    }

    /// Collect and finalize any FIN-terminated active stream transfers whose unacked bytes just
    /// reached 0 via ACKs (#136). Clears `tx_active_history` so subsequent `STREAM_RESUME` is
    /// treated as cross-session / post-completion rather than mid-transfer.
    fn collect_completed_tx_transfers_locked(&mut self) -> Vec<(u8, u64, u64)> {
        let ready_sids: Vec<u8> = self
            .streams
            .iter()
            .filter(|(&sid, s)| {
                s.tx_closed
                    && s.tx_buf.is_empty()
                    && (s.tx_active_transfer_id.is_some() || !s.tx_active_history.is_empty())
                    && self.active_stream_tx_unacked_bytes_locked(sid) == 0
            })
            .map(|(&sid, _)| sid)
            .collect();
        let mut done = Vec::new();
        for sid in ready_sids {
            if let Some(s) = self.streams.get_mut(&sid) {
                s.tx_active_history.clear();
                s.tx_history_base = 0;
                if let Some(tid) = s.tx_active_transfer_id.take() {
                    done.push((sid, tid, s.tx_acked_offset));
                }
            }
        }
        done
    }

    /// Promote the next queued follow-up transfer onto a flipped `tx_epoch` for any stream whose
    /// previous FIN-terminated transfer has been completely ACKed (#133).
    fn promote_pending_transfers_locked(&mut self) {
        let ready_sids: Vec<u8> = self
            .streams
            .iter()
            .filter(|(&sid, s)| {
                s.tx_closed
                    && s.tx_buf.is_empty()
                    && !s.pending_transfers.is_empty()
                    && self.active_stream_tx_unacked_bytes_locked(sid) == 0
            })
            .map(|(&sid, _)| sid)
            .collect();
        for sid in ready_sids {
            if let Some(s) = self.streams.get_mut(&sid) {
                // Skip any empty queued entries that would flip tx_epoch without emitting a frame.
                while let Some(next) = s.pending_transfers.pop_front() {
                    if next.data.is_empty() {
                        continue;
                    }
                    s.tx_offset = 0;
                    s.tx_acked_offset = 0;
                    s.tx_closed = next.fin;
                    s.tx_epoch ^= 1;
                    s.tx_history_base = 0;
                    s.tx_active_history = if next.data.len() <= MAX_STREAM_TX_HISTORY_BYTES {
                        next.data.clone()
                    } else {
                        Vec::new()
                    };
                    s.tx_active_transfer_id = next.transfer_id;
                    if let Some(c) = next.compressible {
                        s.compressible = c;
                    }
                    if let Some(u) = next.urgent {
                        s.urgent = u;
                    }
                    s.tx_buf.extend_from_slice(&next.data);
                    break;
                }
            }
        }
    }

    fn remember_peer_abort_locked(&mut self, stream_id: u8, seq: u16) {
        if self.peer_abort_seqs.len() >= 16 {
            self.peer_abort_seqs.remove(0);
        }
        self.peer_abort_seqs.push((stream_id, seq));
    }

    fn reset_session_state_locked(&mut self, keep_queued: bool) -> Vec<String> {
        let mut old_peers = Vec::new();
        if let Some(p) = self.peer_addr.as_ref().map(CallsignAddress::format_call) {
            old_peers.push(p);
        }
        if let Some(l1) = self.peer_l1_callsign.take() {
            if !old_peers.iter().any(|p| p.eq_ignore_ascii_case(&l1)) {
                old_peers.push(l1);
            }
        }
        self.in_flight = None;
        self.retry_subframes.clear();
        self.recent_rechunked_seqs.clear();
        self.pending_graceful_disconnect = None;
        self.rx_delivered_seqs.clear();
        self.consecutive_link_timeouts = 0;
        self.busy_tx_wait_since = None;
        self.rx_defer_wait_since = None;
        self.session_had_tx = false;
        self.session_id = 0;
        self.peer_capabilities.clear();
        self.peer_wide_n1_bridge = false;
        self.peer_narrow_v2 = false;
        self.peer_wide_g1h = false;
        self.last_conn_ack_gear = None;
        self.acm.set_extended_narrow(false);
        self.acm.set_extended_wide(false);
        let init_g = if self.acm.index_of(self.init_initial_gear).is_some() {
            self.init_initial_gear
        } else if self.narrow_only {
            GearId::N1
        } else {
            GearId::G2
        };
        self.acm.reset_to(init_g);
        self.peer_supports_zstd = false;
        self.conn_ack_received = false;
        self.last_connect_seq = None;
        self.last_conn_ack_reemit_at = None;
        self.last_sent_sack = None;
        self.outbound_report_at = None;
        self.last_rx_was_hdr_only = false;
        self.rx_timeout_defers = 0;
        self.sack_upgrade_blocked_at = None;
        self.last_peer_rx_wide_snr_db = None;
        self.last_peer_rx_coh = 1.0;
        self.last_peer_rx_tau_ms = 0.0;
        self.peer_sack_hint = 0;
        self.last_data_ack_seq = None;
        self.sack_yield_until = None;
        if !self.qsy_state.is_idle() {
            self.qsy_aborted = Some(std::mem::take(&mut self.qsy_state));
        }
        self.qsy_guard = None;
        self.last_committed_qsy = None;
        self.unacked_aborts.clear();
        self.peer_abort_seqs.clear();
        self.rx_channel_tracker.reset();
        self.last_ml_decision = None;
        for st in self.streams.values_mut() {
            st.tx_offset = 0;
            st.tx_acked_offset = 0;
            st.rx_offset = 0;
            st.rx_closed = false;
            st.rx_aborted = false;
            st.rx_fin_offset = None;
            st.rx_epoch = 0;
            st.tx_epoch = 0;
            st.rx_ooo.clear();
            if !keep_queued {
                st.tx_buf.clear();
                st.tx_active_history.clear();
                st.tx_history_base = 0;
                st.tx_active_transfer_id = None;
                st.pending_transfers.clear();
                st.pending_open_opts = None;
            } else if st.tx_buf.is_empty() {
                if let Some(next) = st.pending_transfers.pop_front() {
                    st.tx_closed = next.fin;
                    st.tx_history_base = 0;
                    st.tx_active_history = if next.data.len() <= MAX_STREAM_TX_HISTORY_BYTES {
                        next.data.clone()
                    } else {
                        Vec::new()
                    };
                    st.tx_active_transfer_id = next.transfer_id;
                    if let Some(c) = next.compressible {
                        st.compressible = c;
                    }
                    if let Some(u) = next.urgent {
                        st.urgent = u;
                    }
                    st.tx_buf.extend_from_slice(&next.data);
                }
            }
            if st.tx_buf.is_empty() && st.pending_transfers.is_empty() {
                st.tx_closed = false;
            }
        }
        old_peers
    }

    fn restore_base_narrow_mode_locked(&mut self) {
        if self.session_forced_narrow {
            self.session_forced_narrow = false;
            self.narrow_only = self.base_narrow_only;
            self.acm = AcmController::new(
                self.init_initial_gear,
                self.init_min_gear,
                self.init_max_gear,
                true,
                self.narrow_only,
                0.35,
            )
            .with_mode(self.acm_mode);
            self.control_gear = if self.narrow_only && !self.init_control_gear.is_narrow() {
                GearId::N1
            } else {
                self.init_control_gear
            };
            self.rx_channel_tracker.reset();
            self.last_ml_decision = None;
        }
    }

    /// Remove session-owned control frames and any non-manual CW ID so teardown transitions never
    /// leak a queued `SACK`, duplicate `DISCONNECT`, or stale `periodic` ID after `IDLE`.
    fn purge_session_control_tx_locked(&mut self) {
        self.pending_control_tx
            .retain(|c| !c.session_bound && !c.ends_disconnect && !c.is_periodic_id);
        if let Some(cw) = &self.pending_cw_id {
            if cw.reason != "manual" {
                self.pending_cw_id = None;
            }
        }
    }

    /// True while this session runs on a 500 Hz narrow slot rather than the Wide passband.
    fn session_is_narrow_locked(&self) -> bool {
        self.narrow_only || self.control_gear.is_narrow()
    }

    /// True if ending the session now owes a § 97.119 end-of-communication ID (mirrors
    /// `queue_eot_id_locked`'s decision).
    fn eot_id_owed_locked(&self) -> bool {
        if self.cw_id_enabled {
            self.session_had_tx || self.id_tracker.id_due_eot()
        } else {
            self.id_tracker.id_due_eot()
        }
    }

    /// Pending non-probe stream DATA bytes currently unacked in-flight or queued for TX (#154).
    fn pending_data_tx_bytes_locked(&self) -> u64 {
        let mut total = 0u64;
        if let Some(inf) = &self.in_flight {
            if !inf.is_probe && matches!(inf.frame.ftype, FrameType::Data | FrameType::DataBurst) {
                if !inf.subframes.is_empty() {
                    total = total.saturating_add(
                        inf.subframes.iter().map(|s| s.raw_data.len() as u64).sum(),
                    );
                } else {
                    total = total.saturating_add((inf.raw_payload_len.max(1)) as u64);
                }
            }
        }
        total = total.saturating_add(
            self.retry_subframes
                .iter()
                .map(|s| s.raw_data.len() as u64)
                .sum(),
        );
        total = total.saturating_add(
            self.streams
                .values()
                .map(StreamState::total_queued_tx_bytes)
                .sum(),
        );
        total
    }

    /// Begin transmitting `FrameType::Disconnect` and move to `LinkState::Disconnecting` (or `Idle`
    /// if no peer is set). Returns `(emit_state, old_peers_to_clear)`.
    fn begin_disconnect_tx_locked(
        &mut self,
        now: MonoTime,
        dial_hz: Option<f64>,
    ) -> (bool, Vec<String>) {
        self.pending_graceful_disconnect = None;
        if let Some(peer) = self.peer_addr.clone() {
            let was_connected = self.link_state == LinkState::Connected;
            self.purge_session_control_tx_locked();
            self.link_state = LinkState::Disconnecting;
            if self.session_id != 0 {
                self.last_disconnected_session = Some((peer.format_call(), self.session_id, now));
            }
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Disconnect, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                eot_id: true,
                ..Default::default()
            }
            .to_u8();
            frame.meta = vec![cbor_kv(
                "id",
                CborValue::Text(format!("DE {} SK", self.local_addr.format_call())),
            )];
            let ctrl_g = self.control_gear;
            let c_hz = self.session_carrier_hz;
            // When tearing down a live Connected session, transmit DISCONNECT immediately
            // (bypassing passive passband BUSY, waiting only for any active OHF burst);
            // when canceling an unestablished Connecting attempt, keep LBT BUSY active.
            let id = self.queue_control_tx_with_reply_locked(
                frame,
                ctrl_g,
                c_hz,
                was_connected,
                false,
                dial_hz,
            );
            if let Some(item) = self.pending_control_tx.iter_mut().find(|c| c.id == id) {
                item.ends_disconnect = true;
            }
            self.in_flight = None;
            (false, Vec::new())
        } else if self.link_state != LinkState::Idle {
            let op = self.finish_disconnect_to_idle_locked();
            (true, op)
        } else {
            (false, Vec::new())
        }
    }

    fn finish_disconnect_to_idle_locked(&mut self) -> Vec<String> {
        let old_p = self.reset_session_state_locked(false);
        self.purge_session_control_tx_locked();
        self.link_state = LinkState::Idle;
        self.peer_addr = None;
        self.active_called_addr = None;
        self.connect_originator.clear();
        self.session_carrier_hz = USB_CARRIER_HZ as f64;
        self.restore_base_narrow_mode_locked();
        self.id_tracker.clear_pending_id();
        self.id_retry_after = None;
        old_p
    }

    /// Queue the end-of-communication station ID (47 CFR § 97.119(a)) this session still owes:
    /// audio CW ID when enabled, else an EOT `ID_FRAME` marked `ends_disconnect`. Returns `false`
    /// when no ID is owed or TX is held. Must run while `peer_addr` / `session_id` / `connect_originator`
    /// are still set. CW uses the `peer_disconnect` reason so it waits for a clear channel (bounded by its TTL).
    fn queue_eot_id_locked(&mut self, now: MonoTime, cw_delay_sec: f64, dial_hz: Option<f64>) -> bool {
        if self.tx_hold {
            return false;
        }
        if self.cw_id_enabled {
            if self.session_had_tx || self.id_tracker.id_due_eot() {
                self.queue_cw_id_locked(now, "peer_disconnect", "", cw_delay_sec, DISCONNECT_MAX_HOLD_SEC);
                return true;
            }
            return false;
        }
        if !self.id_tracker.id_due_eot() {
            return false;
        }
        let dst = self
            .peer_addr
            .clone()
            .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
        let is_reply = self.connect_originator == "remote";
        let seq = self.alloc_seq();
        let mut id_f = L2Frame::new(FrameType::IdFrame, self.local_addr.clone(), dst);
        id_f.seq = seq;
        id_f.session_id = self.session_id;
        id_f.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        id_f.meta = vec![cbor_kv(
            "id",
            CborValue::Text(format!("DE {} 73", self.local_addr.format_call())),
        )];
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        // Session-bound so the end-of-contact ID transmits immediately after the RX turnaround
        // guard (waiting only for any active OHF burst), never 16-30 s later on top of a new station.
        let id = self.queue_control_tx_with_reply_locked(id_f, ctrl_g, c_hz, true, is_reply, dial_hz);
        if let Some(item) = self.pending_control_tx.iter_mut().find(|c| c.id == id) {
            item.ends_disconnect = true;
        }
        true
    }

    /// End the session. When an end-of-communication ID is owed, send it first: stay in
    /// `Disconnecting` (peer already cleared) until it goes out, is dropped or expires, so a
    /// shared-radio host does not see DISCONNECTED while PTT is still about to key.
    fn end_session_after_eot_locked(
        &mut self,
        now: MonoTime,
        cw_delay_sec: f64,
        dial_hz: Option<f64>,
    ) -> Vec<String> {
        self.purge_session_control_tx_locked();
        if self.queue_eot_id_locked(now, cw_delay_sec, dial_hz) {
            let old_p = self.reset_session_state_locked(false);
            self.link_state = LinkState::Disconnecting;
            self.peer_addr = None;
            self.active_called_addr = None;
            self.connect_originator.clear();
            // Keep `session_carrier_hz` until `finish_disconnect_to_idle_locked` so EOT CW ID
            // and own-slot burst checks stay anchored to the session's actual narrow slot.
            old_p
        } else {
            self.finish_disconnect_to_idle_locked()
        }
    }

    fn queue_cw_id_locked(&mut self, now: MonoTime, reason: &str, text: &str, delay_sec: f64, ttl_sec: f64) {
        let trimmed = text.trim();
        let msg = if trimmed.is_empty() {
            let cs = self.local_addr.format_call();
            cw_callsign_text(&cs, "DE").unwrap_or(cs)
        } else {
            trimmed.to_ascii_uppercase()
        };
        let not_before = now + Duration::from_secs_f64(delay_sec.max(0.0));
        let expires = not_before + Duration::from_secs_f64(ttl_sec.max(2.0));
        let ends_disconnect = reason == "disconnect"
            || reason == "peer_disconnect"
            || self.pending_cw_id.as_ref().is_some_and(|c| c.ends_disconnect);
        self.pending_cw_id = Some(PendingCwId {
            reason: reason.to_owned(),
            text: msg,
            not_before,
            expires,
            ends_disconnect,
        });
    }

    fn queue_control_tx_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        carrier_hz: f64,
        session_bound: bool,
        dial_hz: Option<f64>,
    ) {
        self.queue_control_tx_with_reply_locked(
            frame,
            gear_id,
            carrier_hz,
            session_bound,
            false,
            dial_hz,
        );
    }

    fn queue_control_tx_with_reply_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        carrier_hz: f64,
        session_bound: bool,
        is_interrogation_reply: bool,
        dial_hz: Option<f64>,
    ) -> u64 {
        let id = self.alloc_item_id();
        let item = PendingControl {
            id,
            frame,
            gear_id,
            carrier_hz,
            session_bound,
            is_interrogation_reply,
            expect_peer_followup: false,
            ends_disconnect: false,
            is_periodic_id: false,
            short_sack: None,
            held_since: None,
            ctx_dial_hz: dial_hz,
            ctx_ignore_busy: self.ignore_busy,
            ctx_narrow: self.narrow_only,
        };
        self.pending_control_tx.push(item);
        self.tx_event_seq += 1;
        id
    }

    fn reset_wide_acm_locked(&mut self) {
        self.acm = AcmController::new(
            self.init_initial_gear,
            self.init_min_gear,
            self.init_max_gear,
            true,
            false,
            0.35,
        )
        .with_mode(self.acm_mode);
        self.acm.set_extended_wide(self.peer_wide_g1h);
        // Only the 500 Hz `N*` gears are invalid on the wide ladder. G0 is a valid wide control
        // gear (startup and Python keep it), even though `GearId::is_narrow()` counts it as narrow.
        self.control_gear =
            if self.init_control_gear != GearId::G0 && self.init_control_gear.is_narrow() {
                GearId::G1
            } else {
                self.init_control_gear
            };
        self.rx_channel_tracker.reset();
        self.last_ml_decision = None;
    }

    /// Count from the end of a `QSY_REQ` transmission, not from when it was queued: an N1 / G0
    /// frame takes 5-10 s on air and may wait behind LBT/BUSY first, so a timer armed at queue time
    /// could queue the retry behind the first REQ and key over the peer's `QSY_ACK` (PR #92 review).
    /// The deadline is also kept at least one retry interval past the last REQ, so the peer always
    /// gets a full turnaround to answer it.
    fn rearm_qsy_proposal_after_req_tx_locked(&mut self, req_qid: Option<u16>, now: MonoTime) {
        let (retry_sec, _) = qsy_proposal_timing(self.control_gear);
        if let QsyState::Proposing {
            qid,
            next_retry_at,
            deadline,
            ..
        } = &mut self.qsy_state
        {
            if let Some(rq) = req_qid {
                if rq != *qid {
                    return;
                }
            }
            let after = now + Duration::from_secs_f64(retry_sec);
            if *next_retry_at < after {
                *next_retry_at = after;
            }
            if *deadline < after {
                *deadline = after;
            }
        }
    }

    fn qsy_req_still_queued_locked(&self) -> bool {
        self.pending_control_tx
            .iter()
            .any(|c| c.frame.ftype == FrameType::QsyReq && c.frame.session_id == self.session_id)
    }

    fn configured_narrow_max_gear(&self) -> GearId {
        if self.init_max_gear.is_narrow() {
            self.init_max_gear
        } else {
            GearId::N3
        }
    }

    fn new_narrow_acm_locked(&self, extended_narrow: bool) -> AcmController {
        let mut acm = AcmController::new(
            GearId::N1,
            GearId::G0,
            self.configured_narrow_max_gear(),
            true,
            true,
            0.35,
        )
        .with_mode(self.acm_mode);
        acm.set_extended_narrow(extended_narrow);
        acm
    }

    fn apply_qsy_narrow_locked(&mut self, narrow: bool) {
        if self.narrow_locked {
            return;
        }
        if narrow != self.narrow_only {
            self.narrow_only = narrow;
            if narrow {
                self.acm = self.new_narrow_acm_locked(self.peer_narrow_v2);
                self.control_gear = GearId::N1;
                self.rx_channel_tracker.reset();
                self.last_ml_decision = None;
                if self.in_flight.is_some() {
                    self.rechunk_in_flight_for_current_gear_locked();
                }
            } else {
                self.reset_wide_acm_locked();
                // Keep `session_carrier_hz`: wide TX always runs at 1500 Hz (`transmit_wire`), and
                // the narrow slot must survive a wide excursion so a QSY rollback (or narrowing
                // again) lands back on the operator's slot, e.g. 600 Hz at a segment edge.
            }
        }
    }

    /// Queue a `QSY_ACK` to the session peer; returns the control item id (0 if no peer).
    #[allow(clippy::too_many_arguments)]
    fn queue_qsy_ack_locked(
        &mut self,
        qid: u16,
        stage: QsyAckStage,
        ok: bool,
        freq_hz: u64,
        reason: &str,
        session_bound: bool,
        dial_hz: Option<f64>,
    ) -> u64 {
        let Some(peer_addr) = self.peer_addr.clone() else {
            return 0;
        };
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::QsyAck, self.session_local_addr(), peer_addr);
        frame.seq = seq;
        frame.session_id = self.session_id;
        frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
            qid,
            ok,
            stage,
            freq_hz,
            reason: reason.to_owned(),
        });
        let ctrl_g = self.control_gear;
        let c_hz = self.session_carrier_hz;
        self.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, session_bound, false, dial_hz)
    }

    fn alloc_qsy_qid(&mut self) -> u16 {
        let q = self.next_qsy_qid.max(1);
        self.next_qsy_qid = q.wrapping_add(1).max(1);
        q
    }

    fn set_in_flight_locked(
        &mut self,
        frame: L2Frame,
        gear_id: GearId,
        raw_payload_len: usize,
        raw_data: Vec<u8>,
        was_fin: bool,
        subframes: Option<Vec<SubframeState>>,
    ) {
        let wire = pack_l2_frame(&frame).unwrap_or_default();
        let (subs, total_raw, raw_d, fin_f) = if let Some(s) = subframes {
            let tot: usize = s.iter().map(|sf| sf.raw_data.len()).sum();
            let rd = if s.len() == 1 {
                s[0].raw_data.clone()
            } else {
                Vec::new()
            };
            let ff = if s.len() == 1 {
                s[0].was_fin
            } else {
                s.iter().any(|sf| sf.was_fin)
            };
            (s, tot, rd, ff)
        } else if frame.ftype == FrameType::Data && !raw_data.is_empty() {
            let sf = SubframeState {
                stream_id: frame.stream_id,
                stream_offset: frame.stream_offset as u64,
                raw_data: raw_data.clone(),
                was_fin,
                urgent: frame.is_urgent(),
                epoch: frame.tx_epoch(),
            };
            let tot = if raw_payload_len > 0 {
                raw_payload_len
            } else {
                raw_data.len()
            };
            (vec![sf], tot, raw_data, was_fin)
        } else {
            (Vec::new(), raw_payload_len, raw_data, was_fin)
        };

        let init_retry_timeout = if frame.ftype == FrameType::Connect
            && self.link_state == LinkState::Connecting
        {
            let cap = if gear_id.is_narrow() || gear_id == GearId::G0 {
                CONNECT_RETRY_NARROW_OR_ROBUST_SEC
            } else {
                CONNECT_RETRY_WIDE_SEC
            };
            self.ack_timeout_sec.min(cap)
        } else {
            self.ack_timeout_sec
        };

        self.in_flight = Some(InFlightFrame {
            seq: frame.seq,
            frame,
            wire_bytes: wire,
            gear_id,
            rv: 0,
            attempts: 0,
            last_tx_time: None,
            raw_payload_len: total_raw,
            raw_data: raw_d,
            was_fin: fin_f,
            subframes: subs,
            nack_ready: false,
            peer_has_rv0: false,
            had_harq_nack: false,
            blocked_until: None,
            blocked_since: None,
            is_probe: false,
            retry_timeout_sec: init_retry_timeout,
        });
    }

    /// Compute the ACK-timeout wait before retrying a frame.
    ///
    /// Uses a shorter scanning-gateway cadence on outbound `CONNECT` frames so 3–4 s Winlink /
    /// BPQ32 scanners catch a preamble before stepping off frequency, and deterministic
    /// caller-vs-responder separation + small random jitter on connected DATA/DATA_BURST frames
    /// so two stations that collide once in half-duplex never stay locked in repeated synchronized
    /// collisions (zero impact when SACKs arrive normally).
    fn compute_retry_timeout_locked(
        &mut self,
        is_data_like: bool,
        is_probe: bool,
        is_connect: bool,
        tx_gear: GearId,
    ) -> f64 {
        let base = self.ack_timeout_sec;
        if is_connect && self.link_state == LinkState::Connecting {
            let cap = if tx_gear.is_narrow() || tx_gear == GearId::G0 {
                CONNECT_RETRY_NARROW_OR_ROBUST_SEC
            } else {
                CONNECT_RETRY_WIDE_SEC
            };
            return base.min(cap);
        }
        if !is_data_like || is_probe || self.link_state != LinkState::Connected {
            return base;
        }
        let is_caller = self.connect_originator == "local";
        if is_caller {
            base
        } else {
            base + 0.30 * base + self.rng.gen_uniform(0.0, 0.20 * base)
        }
    }

    fn compress_subframe_locked(&self, sf: &SubframeState) -> (Vec<u8>, u8) {
        let compressible = self
            .streams
            .get(&sf.stream_id)
            .map(|s| s.compressible)
            .unwrap_or(true);
        if compressible {
            compress_payload(&sf.raw_data, self.peer_supports_zstd, 4)
        } else {
            (sf.raw_data.clone(), COMP_NONE)
        }
    }

    fn can_share_burst(chosen: &[SubframeState], stream_id: u8, epoch: u8) -> bool {
        for sf in chosen {
            if sf.stream_id == stream_id {
                if sf.epoch != epoch {
                    return false;
                }
            } else if SOLO_STREAM_IDS.contains(&sf.stream_id)
                || SOLO_STREAM_IDS.contains(&stream_id)
            {
                return false;
            }
        }
        true
    }

    fn pick_next_data_frame_locked(&mut self) -> Option<(L2Frame, GearId, Vec<SubframeState>)> {
        if self.link_state != LinkState::Connected {
            return None;
        }
        self.promote_pending_transfers_locked();
        let peer = self.peer_addr.clone()?;
        let gear = self.acm.current_gear();
        let max_raw = gear.max_chunk_bytes;
        let peer_fast = self
            .peer_capabilities
            .iter()
            .any(|c| c == CAP_FAST_TURN);
        let mut max_subs = self
            .acm
            .effective_max_subframes(!self.retry_subframes.is_empty())
            .clamp(1, MAX_BURST_SUBFRAMES);
        // Legacy v0.5/v0.6 peers without progressive SRO tracking cap safe burst length near
        // <= 7 s on high-SRO USB soundcards: keep legacy peer bursts modest while unlocking full
        // steady bursts with v0.6.2+ peers advertising FLAG_FAST_TURN.
        if !peer_fast && !self.narrow_only {
            max_subs = max_subs.min(gear.max_subframes + 2);
        }
        // Zero-byte 2-bit reverse-SACK gear hint stamped into unused DATA/DATA_BURST `flags`
        // bits 5..6 (`rv` field) for v0.6.2+ (`FLAG_FAST_TURN`) wide peers so asymmetric paths
        // know what SACK gear can reach us cleanly without guessing from their forward path SNR.
        // Never stamp a stale pre-fade hint while experiencing link timeouts.
        let reverse_sack_hint: u8 = if peer_fast
            && !self.narrow_only
            && self.consecutive_link_timeouts == 0
        {
            match self.last_peer_rx_wide_snr_db {
                None => 0,
                Some(w_snr) => {
                    if self.last_peer_rx_tau_ms >= 3.25 || w_snr < 0.0 {
                        1
                    } else if w_snr >= 12.0
                        && self.last_peer_rx_coh >= 0.65
                        && self.last_peer_rx_tau_ms < 2.0
                    {
                        3
                    } else {
                        2
                    }
                }
            }
        } else {
            0
        };

        // 1. Strict preemption: URGENT selective-retry subframe first
        if let Some(idx) = self.retry_subframes.iter().position(|sf| sf.urgent) {
            let mut sf = self.retry_subframes.remove(idx);
            if sf.raw_data.len() > max_raw {
                let tail = SubframeState {
                    stream_id: sf.stream_id,
                    stream_offset: sf.stream_offset + max_raw as u64,
                    raw_data: sf.raw_data[max_raw..].to_vec(),
                    was_fin: sf.was_fin,
                    urgent: true,
                    epoch: sf.epoch,
                };
                sf.raw_data.truncate(max_raw);
                sf.was_fin = false;
                self.retry_subframes.insert(idx, tail);
            }
            let (comp_bytes, alg) = self.compress_subframe_locked(&sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sf.stream_id;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin: sf.was_fin,
                urgent: true,
                rv: reverse_sack_hint,
                tx_epoch: sf.epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = sf.stream_offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, vec![sf]));
        }

        // 2. Strict preemption: URGENT live stream data -> immediate single DATA
        let urgent_sid = self
            .streams
            .values()
            .filter(|s| s.urgent && !s.tx_buf.is_empty())
            .map(|s| s.stream_id)
            .min();
        if let Some(sid) = urgent_sid {
            let (raw_chunk, fin, offset, epoch) = {
                let st = self.streams.get_mut(&sid).unwrap();
                let take = st.tx_buf.len().min(max_raw);
                let chunk: Vec<u8> = st.tx_buf.drain(..take).collect();
                let fin = st.tx_closed && st.tx_buf.is_empty();
                let off = st.tx_offset;
                st.tx_offset += chunk.len() as u64;
                (chunk, fin, off, st.tx_epoch)
            };
            self.bytes_tx_app += raw_chunk.len() as u64;
            let sf = SubframeState {
                stream_id: sid,
                stream_offset: offset,
                raw_data: raw_chunk,
                was_fin: fin,
                urgent: true,
                epoch,
            };
            let (comp_bytes, alg) = self.compress_subframe_locked(&sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sid;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin,
                urgent: true,
                rv: reverse_sack_hint,
                tx_epoch: epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, vec![sf]));
        }

        // 3. Bulk streams + selective retries: pack up to max_subs subframes into DATA or DATA_BURST
        let mut chosen: Vec<SubframeState> = Vec::new();
        while chosen.len() < max_subs {
            if let Some(first) = self.retry_subframes.first() {
                if !Self::can_share_burst(&chosen, first.stream_id, first.epoch) {
                    break;
                }
                let mut sf = self.retry_subframes.remove(0);
                if sf.raw_data.len() > max_raw {
                    let tail = SubframeState {
                        stream_id: sf.stream_id,
                        stream_offset: sf.stream_offset + max_raw as u64,
                        raw_data: sf.raw_data[max_raw..].to_vec(),
                        was_fin: sf.was_fin,
                        urgent: sf.urgent,
                        epoch: sf.epoch,
                    };
                    sf.raw_data.truncate(max_raw);
                    sf.was_fin = false;
                    self.retry_subframes.insert(0, tail);
                }
                chosen.push(sf);
                continue;
            }

            let bulk_sid = self
                .streams
                .values()
                .filter(|s| {
                    !s.urgent
                        && !s.tx_buf.is_empty()
                        && Self::can_share_burst(&chosen, s.stream_id, s.tx_epoch)
                })
                .map(|s| s.stream_id)
                .min();
            let Some(sid) = bulk_sid else {
                break;
            };
            let (raw_chunk, fin, offset, epoch) = {
                let st = self.streams.get_mut(&sid).unwrap();
                let take = st.tx_buf.len().min(max_raw);
                let chunk: Vec<u8> = st.tx_buf.drain(..take).collect();
                let fin = st.tx_closed && st.tx_buf.is_empty();
                let off = st.tx_offset;
                st.tx_offset += chunk.len() as u64;
                (chunk, fin, off, st.tx_epoch)
            };
            self.bytes_tx_app += raw_chunk.len() as u64;
            chosen.push(SubframeState {
                stream_id: sid,
                stream_offset: offset,
                raw_data: raw_chunk,
                was_fin: fin,
                urgent: false,
                epoch,
            });
        }

        if chosen.is_empty() {
            return None;
        }

        if chosen.len() == 1 {
            let sf = &chosen[0];
            let (comp_bytes, alg) = self.compress_subframe_locked(sf);
            let seq = self.alloc_seq();
            let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer);
            frame.seq = seq;
            frame.stream_id = sf.stream_id;
            frame.session_id = self.session_id;
            frame.flags = FrameFlags {
                comp_alg: alg,
                fin: sf.was_fin,
                urgent: sf.urgent,
                rv: reverse_sack_hint,
                tx_epoch: sf.epoch,
                ..Default::default()
            }
            .to_u8();
            frame.stream_offset = sf.stream_offset as u32;
            frame.payload = comp_bytes;
            return Some((frame, gear.gear_id, chosen));
        }

        let wire_subs: Vec<SubFrame> = chosen
            .iter()
            .map(|sf| {
                let (comp_bytes, alg) = self.compress_subframe_locked(sf);
                SubFrame {
                    stream_id: sf.stream_id,
                    flags: FrameFlags {
                        comp_alg: alg,
                        fin: sf.was_fin,
                        urgent: sf.urgent,
                        tx_epoch: sf.epoch,
                        ..Default::default()
                    }
                    .to_u8(),
                    stream_offset: sf.stream_offset as u32,
                    payload: comp_bytes,
                }
            })
            .collect();
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::DataBurst, self.session_local_addr(), peer);
        frame.seq = seq;
        frame.stream_id = chosen[0].stream_id;
        frame.session_id = self.session_id;
        // Top-level DATA_BURST flags do not carry tx_epoch (each SubFrame carries its own), so
        // bit 0x80 safely advertises 500 Hz narrow mode for #110/#134 implicit CONNECT promotion.
        frame.flags = FrameFlags {
            rv: reverse_sack_hint,
            narrow: self.narrow_only,
            ..Default::default()
        }
        .to_u8();
        frame.subframes = wire_subs;
        Some((frame, gear.gear_id, chosen))
    }

    /// Remove every pending (in-flight or retry) piece of `stream_id` from the TX path after an
    /// abort. A DATA frame on the stream is dropped; a mixed DATA_BURST keeps its other streams'
    /// subframes by moving them to the front of `retry_subframes` so they are re-packed without
    /// the aborted data. Returns whether anything was removed.
    fn purge_stream_tx_locked(&mut self, stream_id: u8) -> bool {
        let before_retries = self.retry_subframes.len();
        self.retry_subframes.retain(|sf| sf.stream_id != stream_id);
        for (_, _, subs) in &mut self.recent_rechunked_seqs {
            subs.retain(|sf| sf.stream_id != stream_id);
        }
        self.recent_rechunked_seqs.retain(|(_, _, subs)| !subs.is_empty());
        let mut removed = self.retry_subframes.len() != before_retries;
        let hit = self.in_flight.as_ref().is_some_and(|inf| match inf.frame.ftype {
            FrameType::Data => inf.frame.stream_id == stream_id,
            FrameType::DataBurst => inf.subframes.iter().any(|sf| sf.stream_id == stream_id),
            _ => false,
        });
        if hit {
            let inf = self.in_flight.take().expect("in_flight checked above");
            let mut keep: Vec<SubframeState> = inf
                .subframes
                .into_iter()
                .filter(|sf| sf.stream_id != stream_id)
                .collect();
            if !keep.is_empty() {
                keep.append(&mut self.retry_subframes);
                self.retry_subframes = keep;
            }
            removed = true;
        }
        removed
    }

    /// If the session is now 500 Hz narrow (`narrow_only == true`) while a wide-gear DATA /
    /// DATA_BURST is still in flight, abandon that wide HARQ frame (moving its unacked subframes
    /// back into `retry_subframes` and recording its seq for late-ACK recovery) so the next TX
    /// re-chunks at the active narrow gear with a fresh `seq` and RV0 (#136).
    fn requeue_wide_in_flight_for_narrow_locked(&mut self) -> bool {
        if !self.narrow_only {
            return false;
        }
        let Some(inf) = self.in_flight.as_ref() else {
            return false;
        };
        if !inf.gear_id.is_wide() {
            return false;
        }
        let inf = inf.clone();
        let mut subs = inf.subframes;
        if subs.is_empty() && !inf.raw_data.is_empty() && inf.frame.ftype == FrameType::Data {
            subs.push(SubframeState {
                stream_id: inf.frame.stream_id,
                stream_offset: inf.frame.stream_offset as u64,
                raw_data: inf.raw_data,
                was_fin: inf.was_fin,
                urgent: inf.frame.is_urgent(),
                epoch: inf.frame.tx_epoch(),
            });
        }
        if subs.is_empty() {
            return false;
        }
        if self.recent_rechunked_seqs.len() >= 4 {
            self.recent_rechunked_seqs.pop_front();
        }
        self.recent_rechunked_seqs
            .push_back((inf.seq, inf.gear_id, subs.clone()));
        subs.append(&mut self.retry_subframes);
        self.retry_subframes = subs;
        self.in_flight = None;
        true
    }

    fn rechunk_in_flight_for_current_gear_locked(&mut self) -> bool {
        let Some(inf) = self.in_flight.clone() else {
            return false;
        };
        let mut subs = inf.subframes;
        if subs.is_empty() && !inf.raw_data.is_empty() && inf.frame.ftype == FrameType::Data {
            subs.push(SubframeState {
                stream_id: inf.frame.stream_id,
                stream_offset: inf.frame.stream_offset as u64,
                raw_data: inf.raw_data,
                was_fin: inf.was_fin,
                urgent: inf.frame.is_urgent(),
                epoch: inf.frame.tx_epoch(),
            });
        }
        if subs.is_empty() {
            return false;
        }
        if self.recent_rechunked_seqs.len() >= 4 {
            self.recent_rechunked_seqs.pop_front();
        }
        self.recent_rechunked_seqs
            .push_back((inf.seq, inf.gear_id, subs.clone()));
        subs.append(&mut self.retry_subframes);
        self.retry_subframes = subs;
        self.in_flight = None;
        if let Some((frm, g, chosen)) = self.pick_next_data_frame_locked() {
            self.set_in_flight_locked(frm, g, 0, Vec::new(), false, Some(chosen));
            true
        } else {
            false
        }
    }

    fn subtract_acked_ranges(
        subs: Vec<SubframeState>,
        ranges: &[(u8, u8, u64, u64)],
    ) -> (Vec<SubframeState>, bool) {
        let mut out = Vec::with_capacity(subs.len());
        let mut changed = false;
        for mut sf in subs {
            let mut drop_sf = false;
            for &(sid, ep, a_s, a_e) in ranges {
                if sf.stream_id != sid || sf.epoch != ep {
                    continue;
                }
                let s = sf.stream_offset;
                let e = s + sf.raw_data.len() as u64;
                if a_s <= s && a_e >= e {
                    drop_sf = true;
                    changed = true;
                    break;
                } else if a_s <= s && a_e > s && a_e < e {
                    let cut = (a_e - s) as usize;
                    sf.raw_data.drain(..cut);
                    sf.stream_offset = a_e;
                    changed = true;
                } else if a_s > s && a_s < e && a_e >= e {
                    let keep = (a_s - s) as usize;
                    sf.raw_data.truncate(keep);
                    sf.was_fin = false;
                    changed = true;
                }
            }
            if !drop_sf {
                out.push(sf);
            }
        }
        (out, changed)
    }

    /// Apply a late `ok=true` SACK matching a recently re-chunked/abandoned `seq`: advances
    /// `tx_acked_offset`, strips already-ACKed byte ranges from `in_flight` and `retry_subframes`,
    /// and returns `(old_gear, old_seq)` if matched.
    fn apply_late_rechunk_sack_locked(&mut self, ack_seq: u16) -> Option<GearId> {
        let pos = self
            .recent_rechunked_seqs
            .iter()
            .position(|(s, _, _)| *s == ack_seq)?;
        let (_, old_gear, old_subs) = self.recent_rechunked_seqs.remove(pos)?;
        let mut ranges: Vec<(u8, u8, u64, u64)> = Vec::new();
        for sf in &old_subs {
            if let Some(s) = self.streams.get_mut(&sf.stream_id) {
                if s.tx_epoch == sf.epoch {
                    let start = sf.stream_offset;
                    let end = start + sf.raw_data.len() as u64;
                    s.tx_acked_offset = s.tx_acked_offset.max(end);
                    ranges.push((sf.stream_id, sf.epoch, start, end));
                }
            }
        }
        if ranges.is_empty() {
            return Some(old_gear);
        }
        let retries = std::mem::take(&mut self.retry_subframes);
        let (new_retries, _) = Self::subtract_acked_ranges(retries, &ranges);
        self.retry_subframes = new_retries;
        if let Some(inf) = self.in_flight.clone() {
            let inf_subs = if !inf.subframes.is_empty() {
                inf.subframes
            } else if !inf.raw_data.is_empty() && inf.frame.ftype == FrameType::Data {
                vec![SubframeState {
                    stream_id: inf.frame.stream_id,
                    stream_offset: inf.frame.stream_offset as u64,
                    raw_data: inf.raw_data,
                    was_fin: inf.was_fin,
                    urgent: inf.frame.is_urgent(),
                    epoch: inf.frame.tx_epoch(),
                }]
            } else {
                Vec::new()
            };
            if !inf_subs.is_empty() {
                let (mut rem_subs, changed) = Self::subtract_acked_ranges(inf_subs, &ranges);
                if changed {
                    self.in_flight = None;
                    if !rem_subs.is_empty() {
                        rem_subs.append(&mut self.retry_subframes);
                        self.retry_subframes = rem_subs;
                    }
                }
            }
        }
        self.consecutive_link_timeouts = 0;
        Some(old_gear)
    }

    fn probe_silent_peer_locked(&mut self, now: MonoTime) -> (bool, Option<String>) {
        if self.link_state != LinkState::Connected || !self.qsy_state.is_idle() {
            return (false, None);
        }
        let Some(peer) = self.peer_addr.clone() else {
            return (false, None);
        };
        if let Some(inf) = &self.in_flight {
            return (inf.is_probe, None);
        }
        let silent_sec = self
            .last_peer_rx_mono
            .map(|t| now.saturating_duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        if silent_sec < PEER_SILENT_PROBE_SEC {
            return (false, None);
        }
        if !self.retry_subframes.is_empty()
            || self.streams.values().any(StreamState::has_tx_data)
        {
            return (false, None);
        }
        let seq = self.alloc_seq();
        let mut frame = L2Frame::new(FrameType::Data, self.session_local_addr(), peer.clone());
        frame.seq = seq;
        frame.stream_id = StreamId::RawCq as u8;
        frame.session_id = self.session_id;
        let ctrl_g = self.control_gear;
        self.set_in_flight_locked(frame, ctrl_g, 0, Vec::new(), false, None);
        if let Some(inf) = self.in_flight.as_mut() {
            inf.is_probe = true;
        }
        let msg = format!(
            "[L2] {} silent — probing before accepting other callers",
            peer.format_call()
        );
        (true, Some(msg))
    }

    #[allow(clippy::too_many_arguments)]
    fn deliver_stream_subframe_locked(
        &mut self,
        seq: u16,
        sub_idx: i16,
        stream_id: u8,
        stream_offset: u64,
        payload: &[u8],
        comp_alg: u8,
        is_fin: bool,
        is_urgent: bool,
        tx_epoch: u8,
    ) -> Vec<(u8, u64, Vec<u8>, bool)> {
        let dedup_key = (seq, sub_idx);
        if self.rx_delivered_seqs.contains(&dedup_key) {
            return Vec::new();
        }
        let Ok(mut raw_data) = decompress_payload(payload, comp_alg) else {
            return Vec::new();
        };
        self.rx_delivered_seqs.push_back(dedup_key);
        if self.rx_delivered_seqs.len() > 1024 {
            while self.rx_delivered_seqs.len() > 512 {
                self.rx_delivered_seqs.pop_front();
            }
        }

        if !self.streams.contains_key(&stream_id) {
            self.open_stream_locked(stream_id, "", true, is_urgent, 0);
        }
        let st = self.streams.get_mut(&stream_id).unwrap();
        let mut off = stream_offset;
        let ep = tx_epoch & 1;
        // A different epoch on an open stream means the sender aborted the transfer and restarted
        // (and its abort frame was lost): the sender only flips its epoch after the previous
        // transfer was fully acknowledged (we are then closed) or after an abort.
        if st.rx_closed || ep != st.rx_epoch {
            if st.rx_closed && ep == st.rx_epoch {
                return Vec::new();
            }
            st.rx_offset = 0;
            st.rx_closed = false;
            st.rx_aborted = false;
            st.rx_fin_offset = None;
            st.rx_ooo.clear();
            st.rx_epoch = ep;
            // Receiving data on `ep` proves the peer already moved to that epoch, so stop retrying
            // any pending RX abort asking for `ep` (even if the peer's SACK for it was lost).
            self.unacked_aborts.retain(|u| {
                !(u.frame.stream_id == stream_id
                    && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx")
                    && u.frame.meta_get("epoch").and_then(cbor_as_i64) == Some(i64::from(ep)))
            });
        }

        if is_fin {
            let fin_end = off + raw_data.len() as u64;
            st.rx_fin_offset = Some(st.rx_fin_offset.map_or(fin_end, |prev| prev.max(fin_end)));
        }

        if off < st.rx_offset {
            let skip = (st.rx_offset - off) as usize;
            if (skip < raw_data.len()) || (skip == raw_data.len() && !raw_data.is_empty() && is_fin && !st.rx_closed) {
                raw_data.drain(..skip);
                off = st.rx_offset;
            }
        }

        if off >= st.rx_offset && (!raw_data.is_empty() || is_fin) {
            let replace = st
                .rx_ooo
                .get(&off)
                .is_none_or(|prev| raw_data.len() > prev.len());
            if replace {
                let prev_bytes = st.rx_ooo.get(&off).map_or(0, Vec::len);
                let cur_total: usize = st.rx_ooo.values().map(Vec::len).sum();
                let new_total = cur_total.saturating_sub(prev_bytes).saturating_add(raw_data.len());
                if off == st.rx_offset || new_total <= MAX_RX_OOO_BYTES_PER_STREAM {
                    st.rx_ooo.insert(off, raw_data);
                } else {
                    // Already SACKed, so the sender will not resend it: make the loss visible.
                    let msg = format!(
                        "[L2] Stream #{stream_id} out-of-order buffer full ({cur_total} B, cap {MAX_RX_OOO_BYTES_PER_STREAM} B): dropped {} B at offset {off} (expecting {})",
                        raw_data.len(),
                        st.rx_offset
                    );
                    self.deferred_traces.push(msg);
                }
            }
        }

        let mut delivered = Vec::new();
        let mut bytes_delivered: u64 = 0;
        while let Some(chunk) = st.rx_ooo.remove(&st.rx_offset) {
            let cur_off = st.rx_offset;
            st.rx_offset += chunk.len() as u64;
            bytes_delivered += chunk.len() as u64;

            let old_keys: Vec<u64> = st
                .rx_ooo
                .keys()
                .copied()
                .filter(|&o| o < st.rx_offset)
                .collect();
            for old_off in old_keys {
                if let Some(old_buf) = st.rx_ooo.remove(&old_off) {
                    let cut = (st.rx_offset - old_off) as usize;
                    if cut < old_buf.len() {
                        let rest = old_buf[cut..].to_vec();
                        let replace = st
                            .rx_ooo
                            .get(&st.rx_offset)
                            .is_none_or(|prev| rest.len() > prev.len());
                        if replace {
                            st.rx_ooo.insert(st.rx_offset, rest);
                        }
                    }
                }
            }

            let chunk_fin = st.rx_fin_offset.is_some_and(|fe| st.rx_offset >= fe);
            if chunk_fin {
                st.rx_closed = true;
                // A completed transfer is not an aborted one: a retransmit of its final burst
                // (our FIN SACK lost) must get a SACK, never a STREAM_RESUME abort.
                st.rx_aborted = false;
                st.rx_fin_offset = None;
            }
            delivered.push((st.stream_id, cur_off, chunk, chunk_fin));
        }
        self.bytes_rx_app += bytes_delivered;
        delivered
    }

    /// A wide-session `rec_gear` of N1 means nothing to a peer without the N1 bridge (its wide
    /// ladder has no N1, so it would hold its current gear): recommend G0 as before instead.
    /// Likewise, downgrade v0.7 `G1H` to `G1` whenever `!allow_wide_g1h` (legacy peers or
    /// stateless `session_id == 0` `DGRAM` SACKs whose caller capabilities are unknown).
    fn rec_gear_for_peer_locked(
        &self,
        rec: GearId,
        use_narrow: bool,
        allow_narrow_v2: bool,
        allow_wide_g1h: bool,
    ) -> GearId {
        if rec == GearId::N1 && !use_narrow && !self.narrow_only && !self.peer_wide_n1_bridge {
            GearId::G0
        } else if rec == GearId::G1H && !allow_wide_g1h {
            GearId::G1
        } else if rec.is_narrow_v2_ext() && !allow_narrow_v2 {
            match rec {
                GearId::N0 => GearId::G0,
                GearId::N1H => GearId::N1,
                GearId::N2H => GearId::N2,
                GearId::N4 | GearId::N5 => GearId::N3,
                _ => rec,
            }
        } else {
            rec
        }
    }

    /// Step `CONN_ACK` down on a duplicate `CONNECT` when the peer did not hear our prior reply
    /// (e.g., an asymmetric 100 W hunter calling a 5 W QRP POTA activator). Respects `acm.min_idx`
    /// and never uses Phase B `N0` unless the peer advertised `FLAG_NARROW_V2`.
    fn step_down_dup_conn_ack_gear_locked(&self, computed: GearId) -> GearId {
        let Some(prev) = self.last_conn_ack_gear else {
            return computed;
        };
        let mut stepped = if self.narrow_only {
            match prev {
                GearId::G0 | GearId::N0 => GearId::G0,
                GearId::N1 => {
                    if self.peer_narrow_v2 {
                        GearId::N0
                    } else {
                        GearId::G0
                    }
                }
                _ => GearId::N1,
            }
        } else {
            match prev {
                GearId::G0 | GearId::N1 => GearId::G0,
                _ => GearId::N1,
            }
        };
        if crate::acm::gear_profile_for_mode(computed, self.narrow_only).net_bps
            < crate::acm::gear_profile_for_mode(stepped, self.narrow_only).net_bps
        {
            stepped = computed;
        }
        let min_g = self.acm.ladder()[self.acm.min_idx].gear_id;
        match self.acm.index_of(stepped) {
            Some(i) if i >= self.acm.min_idx => stepped,
            _ => min_g,
        }
    }

    #[cfg(test)]
    fn reply_and_rec_gear_locked(
        &self,
        rx: &HarqRxResult,
        use_narrow: bool,
        wide_reply: GearId,
    ) -> (GearId, GearId) {
        self.reply_and_rec_gear_ext_locked(
            rx,
            use_narrow,
            wide_reply,
            use_narrow && self.narrow_only && self.peer_narrow_v2,
        )
    }

    fn reply_and_rec_gear_ext_locked(
        &self,
        rx: &HarqRxResult,
        use_narrow: bool,
        wide_reply: GearId,
        allow_narrow_v2: bool,
    ) -> (GearId, GearId) {
        let mut est = rx.est_snr_db;
        let mut evm = rx.evm_db;
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        if use_narrow {
            if !heard_narrow {
                est += NARROW_SNR_OFFSET_DB;
                evm -= NARROW_SNR_OFFSET_DB;
            }
            if allow_narrow_v2 {
                let rec = recommend_narrow_gear_for_channel_ext(
                    est,
                    Some(evm),
                    rx.delay_spread_ms,
                    true,
                );
                let reply = if est < 5.0 { GearId::G0 } else { GearId::N1 };
                return (reply, rec);
            }
            if est < NARROW_EST_SNR_FOR_N1_DB {
                return (GearId::G0, GearId::G0);
            }
            return (
                GearId::N1,
                recommend_narrow_gear_for_channel(est, Some(evm), rx.delay_spread_ms),
            );
        }
        if heard_narrow {
            // 400-baud narrow burst inside a wide session:
            // - Below N1 threshold: stay in G0 (80 bps).
            // - Between N1 threshold and 7.8 dB narrow SNR (`NARROW_EST_SNR_FOR_G1_DB`, or delay
            //   spread >= 3.25 ms): bridge with 500 Hz N1 (240 bps, 3x faster than G0 with no 7.8 dB
            //   bandwidth dilution). Upshift G0 -> N1 at >= +5.0 dB effSNR; hold an already-clean N1
            //   burst with hysteresis down to N1's +4.0 dB min_snr_db floor.
            // - At >= +7.8 dB narrow SNR with tau_rms < 3.25 ms: step back up into wide G1+.
            if est < NARROW_EST_SNR_FOR_G1_DB || rx.delay_spread_ms >= 3.25 {
                let n1_allowed = self
                    .acm
                    .index_of(GearId::N1)
                    .is_some_and(|i| i >= self.acm.min_idx && i <= self.acm.max_idx);
                if n1_allowed {
                    let heard_n1 = rx.header.as_ref().is_some_and(|h| h.gear_id == GearId::N1);
                    let n_rec =
                        recommend_narrow_gear_for_channel_ext(est, Some(evm), rx.delay_spread_ms, true);
                    if (est >= NARROW_EST_SNR_FOR_N1_DB && !matches!(n_rec, GearId::G0 | GearId::N0))
                        || (heard_n1 && rx.payload_ok && est >= 4.0)
                    {
                        return (GearId::N1, GearId::N1);
                    }
                }
                return (GearId::G0, GearId::G0);
            }
            est -= NARROW_SNR_OFFSET_DB;
            evm += NARROW_SNR_OFFSET_DB;
        }
        (
            wide_reply,
            self.acm.recommend_gear_for_channel(
                est,
                Some(evm),
                rx.delay_spread_ms,
                rx.doppler_coherence,
            ),
        )
    }

    /// Session-aware receiver gear recommendation: updates the causal `RxChannelTracker` and runs
    /// the compiled GBDT (`ml_recommend_gear`) when `acm_mode` is `Shadow` or `Ml`.
    /// Always preserves `reply_gear` (control SACK robustness), Classic's narrow-in-wide bridge,
    /// and bandplan `min_idx..=max_idx`.
    ///
    /// When `allow_ml_upshift_above_classic` is `false` (e.g. `CONNECT` handshake, failed/partial
    /// bursts, or short 1-subframe tails), ML may still hold back conservatively below Classic but
    /// never recommends a higher gear than Classic's SNR/EVM recommendation.
    /// 4-gate receiver-side classifier distinguishing steady flat/groundwave wide channels
    /// (including static SSB transceiver crystal/DSP filter group delay) from Rayleigh fading,
    /// PA clipping, narrow IF filters, impulsive QRN, and in-band CW QRM.
    fn is_wide_channel_steady(
        rx: &HarqRxResult,
        hist: &crate::ml_acm::RxHistorySummary,
        n_obs: usize,
    ) -> bool {
        // Require at least 2 observations before unlocking reduced steady-channel SNR thresholds:
        // burst #1 is typically a low-PAPR G1 CONNECT (~1.5 dB less PA backoff than G3-G7) and
        // has no SNR-volatility history yet, so gating on n_obs >= 2 prevents G1->G4 overshoot
        // on mid-SNR Class AB links (e.g. +18 dB PEP AWGN) and prevents Quiet skywave bursts from
        // false-triggering on handshake.
        if n_obs < 2 || !rx.payload_ok || rx.rv != 0 {
            return false;
        }
        // Gate 1: High temporal coherence (allows real-radio finite-UW Doppler floor <= 0.65 Hz)
        if rx.doppler_coherence < 0.985 || rx.est_doppler_hz > 0.65 {
            return false;
        }
        // Gate 2: Equalizer fidelity (separates flat/SSB groundwave `snr+evm <= 2.2 dB` from
        // Rayleigh notches `3-7 dB`, overdriven PA `+6 dB`, and sharp IF roll-off)
        if !rx.est_snr_db.is_finite()
            || !rx.evm_db.is_finite()
            || rx.evm_db >= -1.0
            || (rx.est_snr_db + rx.evm_db) > 2.2
        {
            return false;
        }
        // Gate 3: Flat center passband (center 1.5 kHz `[3..13]`, safely inside 2.4 kHz SSB roofing
        // filters while still catching 2.2 kHz narrow IF roll-off) & bounded delay spread (< 0.75 ms
        // accommodates real IC-705 / IC-7300 0.25..0.68 ms static SSB DSP filter group delay while
        // Gates 1/2/4 continue rejecting multipath fading).
        // Fail closed if the 16-bin passband profile is missing so narrow IF filters cannot slip through.
        if rx.ch_h_profile_db.len() < 13 {
            return false;
        }
        let mid = &rx.ch_h_profile_db[3..13];
        let lo = mid.iter().copied().fold(f32::INFINITY, f32::min);
        let hi = mid.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        let center_span_db = (hi - lo) as f64;
        if center_span_db > 3.2 || rx.delay_spread_ms >= 0.75 {
            return false;
        }
        // Gate 4: Zero active QRN/CW and low recent SNR volatility
        if rx.blanked_fraction >= 0.005 || rx.cw_notched_bins > 0 {
            return false;
        }
        if hist.snr_std_recent > 1.25 || hist.recent_fail_rate > 0.0 {
            return false;
        }
        true
    }

    fn reply_and_rec_gear_for_session_locked(
        &mut self,
        t_sec: f64,
        rx: &HarqRxResult,
        use_narrow: bool,
        wide_reply: GearId,
        allow_ml_upshift_above_classic: bool,
        is_connect_handshake: bool,
    ) -> (GearId, GearId) {
        let allow_nv2 = use_narrow && self.narrow_only && self.peer_narrow_v2;
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let hist = if !use_narrow && heard_narrow {
            None
        } else {
            Some(self.rx_channel_tracker.observe(t_sec, rx, use_narrow))
        };
        let (reply_gear, classic_rec) = if !use_narrow && !heard_narrow {
            // Only unlock steady-channel wide thresholds when `allow_ml_upshift_above_classic` is
            // true (data/SACK frames, never low-PAPR G1 CONNECT or duplicate CONNECT retries).
            let steady = allow_ml_upshift_above_classic
                && hist
                    .as_ref()
                    .is_some_and(|h| Self::is_wide_channel_steady(rx, h, self.rx_channel_tracker.len()));
            let rec = self.acm.recommend_gear_for_channel_steady(
                rx.est_snr_db,
                Some(rx.evm_db),
                rx.delay_spread_ms,
                rx.doppler_coherence,
                steady,
            );
            (wide_reply, rec)
        } else {
            self.reply_and_rec_gear_ext_locked(rx, use_narrow, wide_reply, allow_nv2)
        };
        if self.acm_mode == AcmMode::Classic {
            self.last_ml_decision = None;
            return (reply_gear, classic_rec);
        }
        if !use_narrow && heard_narrow {
            // Keep Classic's calibrated narrow-in-wide bridge recommendation directly when a wide
            // session hears a 400-baud narrow (`G0`/`N1`) survival burst.
            self.last_ml_decision = None;
            return (reply_gear, classic_rec);
        }
        let hist = hist.expect("observed above for non-narrow-in-wide");
        let (lo, hi) = if use_narrow == self.acm.narrow_only
            && (!use_narrow || allow_nv2 == self.acm.extended_narrow)
            && (use_narrow || !self.acm.extended_wide)
        {
            (self.acm.min_idx, self.acm.max_idx)
        } else if use_narrow {
            if allow_nv2 {
                (0, crate::acm::NARROW_GEAR_LADDER.len() - 1)
            } else {
                (0, crate::acm::NARROW_GEAR_LADDER_LEGACY.len() - 1)
            }
        } else {
            let legacy = &crate::acm::GEAR_LADDER_LEGACY;
            let min_g = self.acm.ladder()[self.acm.min_idx].gear_id;
            let max_g = self.acm.ladder()[self.acm.max_idx].gear_id;
            let map_to_legacy = |g: GearId| -> usize {
                if let Some(i) = legacy.iter().position(|p| p.gear_id == g) {
                    return i;
                }
                let target_snr = crate::acm::gear_profile_for_mode(g, false).min_snr_db;
                legacy
                    .iter()
                    .rposition(|p| p.min_snr_db <= target_snr)
                    .unwrap_or(0)
            };
            let lo_l = map_to_legacy(min_g);
            let hi_l = map_to_legacy(max_g).max(lo_l);
            (lo_l, hi_l)
        };
        let ml_dec = ml_recommend_gear_ext(rx, &hist, use_narrow, allow_nv2, lo, hi);
        self.last_ml_decision = Some(ml_dec);
        let effective_ml_rec = if is_connect_handshake {
            // Initial 1-frame CONNECT handshake (`G1`/`N1` short BPSK probe with zero rolling
            // history): use Classic's calibrated handshake recommendation (avoids out-of-distribution
            // BPSK hard-decision EVM bias on narrow IF filters and high-SNR cold starts), then let
            // ML drive every subsequent DATA_BURST once real multi-subframe telemetry exists.
            classic_rec
        } else if allow_ml_upshift_above_classic {
            ml_dec.rec_gear
        } else {
            let ladder = if use_narrow {
                if allow_nv2 {
                    &crate::acm::NARROW_GEAR_LADDER[..]
                } else {
                    &crate::acm::NARROW_GEAR_LADDER_LEGACY[..]
                }
            } else {
                &crate::acm::GEAR_LADDER[..]
            };
            let ml_i = ladder.iter().position(|g| g.gear_id == ml_dec.rec_gear);
            let cl_i = ladder.iter().position(|g| g.gear_id == classic_rec);
            match (ml_i, cl_i) {
                (Some(mi), Some(ci)) if mi > ci => classic_rec,
                _ => ml_dec.rec_gear,
            }
        };
        match self.acm_mode {
            AcmMode::Ml => (reply_gear, effective_ml_rec),
            AcmMode::Shadow | AcmMode::Classic => (reply_gear, classic_rec),
        }
    }

    fn queued_tx_items_locked(&self, now: MonoTime, lbt_held: bool, conn_held: bool) -> Vec<String> {
        let mut items = Vec::new();
        if lbt_held {
            for d in &self.pending_dgrams_tx {
                items.push(format!(
                    "DGRAM/{} seq={} gear={}",
                    port_name(d.frame.stream_id),
                    d.frame.seq,
                    d.gear_id.as_str()
                ));
            }
            for _ in &self.pending_beacons_tx {
                items.push("BEACON".to_owned());
            }
            for c in &self.pending_control_tx {
                if !c.session_bound {
                    items.push(format!(
                        "{} seq={} gear={}",
                        control_kind(&c.frame),
                        c.frame.seq,
                        c.gear_id.as_str()
                    ));
                }
            }
        }
        // Outbound CONNECT is gated by passive passband BUSY (`lbt_held`); an already-Connected
        // ARQ link (both Wide and Narrow) defers only to an incoming Open-HF burst overlapping its
        // own band (`conn_held`, VARA HF / PACTOR semantics, #62 / #140).
        // Only report the link as held when a frame is actually ready to transmit right now —
        // while we are waiting for our peer's SACK (`in_flight.attempts > 0` and not timed out or
        // NACK-ready) or inside `sack_yield_until`, their incoming SACK is NOT holding our TX.
        let link_held = (lbt_held && self.link_state == LinkState::Connecting)
            || (conn_held && self.link_state == LinkState::Connected);
        let yielding_after_sack = self.sack_yield_until.is_some_and(|t| now < t);
        let link_wants_tx_now = if !self.qsy_state.is_idle() {
            false
        } else if let Some(inf) = self.in_flight.as_ref() {
            if inf.is_probe {
                false
            } else {
                let is_data = matches!(inf.frame.ftype, FrameType::Data | FrameType::DataBurst);
                let blocked = inf.blocked_until.is_some_and(|t| now < t)
                    || (yielding_after_sack && is_data);
                let timed_out = inf.last_tx_time.is_some_and(|t| {
                    now.saturating_duration_since(t).as_secs_f64() >= inf.retry_timeout_sec
                });
                !blocked && (inf.attempts == 0 || inf.nack_ready || timed_out)
            }
        } else {
            !yielding_after_sack
                && (!self.retry_subframes.is_empty()
                    || self.streams.values().any(StreamState::has_tx_data))
        };
        if link_held && link_wants_tx_now {
            let what = self
                .in_flight
                .as_ref()
                .map(|inf| ftype_name(inf.frame.ftype))
                .unwrap_or("DATA");
            let peer_s = self
                .peer_addr
                .as_ref()
                .map(|p| p.format_call())
                .unwrap_or_else(|| "peer".to_owned());
            items.push(format!("{what} (link with {peer_s})"));
        }
        items
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tx_item_locked(
        &mut self,
        state: &str,
        kind: &str,
        seq: u16,
        gear: GearId,
        size: usize,
        reason: &str,
        held_sec: f64,
        dur_sec: Option<f64>,
    ) -> TxHistoryItem {
        let rec = TxHistoryItem {
            utc: Utc::now().format("%H:%M:%SZ").to_string(),
            state: state.to_owned(),
            kind: kind.to_owned(),
            seq,
            gear: gear.as_str().to_owned(),
            bytes: size as u64,
            held_sec: round1(held_sec),
            dur_sec: dur_sec.map(round2),
            reason: reason.to_owned(),
        };
        self.tx_history.push(rec.clone());
        if self.tx_history.len() > 200 {
            let drain = self.tx_history.len() - 200;
            self.tx_history.drain(..drain);
        }
        self.tx_event_seq += 1;
        rec
    }

    fn build_tx_pending_locked(&self, now: MonoTime) -> Vec<TxQueueItem> {
        let mut pending = Vec::new();
        if let Some(active) = &self.active_tx_item {
            pending.push(active.clone());
        }
        for d in &self.pending_dgrams_tx {
            let held = d
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = d.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: format!("DGRAM/{}", port_name(d.frame.stream_id)),
                seq: d.frame.seq,
                gear: d.gear_id.as_str().to_owned(),
                bytes: d.frame.payload.len() as u64,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        for b in &self.pending_beacons_tx {
            let held = b
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = b.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: "BEACON".to_owned(),
                seq: b.seq_num,
                gear: if b.narrow_mode { "G0" } else { "G1" }.to_owned(),
                bytes: 0,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        for c in &self.pending_control_tx {
            let held = c
                .held_since
                .map(|t| now.saturating_duration_since(t).as_secs_f64())
                .unwrap_or(0.0);
            let waiting = c.held_since.is_some();
            let left = if waiting && self.tx_expire_sec > 0.0 {
                Some(round1((self.tx_expire_sec - held).max(0.0)))
            } else {
                None
            };
            pending.push(TxQueueItem {
                kind: control_kind(&c.frame),
                seq: c.frame.seq,
                gear: c.gear_id.as_str().to_owned(),
                bytes: c.frame.payload.len() as u64,
                state: if waiting { "waiting" } else { "queued" }.to_owned(),
                reason: if waiting {
                    if self.tx_hold { "TX Hold" } else { "channel busy" }
                } else {
                    ""
                }
                .to_owned(),
                held_sec: round1(held),
                expires_in_sec: left,
            });
        }
        pending
    }
}

struct EngineCore {
    backend: Arc<dyn L2RigBackend>,
    phy: Mutex<HarqPhyModem>,
    logger: Option<Arc<FieldTrialLogger>>,
    clock: Arc<dyn Clock>,
    tx_quality: TxQualityMonitor,
    state: Mutex<EngineState>,
    callbacks: Mutex<EngineCallbacks>,
    running: AtomicBool,
    stopping: AtomicBool,
}

/// Full Layer 2 half-duplex HF link engine binding `HarqPhyModem` + `L2RigBackend` + Upper-Layer API.
pub struct OpenHFLinkEngine {
    core: Arc<EngineCore>,
    worker: Mutex<Option<JoinHandle<()>>>,
    cal_thread: Mutex<Option<JoinHandle<()>>>,
}

impl OpenHFLinkEngine {
    pub fn new(
        config: EngineConfig,
        backend: Arc<dyn L2RigBackend>,
        phy: Option<HarqPhyModem>,
        logger: Option<Arc<FieldTrialLogger>>,
    ) -> Result<Self, EngineError> {
        Self::new_with_clock(config, backend, phy, logger, Arc::new(WallClock::new()))
    }

    /// Construct a link engine driven by a custom monotonic `Clock` (e.g. `SimClock` for
    /// deterministic virtual-time HF channel simulation).
    pub fn new_with_clock(
        config: EngineConfig,
        backend: Arc<dyn L2RigBackend>,
        phy: Option<HarqPhyModem>,
        logger: Option<Arc<FieldTrialLogger>>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, EngineError> {
        let local_addr = CallsignAddress::parse(&config.callsign)?;
        // 540 s is EngineConfig's default: treat it as "follow the profile's ID interval".
        // Any other value was chosen by the operator (`--id-interval-sec`) and is kept as is,
        // including across live profile switches.
        let id_interval_from_profile = (config.id_interval_sec - 540.0).abs() < 1e-6;
        let effective_id_sec = if id_interval_from_profile {
            profile_id_interval_sec(&config.bandplan_profile)
        } else {
            config.id_interval_sec
        };
        let id_tracker = StationIdTracker::new(&config.callsign, effective_id_sec)?;
        let profile = Arc::new(config.bandplan_profile);
        let enforce_bandplan = config.enforce_bandplan;
        let narrow_only = config.narrow_only;
        let narrow_locked = config.narrow_locked.unwrap_or(narrow_only);
        let unattended = config.unattended;
        let ignore_busy = config.ignore_busy && !unattended;
        let acm_mode = config.acm_mode;
        let busy_ml_mode = match config.busy_ml_mode.trim().to_ascii_lowercase().as_str() {
            "shadow" | "log" | "eval" => "shadow".to_owned(),
            "ml" | "active" | "on" => "ml".to_owned(),
            _ => "classic".to_owned(),
        };
        let acm = AcmController::new(
            config.initial_gear,
            config.min_gear,
            config.max_gear,
            true,
            narrow_only,
            0.35,
        )
        .with_mode(acm_mode);
        let control_gear = if narrow_only && !config.control_gear.is_narrow() {
            GearId::N1
        } else {
            config.control_gear
        };
        let mut rng = match config.deterministic_seed {
            Some(seed) => FastRng { state: seed.max(1) },
            None => FastRng::from_entropy(),
        };
        let next_seq = rng.gen_u16_nonzero();
        let tx_expire_sec = normalize_tx_expire(config.tx_expire_sec);

        let mut st = EngineState {
            local_addr,
            local_aliases: Vec::new(),
            active_called_addr: None,
            capabilities: config.capabilities,
            peer_capabilities: Vec::new(),
            peer_wide_n1_bridge: false,
            peer_narrow_v2: false,
            peer_wide_g1h: false,
            last_conn_ack_gear: None,
            narrow_only,
            base_narrow_only: narrow_only,
            session_forced_narrow: false,
            narrow_locked,
            ohfd_guard_band: None,
            applied_busy_exclude: None,
            unattended,
            ignore_busy,
            profile,
            enforce_bandplan,
            id_interval_from_profile,
            regulatory_blocks: 0,
            last_interrogation_mono: None,
            last_peer_rx_mono: None,
            busy_tx_wait_since: None,
            rx_defer_wait_since: None,
            id_retry_after: None,
            busy_ctx: None,

            init_initial_gear: config.initial_gear,
            init_min_gear: config.min_gear,
            init_max_gear: config.max_gear,
            init_control_gear: config.control_gear,
            acm_mode,
            busy_ml_mode,
            acm,
            rx_channel_tracker: RxChannelTracker::new(),
            last_ml_decision: None,
            control_gear,

            ack_timeout_sec: config.ack_timeout_sec,
            max_harq_attempts: config.max_harq_attempts.max(1),
            max_link_timeouts: config.max_link_timeouts.max(1),
            id_tracker,
            cw_id_enabled: config.cw_id_enabled,
            cw_id_wpm: config.cw_id_wpm,
            cw_id_tone_hz: config.cw_id_tone_hz,
            cw_id_tx_count: 0,
            session_had_tx: false,
            pending_cw_id: None,

            monitor_dgrams: config.monitor_dgrams,
            auto_ack_anycast_dgrams: config.auto_ack_anycast_dgrams,
            dgram_dedup_ttl_sec: config.dgram_dedup_ttl_sec,

            link_state: LinkState::Idle,
            peer_addr: None,
            peer_l1_callsign: None,
            session_id: 0,
            last_disconnect_reason: String::new(),
            connect_originator: String::new(),
            session_carrier_hz: USB_CARRIER_HZ as f64,
            last_connect_seq: None,
            last_conn_ack_reemit_at: None,
            last_sent_sack: None,
            outbound_report_at: None,
            sack_upgrade_blocked_at: None,
            last_peer_rx_wide_snr_db: None,
            last_peer_rx_coh: 1.0,
            last_peer_rx_tau_ms: 0.0,
            peer_sack_hint: 0,
            last_data_ack_seq: None,
            accept_inbound_connects: true,
            peer_supports_zstd: false,
            conn_ack_received: false,

            rng,
            next_seq,
            next_item_id: 0,
            next_tx_transfer_id: 1,
            beacon_seq: 0,
            in_flight: None,
            retry_subframes: Vec::new(),
            recent_rechunked_seqs: VecDeque::new(),
            busy_reply_sent: HashMap::new(),
            last_disconnected_session: None,
            stale_disc_reply_mono: None,
            pending_graceful_disconnect: None,
            consecutive_link_timeouts: 0,
            streams: BTreeMap::new(),
            rx_delivered_seqs: VecDeque::new(),
            pending_control_tx: Vec::new(),
            unacked_aborts: Vec::new(),
            peer_abort_seqs: Vec::new(),
            pending_dgrams_tx: Vec::new(),
            pending_beacons_tx: Vec::new(),

            busy_hold_started: None,
            busy_hold_logged: None,
            busy_hold_items: Vec::new(),
            last_rx_burst_mono: None,
            rx_timeout_defers: 0,
            last_rx_was_hdr_only: false,
            sack_yield_until: None,
            deferred_traces: Vec::new(),

            tx_hold: false,
            tx_expire_sec,
            busy_sensitivity: "normal".to_owned(),
            busy_threshold_offset_db: 0.0,
            tx_history: Vec::new(),
            tx_event_seq: 0,
            active_tx_item: None,
            calibrating_tx: false,
            mac: SharedChannelMac::new(),
            joined_talkgroups: BTreeSet::new(),
            relay_enabled: false,
            relay_tx_count: 0,
            last_auto_relay_mono: None,
            rx_relay_dedup: HashMap::new(),
            last_relayable_msg: None,
            pending_auto_relays: Vec::new(),
            bulletins: BulletinManager::new(),
            qsy_config: config.qsy_config.clone(),
            qsy_state: QsyState::Idle,
            next_qsy_qid: 1,
            last_committed_qsy: None,
            qsy_guard: None,
            qsy_aborted: None,
            cal_mode: None,

            recent_ack_req_dgrams: HashMap::new(),
            pending_ack_dgrams: HashMap::new(),
            rx_dgram_dedup: HashMap::new(),
            heard: HashMap::new(),
            beacon_cfg: BeaconConfig::default(),

            last_rx_snr_db: None,
            last_rx_evm_db: None,
            last_rx_cfo_hz: 0.0,
            last_hum_freq_hz: 0.0,
            last_delay_spread_ms: 0.0,
            last_doppler_coherence: 0.0,
            rx_channel_seq: 0,
            last_rx_doppler_hz: 0.0,
            last_rx_blanked_frac: 0.0,
            last_rx_h_profile_db: Vec::new(),
            last_rx_h_profile_wide: false,
            peer_report_seq: 0,
            last_peer_rx_snr_db: None,
            last_peer_rx_evm_db: None,
            last_peer_tx_gear: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
        };

        if st.busy_ml_mode != "classic" && !backend.request_busy_ml_mode(&st.busy_ml_mode) {
            st.busy_ml_mode = "classic".to_owned();
        }

        Ok(Self {
            core: Arc::new(EngineCore {
                backend,
                phy: Mutex::new(phy.unwrap_or_default()),
                logger,
                clock,
                tx_quality: TxQualityMonitor::new(),
                state: Mutex::new(st),
                callbacks: Mutex::new(EngineCallbacks::default()),
                running: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
            }),
            worker: Mutex::new(None),
            cal_thread: Mutex::new(None),
        })
    }

    /// Current monotonic time according to this engine's `Clock`.
    pub fn clock_now(&self) -> MonoTime {
        self.core.clock.now()
    }

    /// Earliest upcoming internal timer deadline (ACK timeout, retry backoff, pending CW ID,
    /// beacon schedule, periodic § 97.119 ID, or silent-peer liveness probe). Used by virtual-time
    /// discrete-event simulators to fast-forward idle intervals without sleeping.
    pub fn next_timer_deadline(&self) -> Option<MonoTime> {
        let st = self.core.state.lock().unwrap();
        let mut best: Option<MonoTime> = None;
        let mut consider = |t: MonoTime| {
            best = Some(match best {
                Some(cur) => cur.min(t),
                None => t,
            });
        };
        if let Some(inf) = &st.in_flight {
            if let Some(b) = inf.blocked_until {
                consider(b);
            } else if let Some(lt) = inf.last_tx_time {
                consider(lt + Duration::from_secs_f64(inf.retry_timeout_sec.max(0.05)));
            } else {
                consider(self.core.clock.now());
            }
        }
        for d in &st.pending_dgrams_tx {
            consider(d.ready_at);
        }
        for pd in st.pending_ack_dgrams.values() {
            if let Some(dl) = pd.deadline {
                consider(dl);
            }
        }
        if let Some(nt) = st.mac.nav_until() {
            if nt > self.core.clock.now() {
                consider(nt);
            }
        }
        if let Some(bt) = st.mac.csma_backoff_until() {
            if bt > self.core.clock.now() {
                consider(bt);
            }
        }
        for rel in &st.pending_auto_relays {
            consider(rel.ready_at);
        }
        if let Some(cw) = &st.pending_cw_id {
            let now = self.core.clock.now();
            if now < cw.not_before {
                consider(cw.not_before);
            } else {
                consider(cw.expires);
            }
        }
        if let Some(retry_t) = st.id_retry_after {
            consider(retry_t);
        }
        if st.beacon_cfg.enabled && st.accept_inbound_connects {
            if let Some(nt) = st.beacon_cfg.next_tx_mono {
                consider(nt);
            }
        }
        if matches!(st.link_state, LinkState::Connecting | LinkState::Connected)
            && st.id_tracker.tx_since_last_id
        {
            if let Some(last_id) = st.id_tracker.last_id_monotonic {
                consider(last_id + Duration::from_secs_f64(st.id_tracker.max_interval_sec));
            }
        }
        if let Some(qt) = st.qsy_state.next_timer_deadline() {
            consider(qt);
        }
        if st.qsy_aborted.is_some() {
            consider(self.core.clock.now());
        }
        if let Some(g) = &st.qsy_guard {
            consider(g.next_probe_at.map_or(g.deadline, |p| p.min(g.deadline)));
        }
        if st.link_state == LinkState::Connected
            && st.in_flight.is_none()
            && st.qsy_state.is_idle()
        {
            if let Some(last_rx) = st.last_peer_rx_mono {
                consider(last_rx + Duration::from_secs_f64(PEER_SILENT_PROBE_SEC));
            }
        }
        best
    }

    pub fn set_callbacks(&self, cbs: EngineCallbacks) {
        *self.core.callbacks.lock().unwrap() = cbs;
    }

    pub fn update_callbacks<F: FnOnce(&mut EngineCallbacks)>(&self, f: F) {
        let mut g = self.core.callbacks.lock().unwrap();
        f(&mut g);
    }

    pub fn set_accept_inbound_connects(&self, accept: bool) {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let prev = st.accept_inbound_connects;
            st.accept_inbound_connects = accept;
            if !accept {
                st.pending_auto_relays.clear();
            }
            prev != accept
        };
        if changed {
            self.core.emit_status();
        }
    }

    pub fn set_tx_expire_sec(&self, sec: f64) {
        let val = if sec > 0.0 { Some(sec) } else { None };
        let _ = self.set_tx_expire(val, "api");
    }

    /// Change the pending-TX auto-expire live (`None` / `<= 0` = never). Returns effective setting (`fix11`).
    pub fn set_tx_expire(&self, seconds: Option<f64>, source: &str) -> Option<f64> {
        let (old, new) = {
            let mut st = self.core.state.lock().unwrap();
            let old = st.expire_setting();
            st.tx_expire_sec = normalize_tx_expire(seconds.unwrap_or(0.0));
            let new = st.expire_setting();
            (old, new)
        };
        if old != new {
            let fmt_v = |v: Option<f64>| {
                v.map(|x| format!("{x:.1} s"))
                    .unwrap_or_else(|| "never".to_owned())
            };
            self.core.trace(&format!(
                "[TX] Auto-expire pending TX: {} -> {}",
                fmt_v(old),
                fmt_v(new)
            ));
        }
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("source".to_owned(), json!(source));
            m.insert("old".to_owned(), json!(old));
            m.insert("new".to_owned(), json!(new));
            m.insert("changed".to_owned(), json!(old != new));
            logger.log_event("tx_expire_changed", m);
        }
        if old != new {
            self.core.emit_status();
        }
        new
    }

    /// Current live BUSY sensitivity preset and extra threshold offset (`fix11`).
    pub fn busy_settings(&self) -> (String, f64) {
        let st = self.core.state.lock().unwrap();
        (
            st.busy_sensitivity.clone(),
            round2(st.busy_threshold_offset_db),
        )
    }

    /// Change BUSY sensitivity preset (`"normal"` / `"low"`) and/or extra offset (`-6..=12 dB`) live (`fix11`).
    pub fn set_busy_settings(
        &self,
        sensitivity: Option<&str>,
        extra_offset_db: Option<f64>,
        source: &str,
    ) -> Result<(String, f64), String> {
        let (old_preset, old_extra, new_preset, new_extra, settings, applied) = {
            let mut st = self.core.state.lock().unwrap();
            let preset = match sensitivity {
                Some(s) => s.trim().to_ascii_lowercase(),
                None => st.busy_sensitivity.clone(),
            };
            if busy_sensitivity_settings(&preset, 0.0).is_none() {
                return Err(format!(
                    "unknown BUSY sensitivity {preset:?} (use normal or low)"
                ));
            }
            let extra = match extra_offset_db {
                Some(v) => {
                    if !v.is_finite() {
                        return Err("extra_offset_db must be a finite number".to_owned());
                    }
                    v.clamp(-6.0, 12.0)
                }
                None => st.busy_threshold_offset_db,
            };
            let old_p = st.busy_sensitivity.clone();
            let old_e = round2(st.busy_threshold_offset_db);
            st.busy_sensitivity = preset.clone();
            st.busy_threshold_offset_db = extra;
            let new_e = round2(extra);
            let settings = busy_sensitivity_settings(&preset, extra).unwrap();
            // Inside the lock (fix11 review): concurrent calls reach the detector in the exact order
            // they updated the engine, so reported settings always match the detector's.
            let applied = self.core.backend.request_busy_sensitivity(
                settings.offset_db,
                settings.votes_needed,
                settings.votes_window,
            );
            (old_p, old_e, preset, new_e, settings, applied)
        };

        let changed = old_preset != new_preset || (old_extra - new_extra).abs() > 1e-9;
        if changed {
            self.core.trace(&format!(
                "[BUSY] Sensitivity {old_preset} {old_extra:+.1} dB -> {new_preset} {new_extra:+.1} dB \
                 (thresholds {:+.1} dB, {}-of-{} hops)",
                settings.offset_db, settings.votes_needed, settings.votes_window
            ));
        }
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("source".to_owned(), json!(source));
            m.insert(
                "old".to_owned(),
                json!({"busy_sensitivity": old_preset, "busy_threshold_offset_db": old_extra}),
            );
            m.insert(
                "new".to_owned(),
                json!({"busy_sensitivity": new_preset, "busy_threshold_offset_db": new_extra}),
            );
            m.insert("changed".to_owned(), json!(changed));
            m.insert("applied_to_detector".to_owned(), json!(applied));
            m.insert("offset_db".to_owned(), json!(round2(settings.offset_db)));
            m.insert(
                "votes".to_owned(),
                json!(format!("{}-of-{}", settings.votes_needed, settings.votes_window)),
            );
            logger.log_event("busy_settings_changed", m);
        }
        if changed {
            self.core.emit_status();
        }
        Ok((new_preset, new_extra))
    }

    /// Directly advance one iteration of the L2 event loop (useful for deterministic tests).
    pub fn run_tick(&self, rx_timeout: Duration) {
        self.core.run_tick(rx_timeout);
    }

    pub fn start(&self) {
        if self.core.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.core.stopping.store(false, Ordering::SeqCst);
        self.core.backend.clear_tx_stop();
        let tx_hold = self.core.state.lock().unwrap().tx_hold;
        self.core.backend.set_tx_inhibit(tx_hold);
        let core = Arc::clone(&self.core);
        let name = format!("ohf-l2-{}", core.state.lock().unwrap().local_addr.format_call());
        let handle = thread::Builder::new()
            .name(name)
            .spawn(move || {
                while core.running.load(Ordering::SeqCst) {
                    core.run_tick(Duration::from_millis(50));
                }
            })
            .expect("spawn ohf-l2 worker");
        *self.worker.lock().unwrap() = Some(handle);
    }

    pub fn stop(&self) {
        self.core.stopping.store(true, Ordering::SeqCst);
        self.core.running.store(false, Ordering::SeqCst);
        self.core.backend.stop_tx();
        self.core.clear_tx_queue_reason("modem stopped");
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.cal_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn set_registered_callsigns(&self, callsigns: &[&str]) -> Vec<String> {
        let mut parsed = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for raw in callsigns {
            let tok = raw.trim().to_ascii_uppercase();
            if tok.is_empty() {
                continue;
            }
            if let Ok(addr) = CallsignAddress::parse(&tok) {
                if addr.broadcast {
                    continue;
                }
                let key = (addr.callsign.clone(), addr.ssid);
                if seen.insert(key) {
                    parsed.push(addr);
                }
            }
        }
        if parsed.is_empty() {
            return Vec::new();
        }
        let out: Vec<String> = {
            let mut st = self.core.state.lock().unwrap();
            st.local_addr = parsed[0].clone();
            st.local_aliases = parsed[1..].to_vec();
            st.id_tracker.address = st.local_addr.clone();
            parsed.iter().map(CallsignAddress::format_call).collect()
        };
        self.core.emit_status();
        out
    }

    pub fn connect(
        &self,
        peer_callsign: &str,
        initial_gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<(), EngineError> {
        let peer_addr = CallsignAddress::parse(peer_callsign)?;
        let old_peer = {
            let mut st = self.core.state.lock().unwrap();
            if matches!(st.link_state, LinkState::Connecting | LinkState::Connected) {
                // Issue #62: taking over a live session would leave the old peer repeating DATA with no
                // DISCONNECT. The caller must DISCONNECT (or ABORT) first.
                let cur = st.peer_addr.as_ref().map(|p| p.format_call()).unwrap_or_default();
                return Err(EngineError::Busy(format!(
                    "{} with {cur}; disconnect first",
                    st.link_state.as_str()
                )));
            }
            if let Some(cw) = &st.pending_cw_id {
                if cw.ends_disconnect {
                    st.pending_cw_id = None;
                }
            }
            st.pending_control_tx.retain(|c| !c.ends_disconnect);
            st.restore_base_narrow_mode_locked();
            let keep_q = st.peer_addr.is_none();
            let old_p = st.reset_session_state_locked(keep_q);
            st.peer_addr = Some(peer_addr.clone());
            st.active_called_addr = Some(st.local_addr.clone());
            st.session_id = st.alloc_session_id();
            st.last_disconnect_reason.clear();
            st.connect_originator = "local".to_owned();
            st.session_carrier_hz = carrier_hz.unwrap_or(USB_CARRIER_HZ as f64);
            if (st.session_carrier_hz - USB_CARRIER_HZ as f64).abs() > 50.0 && !st.narrow_only {
                st.session_forced_narrow = true;
                st.narrow_only = true;
                st.acm = st.new_narrow_acm_locked(false);
                st.control_gear = GearId::N1;
            }
            st.link_state = LinkState::Connecting;
            st.last_peer_rx_mono = Some(self.core.clock.now());
            if let Some(ig) = initial_gear {
                let min_g = st.acm.ladder()[st.acm.min_idx].gear_id;
                let max_g = if st.narrow_only {
                    st.configured_narrow_max_gear()
                } else {
                    st.acm.ladder()[st.acm.max_idx].gear_id
                };
                st.acm = AcmController::new(ig, min_g, max_g, true, st.narrow_only, 0.35)
                    .with_mode(st.acm_mode);
                // Keep legacy 4-rung narrow / 9-rung wide ladder until CONN_ACK confirms capabilities
                // so a lost CONN_ACK + implicit promotion (#110) can never transmit v2 gears to a
                // legacy v0.4–v0.6.2 peer.
                st.acm.set_extended_narrow(false);
                st.acm.set_extended_wide(false);
            }
            let seq = st.alloc_seq();
            let comp_vals: Vec<CborValue> = supported_comp_names()
                .into_iter()
                .map(|s| CborValue::Text(s.to_owned()))
                .collect();
            let cap_vals: Vec<CborValue> = st
                .capabilities
                .iter()
                .map(|s| CborValue::Text(s.clone()))
                .collect();
            let mut frame = L2Frame::new(FrameType::Connect, st.local_addr.clone(), peer_addr);
            frame.seq = seq;
            frame.session_id = st.session_id;
            frame.flags = FrameFlags {
                eot_id: true,
                narrow: st.narrow_only,
                ..Default::default()
            }
            .to_u8();
            frame.meta = vec![
                cbor_kv("gear", CborValue::Text(st.acm.current_gear().gear_id.as_str().to_owned())),
                cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".to_owned())),
                cbor_kv("comp", CborValue::Array(comp_vals)),
                cbor_kv("caps", CborValue::Array(cap_vals)),
            ];
            frame.flags |=
                FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP | FLAG_NARROW_V2 | FLAG_WIDE_G1H;
            if self.core.backend.supports_fast_turn() {
                frame.flags |= FLAG_FAST_TURN;
            }
            let ctrl_g = st.control_gear;
            st.set_in_flight_locked(frame, ctrl_g, 0, Vec::new(), false, None);
            old_p
        };
        self.core.clear_phy_peers(&old_peer);
        self.core.emit_state();
        Ok(())
    }

    pub fn disconnect(&self) {
        let now = self.core.clock.now();
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (trace_msg, emit_s, old_peer) = {
            let mut st = self.core.state.lock().unwrap();
            if st.link_state == LinkState::Disconnecting {
                // Already tearing down (queued DISCONNECT or EOT ID in flight): ignore duplicate call.
                return;
            }
            if st.link_state == LinkState::Connected
                && st.peer_addr.is_some()
                && !st.tx_hold
                && !st.calibrating_tx
            {
                let pending_bytes = st.pending_data_tx_bytes_locked();
                if pending_bytes > 0 && pending_bytes <= GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES {
                    // Issue #154: allow a small closing message (e.g. Winlink `FQ\r` or final
                    // chat line) to complete HARQ delivery and receive its peer SACK before
                    // sending DISCONNECT, avoiding half-duplex collision with the peer's SACK.
                    if st.pending_graceful_disconnect.is_none() {
                        let flush_sec = (3.0 * st.ack_timeout_sec).clamp(
                            GRACEFUL_DISCONNECT_MIN_FLUSH_SEC,
                            GRACEFUL_DISCONNECT_MAX_FLUSH_SEC,
                        );
                        st.pending_graceful_disconnect =
                            Some(now + Duration::from_secs_f64(flush_sec));
                        (
                            Some(format!(
                                "[L2] Graceful DISCONNECT queued: flushing {pending_bytes} B pending TX before teardown (max {flush_sec:.1}s)"
                            )),
                            false,
                            Vec::new(),
                        )
                    } else {
                        return;
                    }
                } else {
                    let (e, op) = st.begin_disconnect_tx_locked(now, dial_hz);
                    (None, e, op)
                }
            } else {
                let (e, op) = st.begin_disconnect_tx_locked(now, dial_hz);
                (None, e, op)
            }
        };
        self.core.clear_phy_peers(&old_peer);
        if let Some(m) = trace_msg {
            self.core.trace(&m);
        }
        if emit_s {
            self.core.emit_state();
        }
    }

    pub fn abort(&self) {
        if self.is_calibrating_tx() {
            self.stop_calibrate_tx();
        }
        if self.core.backend.is_tx_active() {
            self.core.backend.abort_tx();
        }
        let now = self.core.clock.now();
        let (old_peer, removed_dgrams, drained_acks): (
            Vec<String>,
            Vec<DroppedItem>,
            Vec<(u16, PendingAckDgram)>,
        ) = {
            let mut st = self.core.state.lock().unwrap();
            st.pending_control_tx.clear();
            let removed_d: Vec<DroppedItem> = st
                .pending_dgrams_tx
                .drain(..)
                .map(DroppedItem::Datagram)
                .collect();
            let drained_a: Vec<(u16, PendingAckDgram)> = st.pending_ack_dgrams.drain().collect();
            for (sq, _) in &drained_a {
                st.recent_ack_req_dgrams.remove(sq);
            }
            st.pending_beacons_tx.clear();
            st.pending_auto_relays.clear();
            st.pending_cw_id = None;
            st.last_disconnected_session = None;
            let old_p = st.finish_disconnect_to_idle_locked();
            st.last_disconnect_reason = "aborted".to_owned();
            st.tx_event_seq += 1;
            (old_p, removed_d, drained_a)
        };
        let queued_seqs: BTreeSet<u16> = removed_dgrams
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) => Some(d.frame.seq),
                _ => None,
            })
            .collect();
        let queued_ack_evts: Vec<DgramAckInfo> = removed_dgrams
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) if d.frame.is_ack_req() => Some(DgramAckInfo {
                    src: d.frame.dst.format_call(),
                    ack_seq: d.frame.seq,
                    ok: false,
                    snr_db: None,
                    evm_db: None,
                    rec_gear: None,
                }),
                _ => None,
            })
            .collect();
        for item in removed_dgrams {
            self.core
                .drop_pending_item(item, "aborted", "aborted by operator", now);
        }
        self.core.emit_canceled_ack_dgrams(
            drained_acks,
            &queued_seqs,
            queued_ack_evts,
            "aborted",
            "aborted by operator",
        );
        self.core.clear_phy_peers(&old_peer);
        self.core
            .trace("[L2] Operator ABORT — cleared active session/TX queue and returned to IDLE");
        self.core.emit_state();
    }

    pub fn set_cw_id_enabled(&self, enabled: bool) -> bool {
        let (cur, emit_s, old_peer) = {
            let mut st = self.core.state.lock().unwrap();
            st.cw_id_enabled = enabled;
            let mut emit = false;
            let mut old_p = Vec::new();
            if !st.cw_id_enabled {
                if let Some(cw) = &st.pending_cw_id {
                    if cw.reason != "manual" {
                        let is_disc_cw = cw.ends_disconnect;
                        st.pending_cw_id = None;
                        if is_disc_cw && st.link_state == LinkState::Disconnecting {
                            old_p = st.finish_disconnect_to_idle_locked();
                            emit = true;
                        }
                    }
                }
            }
            (st.cw_id_enabled, emit, old_p)
        };
        self.core.clear_phy_peers(&old_peer);
        if emit_s {
            self.core.emit_state();
        }
        self.core.trace(&format!(
            "[ID] Audio CW ID {}",
            if cur { "enabled" } else { "disabled" }
        ));
        cur
    }

    pub fn send_cw_id_now(&self, text: &str) {
        let now = self.core.clock.now();
        let mut st = self.core.state.lock().unwrap();
        st.queue_cw_id_locked(now, "manual", text, 0.0, 30.0);
    }

    pub fn send_station_id(&self, text: &str) {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let mut st = self.core.state.lock().unwrap();
        let dst = st
            .peer_addr
            .clone()
            .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
        let seq = st.alloc_seq();
        let mut frame = L2Frame::new(FrameType::IdFrame, st.local_addr.clone(), dst);
        frame.seq = seq;
        frame.session_id = if st.link_state == LinkState::Connected {
            st.session_id
        } else {
            0
        };
        frame.flags = FrameFlags {
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        let id_str = if text.is_empty() {
            format!("DE {} OPEN-HF-2800", st.local_addr.format_call())
        } else {
            text.to_owned()
        };
        frame.meta = vec![cbor_kv("id", CborValue::Text(id_str))];
        let ctrl_g = st.control_gear;
        let c_hz = st.session_carrier_hz;
        st.queue_control_tx_locked(frame, ctrl_g, c_hz, false, dial_hz);
    }

    pub fn set_narrow_only(&self, enabled: bool) -> bool {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let mut trace_msg: Option<String> = None;
        let ok = {
            let mut st = self.core.state.lock().unwrap();
            if !enabled {
                if st.narrow_locked {
                    st.regulatory_blocks += 1;
                    trace_msg = Some(
                        "[REGULATORY] Wide mode refused: --narrow-only ceiling is locked (<=500 Hz)."
                            .to_owned(),
                    );
                    false
                } else if st.unattended
                    && ((!has_live_cat && st.profile.rules.unattended_requires_cat)
                        || dial_hz.is_none_or(|d| {
                            !in_profile_acds_wide(&st.profile, d, USB_CARRIER_HZ as f64, GearId::G1)
                        }))
                {
                    st.regulatory_blocks += 1;
                    trace_msg = Some(format!(
                        "[REGULATORY] Wide mode refused in --unattended mode under {}: live CAT frequency is unknown or outside wide unattended subbands.",
                        st.profile.name
                    ));
                    false
                } else {
                    let was_narrow = st.narrow_only;
                    st.narrow_only = false;
                    st.base_narrow_only = false;
                    st.session_forced_narrow = false;
                    if was_narrow {
                        st.reset_wide_acm_locked();
                    }
                    // Narrow slot kept for when narrow mode is turned back on (wide TX uses 1500 Hz).
                    true
                }
            } else {
                let was_narrow = st.narrow_only;
                st.narrow_only = true;
                st.base_narrow_only = true;
                st.session_forced_narrow = false;
                if !was_narrow {
                    st.acm = st.new_narrow_acm_locked(st.peer_narrow_v2);
                    st.control_gear = GearId::N1;
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    if st.in_flight.is_some() {
                        st.rechunk_in_flight_for_current_gear_locked();
                    }
                }
                true
            }
        };
        if let Some(m) = trace_msg {
            self.core.trace(&m);
        }
        if ok {
            self.core.sync_busy_ohfd_guard();
            self.core
                .cancel_stale_ack_dgrams_on_context_change(self.core.backend.cached_dial_freq_hz());
            self.core.emit_status();
        }
        ok
    }

    /// Configure the `OHFD` beacon sub-band (e.g. `Some((2480.0, 2720.0))`) to exclude from BUSY
    /// detection whenever Narrow QSO mode is active. Wide mode always monitors the full passband.
    pub fn set_ohfd_guard_band_hz(&self, band_hz: Option<(f64, f64)>) {
        {
            let mut st = self.core.state.lock().unwrap();
            st.ohfd_guard_band = band_hz;
        }
        self.core.sync_busy_ohfd_guard();
    }

    /// Replace the active regional bandplan & regulatory profile live.
    pub fn set_profile(
        &self,
        profile: BandplanProfile,
        enforce_bandplan: Option<bool>,
    ) -> Result<(), String> {
        validate_profile(&profile).map_err(|e| e.to_string())?;
        let id_str = profile.id.clone();
        let name_str = profile.name.clone();
        let rev_str = profile.revision.clone();
        let (enf, id_sec) = {
            let mut st = self.core.state.lock().unwrap();
            // The profile decides where an unattended station may transmit (wide ACDS
            // subbands, beacon segments, whether live CAT is required). Swapping it on a
            // running --unattended daemon would let any API client lift those limits, so
            // only an identical profile (e.g. the GUI re-pushing the startup one) is accepted.
            if st.unattended && *st.profile != profile {
                st.regulatory_blocks += 1;
                drop(st);
                let msg = format!(
                    "Bandplan profile change to {id_str} refused in --unattended mode; restart ohf-modemd with --profile {id_str} instead."
                );
                self.core.trace(&format!("[REGULATORY] {msg}"));
                return Err(msg);
            }
            if st.id_interval_from_profile {
                st.id_tracker.max_interval_sec = profile_id_interval_sec(&profile);
            }
            st.profile = Arc::new(profile);
            if let Some(e) = enforce_bandplan {
                st.enforce_bandplan = e;
            }
            (st.enforce_bandplan, st.id_tracker.max_interval_sec)
        };
        self.core.trace(&format!(
            "[BANDPLAN] Active profile set to {} ({}, rev {}, enforce_bandplan={}, id_interval={:.0}s)",
            id_str, name_str, rev_str, enf, id_sec
        ));
        if let Some(logger) = &self.core.logger {
            let mut m = JsonMap::new();
            m.insert("profile_id".to_owned(), json!(id_str));
            m.insert("profile_name".to_owned(), json!(name_str));
            m.insert("profile_revision".to_owned(), json!(rev_str));
            m.insert("enforce_bandplan".to_owned(), json!(enf));
            logger.log_event("profile_changed", m);
        }
        self.core.emit_status();
        Ok(())
    }

    pub fn set_enforce_bandplan(&self, enabled: bool) {
        {
            let mut st = self.core.state.lock().unwrap();
            st.enforce_bandplan = enabled;
        }
        self.core.emit_status();
    }

    /// Current periodic station-ID interval in seconds (profile-derived or `--id-interval-sec`).
    pub fn id_interval_sec(&self) -> f64 {
        self.core.state.lock().unwrap().id_tracker.max_interval_sec
    }

    pub fn active_profile(&self) -> Arc<BandplanProfile> {
        self.core.state.lock().unwrap().profile.clone()
    }

    pub fn is_enforce_bandplan(&self) -> bool {
        self.core.state.lock().unwrap().enforce_bandplan
    }

    pub fn open_stream(
        &self,
        stream_id: u8,
        name: &str,
        compressible: bool,
        urgent: bool,
        resume_offset: u64,
    ) {
        let mut st = self.core.state.lock().unwrap();
        st.open_stream_locked(stream_id, name, compressible, urgent, resume_offset);
    }

    pub fn send_stream_data(
        &self,
        stream_id: u8,
        data: &[u8],
        fin: bool,
        urgent: Option<bool>,
        compressible: Option<bool>,
    ) -> Result<usize, EngineError> {
        self.send_stream_data_with_transfer_id(stream_id, data, fin, urgent, compressible)
            .map(|(queued, _)| queued)
    }

    pub fn send_stream_data_with_transfer_id(
        &self,
        stream_id: u8,
        data: &[u8],
        fin: bool,
        urgent: Option<bool>,
        compressible: Option<bool>,
    ) -> Result<(usize, Option<u64>), EngineError> {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let mut reg_trace: Option<String> = None;
        let res = {
            let mut st = self.core.state.lock().unwrap();
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz,
                    has_live_cat,
                    gear: st.acm.current_gear().gear_id,
                    carrier_hz: USB_CARRIER_HZ as f64,
                    tx_kind: "data",
                    stream_id: Some(stream_id),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed && stream_id == StreamId::Voice as u8 {
                st.regulatory_blocks += 1;
                reg_trace = Some(format!("[REGULATORY] {}", dec.reason));
                Err(EngineError::Regulatory(dec.reason))
            } else {
                if !st.streams.contains_key(&stream_id) {
                    st.open_stream_locked(
                        stream_id,
                        "",
                        compressible.unwrap_or(true),
                        urgent.unwrap_or(false),
                        0,
                    );
                    let tid = if fin && !data.is_empty() {
                        Some(st.alloc_tx_transfer_id())
                    } else {
                        None
                    };
                    let s = st.streams.get_mut(&stream_id).unwrap();
                    s.tx_history_base = s.tx_offset;
                    if data.len() <= MAX_STREAM_TX_HISTORY_BYTES {
                        s.tx_active_history.extend_from_slice(data);
                    }
                    s.tx_buf.extend_from_slice(data);
                    if fin {
                        s.tx_closed = true;
                        s.tx_active_transfer_id = tid;
                    }
                    Ok((s.total_queued_tx_bytes() as usize, tid))
                } else {
                    let active_unacked = st.active_stream_tx_unacked_bytes_locked(stream_id);
                    let queue_followup = {
                        let s = &st.streams[&stream_id];
                        s.tx_closed && (active_unacked > 0 || !s.pending_transfers.is_empty())
                    };
                    if queue_followup {
                        let append_open = st.streams[&stream_id]
                            .pending_transfers
                            .back()
                            .is_some_and(|b| !b.fin);
                        if append_open {
                            let need_tid = fin
                                && st.streams[&stream_id]
                                    .pending_transfers
                                    .back()
                                    .is_some_and(|b| b.transfer_id.is_none());
                            let new_tid = if need_tid {
                                Some(st.alloc_tx_transfer_id())
                            } else {
                                None
                            };
                            let s = st.streams.get_mut(&stream_id).unwrap();
                            let back = s.pending_transfers.back_mut().unwrap();
                            back.data.extend_from_slice(data);
                            back.fin = fin;
                            if compressible.is_some() {
                                back.compressible = compressible;
                            }
                            if urgent.is_some() {
                                back.urgent = urgent;
                            }
                            if new_tid.is_some() {
                                back.transfer_id = new_tid;
                            }
                            let tid = back.transfer_id;
                            Ok((s.total_queued_tx_bytes() as usize, tid))
                        } else if !data.is_empty() {
                            let new_tid = if fin {
                                Some(st.alloc_tx_transfer_id())
                            } else {
                                None
                            };
                            let s = st.streams.get_mut(&stream_id).unwrap();
                            let open_opts = s.pending_open_opts.take();
                            s.pending_transfers.push_back(PendingStreamTransfer {
                                data: data.to_vec(),
                                fin,
                                compressible: compressible.or_else(|| open_opts.map(|o| o.0)),
                                urgent: urgent.or_else(|| open_opts.map(|o| o.1)),
                                transfer_id: new_tid,
                            });
                            Ok((s.total_queued_tx_bytes() as usize, new_tid))
                        } else {
                            let s = &st.streams[&stream_id];
                            Ok((s.total_queued_tx_bytes() as usize, None))
                        }
                    } else if st.streams[&stream_id].tx_closed && data.is_empty() {
                        Ok((st.streams[&stream_id].total_queued_tx_bytes() as usize, None))
                    } else {
                        let need_tid = {
                            let s = &st.streams[&stream_id];
                            let starting_fresh =
                                s.tx_closed && s.tx_buf.is_empty() && active_unacked == 0;
                            fin && (starting_fresh || s.tx_active_transfer_id.is_none())
                        };
                        let new_tid = if need_tid {
                            Some(st.alloc_tx_transfer_id())
                        } else {
                            None
                        };
                        let s = st.streams.get_mut(&stream_id).unwrap();
                        if s.tx_closed && s.tx_buf.is_empty() && active_unacked == 0 {
                            s.tx_offset = 0;
                            s.tx_acked_offset = 0;
                            s.tx_closed = false;
                            s.tx_epoch ^= 1;
                            s.tx_active_history.clear();
                            s.tx_history_base = 0;
                            s.tx_active_transfer_id = None;
                            if let Some((c, u)) = s.pending_open_opts.take() {
                                s.compressible = c;
                                s.urgent = u;
                            }
                        } else {
                            s.pending_open_opts = None;
                        }
                        if s.tx_active_history.is_empty()
                            && s.tx_buf.is_empty()
                            && active_unacked == 0
                        {
                            s.tx_history_base = s.tx_offset;
                        }
                        if let Some(u) = urgent {
                            s.urgent = u;
                        }
                        if let Some(c) = compressible {
                            s.compressible = c;
                        }
                        if s.tx_active_history.len().saturating_add(data.len())
                            <= MAX_STREAM_TX_HISTORY_BYTES
                        {
                            s.tx_active_history.extend_from_slice(data);
                        } else {
                            s.tx_active_history.clear();
                        }
                        s.tx_buf.extend_from_slice(data);
                        if fin {
                            s.tx_closed = true;
                            if s.tx_active_transfer_id.is_none() {
                                s.tx_active_transfer_id = new_tid;
                            }
                        }
                        let tid = s.tx_active_transfer_id;
                        Ok((s.total_queued_tx_bytes() as usize, tid))
                    }
                }
            }
        };
        if let Some(m) = reg_trace {
            self.core.trace(&m);
        }
        res
    }

    pub fn request_stream_resume(&self, stream_id: u8, rx_offset: u64) {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let mut st = self.core.state.lock().unwrap();
        let Some(peer) = st.peer_addr.clone() else {
            return;
        };
        st.open_stream_locked(stream_id, "", true, false, 0).rx_offset = rx_offset;
        let seq = st.alloc_seq();
        let mut frame = L2Frame::new(FrameType::StreamResume, st.session_local_addr(), peer);
        frame.seq = seq;
        frame.stream_id = stream_id;
        frame.session_id = st.session_id;
        frame.meta = vec![cbor_kv("rx_offset", CborValue::Integer((rx_offset as i64).into()))];
        let ctrl_g = st.control_gear;
        let c_hz = st.session_carrier_hz;
        st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
    }

    /// Abort an in-progress outgoing (`side == "tx"`) or incoming (`side == "rx"`) stream transfer
    /// without dropping the active L2 connection.
    ///
    /// Wire format: `FrameType::StreamResume` (`0x05`) carrying
    /// `{"rx_offset": 0, "abort": true, "side": "tx"|"rx", "epoch": <next transfer epoch>}`.
    /// `epoch` is the stream epoch the *next* transfer will use, so the receiver accepts only
    /// that epoch and drops late data of the aborted one, however many aborts happened before.
    ///
    /// Older peers read this frame as a plain resume request (and would clear their own TX
    /// queue), so while connected the abort is refused unless the peer advertised
    /// [`CAP_STREAM_ABORT`].
    pub fn abort_stream(&self, stream_id: u8, side: &str) -> Result<bool, String> {
        let side_norm = side.trim().to_ascii_lowercase();
        if side_norm != "tx" && side_norm != "rx" {
            return Err(format!("'side' must be \"tx\" or \"rx\", got {side:?}"));
        }
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (had_activity, trace_msg) = {
            let mut st = self.core.state.lock().unwrap();
            let connected_peer = if st.link_state == LinkState::Connected {
                st.peer_addr.clone()
            } else {
                None
            };
            if connected_peer.is_some()
                && !st.peer_capabilities.iter().any(|c| c == CAP_STREAM_ABORT)
            {
                return Err(
                    "The connected station runs an older version that cannot abort a file \
                     transfer; disconnect to stop it."
                        .to_owned(),
                );
            }
            let mut active = false;
            let next_epoch = if side_norm == "tx" {
                let s = st.get_or_create_stream_locked(stream_id);
                if !s.tx_buf.is_empty()
                    || !s.pending_transfers.is_empty()
                    || s.tx_closed
                    || s.tx_offset > 0
                    || s.tx_acked_offset > 0
                {
                    active = true;
                }
                s.tx_buf.clear();
                s.tx_active_history.clear();
                s.tx_history_base = 0;
                s.tx_active_transfer_id = None;
                s.pending_transfers.clear();
                s.pending_open_opts = None;
                s.tx_offset = 0;
                s.tx_acked_offset = 0;
                s.tx_closed = false;
                if st.purge_stream_tx_locked(stream_id) {
                    active = true;
                }
                let s = st.get_or_create_stream_locked(stream_id);
                // Move to a fresh epoch only if the current one carried (or was about to carry)
                // a transfer. A repeat abort with nothing sent since re-sends the same epoch, so it
                // is a true duplicate of the first: if that first copy was lost, the peer still
                // sees an abort for the transfer it is receiving instead of a "next epoch" that
                // matches it.
                if active {
                    s.tx_epoch ^= 1;
                }
                s.tx_epoch & 1
            } else {
                let s = st.get_or_create_stream_locked(stream_id);
                if s.rx_offset > 0 || !s.rx_ooo.is_empty() || s.rx_fin_offset.is_some() {
                    active = true;
                }
                s.rx_offset = 0;
                s.rx_fin_offset = None;
                s.rx_ooo.clear();
                // Close the stream on the aborted epoch so late bursts of the aborted file (on
                // air before the peer saw the abort) are dropped instead of being spliced into
                // the next file; the peer restarts at `rx_epoch ^ 1`.
                s.rx_closed = true;
                s.rx_aborted = true;
                (s.rx_epoch & 1) ^ 1
            };

            if let Some(peer) = connected_peer {
                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::StreamResume, st.session_local_addr(), peer);
                frame.seq = seq;
                frame.stream_id = stream_id;
                frame.session_id = st.session_id;
                frame.meta = vec![
                    cbor_kv("rx_offset", CborValue::Integer(0.into())),
                    cbor_kv("abort", CborValue::Bool(true)),
                    cbor_kv("side", CborValue::Text(side_norm.clone())),
                    cbor_kv("epoch", CborValue::Integer(i64::from(next_epoch).into())),
                ];
                // A newer abort of the same stream side supersedes any unacknowledged older one.
                st.unacked_aborts.retain(|u| {
                    u.frame.stream_id != stream_id
                        || u.frame.meta_get("side").and_then(cbor_as_str) != Some(side_norm.as_str())
                });
                st.unacked_aborts.push(UnackedAbort {
                    seq,
                    frame: frame.clone(),
                    sent_at: None,
                    retries: 0,
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
            }
            let dir_lbl = if side_norm == "tx" { "outgoing" } else { "incoming" };
            (
                active,
                format!("[L2] Aborted {dir_lbl} stream #{stream_id} ({})", port_name(stream_id)),
            )
        };
        self.core.trace(&trace_msg);
        let cb = self.core.callbacks.lock().unwrap().on_stream_abort.clone();
        if let Some(f) = cb {
            f(stream_id, side_norm, "local".to_owned());
        }
        self.core.emit_status();
        Ok(had_activity)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_datagram(
        &self,
        dst_callsign: &str,
        payload: &[u8],
        gear_id: Option<GearId>,
        stream_id: u8,
        seq: Option<u16>,
        rv: u8,
        ack_req: bool,
        carrier_hz: Option<f64>,
        backoff_ms: f64,
    ) -> Result<u16, EngineError> {
        self.send_datagram_with_retry(
            dst_callsign,
            payload,
            gear_id,
            stream_id,
            seq,
            rv,
            ack_req,
            carrier_hz,
            backoff_ms,
            0,
            None,
        )
    }

    /// Queue a connectionless `DGRAM`, with optional automatic `rv = 3` Chase turn-retry when
    /// `ack_req` is true and `max_retries > 0` (capped at `3`, unicast destinations only).
    #[allow(clippy::too_many_arguments)]
    pub fn send_datagram_with_retry(
        &self,
        dst_callsign: &str,
        payload: &[u8],
        gear_id: Option<GearId>,
        stream_id: u8,
        seq: Option<u16>,
        rv: u8,
        ack_req: bool,
        carrier_hz: Option<f64>,
        backoff_ms: f64,
        max_retries: u8,
        retry_timeout_sec: Option<f64>,
    ) -> Result<u16, EngineError> {
        let dial_hz = self.core.backend.get_dial_freq_hz();
        let cached_dial = self.core.backend.cached_dial_freq_hz();
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let dst = CallsignAddress::parse(dst_callsign)?;
        let mut reg_trace: Option<String> = None;
        let out = {
            let mut st = self.core.state.lock().unwrap();
            let g = gear_id.unwrap_or(st.control_gear);
            if g == GearId::G1H {
                Err(EngineError::InvalidArgument(
                    "G1H is only allowed in connected wide sessions after FLAG_WIDE_G1H negotiation"
                        .to_owned(),
                ))
            } else {
            let c_hz = match carrier_hz {
                Some(hz) if g.is_narrow() => hz,
                _ => USB_CARRIER_HZ as f64,
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz,
                    has_live_cat,
                    gear: g,
                    carrier_hz: c_hz,
                    tx_kind: "dgram",
                    stream_id: Some(stream_id),
                    is_interrogation_reply: false,
                },
            );
            if !dec.allowed && (stream_id == StreamId::Voice as u8 || st.narrow_locked) {
                st.regulatory_blocks += 1;
                reg_trace = Some(format!("[REGULATORY] {}", dec.reason));
                Err(EngineError::Regulatory(dec.reason))
            } else {
                let use_seq = seq.unwrap_or_else(|| st.alloc_seq());
                let eff_retries = if ack_req && !dst.broadcast {
                    max_retries.min(3)
                } else {
                    0
                };
                // Auto-retry DGRAMs always start at self-decodable RV0 before Chase `rv = 3` retries.
                let use_rv = if eff_retries > 0 { 0 } else { rv.min(3) };
                // A G0 32-byte SACK takes 7.94 s on air plus turnaround/LBT margin, so give G0/N0
                // 12.5 s headroom; N1..N5 SACKs finish in <= 4.34 s (+ turnaround) so 9.5 s suffices.
                let default_retry_sec = match g {
                    GearId::G0 | GearId::N0 => 12.5,
                    _ if g.is_narrow() => 9.5,
                    _ => 6.0,
                };
                let eff_timeout_sec = retry_timeout_sec
                    .filter(|v| v.is_finite())
                    .map(|v| v.clamp(2.0, 60.0))
                    .unwrap_or(default_retry_sec);
                let dst_for_recent = dst.clone();
                let mut frame = L2Frame::new(FrameType::Dgram, st.local_addr.clone(), dst);
                frame.seq = use_seq;
                frame.stream_id = stream_id;
                frame.flags = FrameFlags {
                    eot_id: true,
                    ack_req,
                    rv: use_rv,
                    ..Default::default()
                }
                .to_u8();
                frame.payload = payload.to_vec();
                let ready_at = self.core.clock.now() + Duration::from_secs_f64(backoff_ms.max(0.0) / 1000.0);
                let id = st.alloc_item_id();
                let ctx_ignore = st.ignore_busy;
                let ctx_narrow = st.narrow_only;
                st.pending_ack_dgrams.remove(&use_seq);
                st.pending_dgrams_tx.push(PendingDatagram {
                    id,
                    frame,
                    gear_id: g,
                    rv: use_rv,
                    carrier_hz: c_hz,
                    ready_at,
                    held_since: None,
                    ctx_dial_hz: cached_dial,
                    ctx_ignore_busy: ctx_ignore,
                    ctx_narrow,
                    max_retries: eff_retries,
                    retry_timeout_sec: eff_timeout_sec,
                    is_retry: false,
                });
                if ack_req {
                    let now_a = self.core.clock.now();
                    st.recent_ack_req_dgrams
                        .insert(use_seq, (now_a, g, dst_for_recent));
                    if st.recent_ack_req_dgrams.len() > 64 {
                        let ttl = st.dgram_dedup_ttl_sec;
                        let active_retry_seqs: BTreeSet<u16> =
                            st.pending_ack_dgrams.keys().copied().collect();
                        st.recent_ack_req_dgrams.retain(|k, (ts, _, _)| {
                            active_retry_seqs.contains(k)
                                || now_a.saturating_duration_since(*ts).as_secs_f64() <= ttl
                        });
                        while st.recent_ack_req_dgrams.len() > 64 {
                            if let Some(oldest_k) = st
                                .recent_ack_req_dgrams
                                .iter()
                                .filter(|(k, _)| !active_retry_seqs.contains(k))
                                .min_by_key(|(_, (ts, _, _))| *ts)
                                .map(|(&k, _)| k)
                            {
                                st.recent_ack_req_dgrams.remove(&oldest_k);
                            } else {
                                break;
                            }
                        }
                    }
                }
                let kind = format!("DGRAM/{}", port_name(stream_id));
                let rec = st.record_tx_item_locked("queued", &kind, use_seq, g, payload.len(), "", 0.0, None);
                Ok((use_seq, rec, st.expire_setting()))
            }
            }
        };
        if let Some(m) = reg_trace {
            self.core.trace(&m);
        }
        let (use_seq, rec, exp) = out?;
        self.core.log_tx_item(&rec, exp);
        Ok(use_seq)
    }

    pub fn cancel_pending_dgrams(&self) -> usize {
        let now = self.core.clock.now();
        let (removed, drained_acks, queued_seqs, extra_timers) = {
            let mut st = self.core.state.lock().unwrap();
            st.pending_auto_relays.clear();
            let q_seqs: BTreeSet<u16> = st.pending_dgrams_tx.iter().map(|d| d.frame.seq).collect();
            let drained: Vec<(u16, PendingAckDgram)> = st.pending_ack_dgrams.drain().collect();
            let mut extra = 0usize;
            for (sq, _) in &drained {
                st.recent_ack_req_dgrams.remove(sq);
                if !q_seqs.contains(sq) {
                    extra += 1;
                }
            }
            let r: Vec<DroppedItem> = st
                .pending_dgrams_tx
                .drain(..)
                .map(DroppedItem::Datagram)
                .collect();
            (r, drained, q_seqs, extra)
        };
        let queued_ack_evts: Vec<DgramAckInfo> = removed
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) if d.frame.is_ack_req() => Some(DgramAckInfo {
                    src: d.frame.dst.format_call(),
                    ack_seq: d.frame.seq,
                    ok: false,
                    snr_db: None,
                    evm_db: None,
                    rec_gear: None,
                }),
                _ => None,
            })
            .collect();
        let n = removed.len() + extra_timers;
        for item in removed {
            self.core
                .drop_pending_item(item, "canceled", "canceled by operator", now);
        }
        self.core.emit_canceled_ack_dgrams(
            drained_acks,
            &queued_seqs,
            queued_ack_evts,
            "canceled",
            "canceled by operator",
        );
        if n > 0 {
            self.core.emit_status();
        }
        n
    }

    /// Join a `#TALKGROUP` roundtable broadcast channel (normalized uppercase with leading `#`).
    pub fn join_talkgroup(&self, group: &str) -> Result<String, EngineError> {
        let norm = normalize_talkgroup(group)?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.joined_talkgroups.insert(norm.clone());
        }
        self.core.trace(&format!("[ROUNDTABLE] Joined talkgroup {norm}"));
        self.core.emit_status();
        Ok(norm)
    }

    /// Leave a joined `#TALKGROUP` roundtable channel.
    pub fn leave_talkgroup(&self, group: &str) -> Result<String, EngineError> {
        let norm = normalize_talkgroup(group)?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.joined_talkgroups.remove(&norm);
            st.pending_auto_relays
                .retain(|r| !r.msg.group.eq_ignore_ascii_case(&norm));
        }
        self.core.trace(&format!("[ROUNDTABLE] Left talkgroup {norm}"));
        self.core.emit_status();
        Ok(norm)
    }

    pub fn joined_talkgroups(&self) -> Vec<String> {
        self.core
            .state
            .lock()
            .unwrap()
            .joined_talkgroups
            .iter()
            .cloned()
            .collect()
    }

    /// Enable or disable attended-only 1-hop skip-zone roundtable auto-relay.
    /// Hard-refused in `--unattended` mode.
    pub fn set_relay_enabled(&self, enabled: bool) -> Result<bool, String> {
        {
            let mut st = self.core.state.lock().unwrap();
            if enabled && st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "1-hop skip-zone relay is attended-only and cannot be enabled in --unattended mode."
                        .to_owned(),
                );
            }
            st.relay_enabled = enabled;
            if !enabled {
                st.pending_auto_relays.clear();
            }
        }
        self.core.trace(&format!(
            "[ROUNDTABLE] Attended 1-hop skip-zone auto-relay {}",
            if enabled { "ENABLED" } else { "DISABLED" }
        ));
        self.core.emit_status();
        Ok(enabled)
    }

    /// Manually relay the most recently heard direct `#TALKGROUP` message (1 hop, attended-only).
    pub fn relay_last_talkgroup(&self, group_filter: Option<&str>) -> Result<u16, String> {
        let filter_norm = match group_filter {
            Some(g) if !g.trim().is_empty() => Some(normalize_talkgroup(g).map_err(|e| e.to_string())?),
            _ => None,
        };
        let msg = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Manual 1-hop relay is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            let Some(m) = st.last_relayable_msg.clone() else {
                return Err("No recent direct #TALKGROUP message available to relay.".to_owned());
            };
            if let Some(ref want) = filter_norm {
                if !m.group.eq_ignore_ascii_case(want) {
                    return Err(format!(
                        "Most recent relayable message was on {}, not {want}.",
                        m.group
                    ));
                }
            }
            m
        };
        let env = RelayEnvelope {
            orig: msg.orig.clone(),
            seq: msg.seq,
            hop: 1,
            stream_id: msg.stream_id,
            payload: msg.payload.clone(),
        };
        let wire_body = pack_relay_envelope(&env).map_err(|e| e.to_string())?;
        let seq = self
            .send_datagram(
                &msg.group,
                &wire_body,
                Some(msg.gear_id),
                StreamId::Relay as u8,
                None,
                0,
                false,
                Some(msg.carrier_hz),
                0.0,
            )
            .map_err(|e| e.to_string())?;
        {
            let mut st = self.core.state.lock().unwrap();
            st.relay_tx_count += 1;
            st.pending_auto_relays.retain(|r| {
                !(r.msg.orig == msg.orig && r.msg.seq == msg.seq && r.msg.group == msg.group)
            });
        }
        self.core.trace(&format!(
            "[RELAY] Queued manual 1-hop relay of {} (seq={}) to {}",
            msg.orig, msg.seq, msg.group
        ));
        self.core.emit_status();
        Ok(seq)
    }

    /// Segment and queue a FLAMP-style multicast bulletin (`StreamId::Bulletin = 13`) to `dst`
    /// (`#TALKGROUP`, `QST`, `ALL`, or `CQ`). Returns `(bid, total_blocks)`.
    /// Hard-refused in `--unattended` mode (attended-only; passive bulletin RX remains enabled).
    pub fn send_bulletin(
        &self,
        dst: &str,
        title: &str,
        payload: &[u8],
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
        compress: bool,
    ) -> Result<(u16, u16), String> {
        let dst_addr = CallsignAddress::parse(dst).map_err(|e| e.to_string())?;
        let dst_fmt = dst_addr.format_call();
        let now = self.core.clock.now();
        let (orig_call, eff_gear, block_size) = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Multicast bulletin origination is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            let g = gear.unwrap_or(st.control_gear);
            let bsz = if g.is_narrow() || st.narrow_only || st.narrow_locked {
                DEFAULT_BULLETIN_BLOCK_NARROW
            } else {
                DEFAULT_BULLETIN_BLOCK_WIDE
            };
            (st.local_addr.format_call(), g, bsz)
        };
        let tx_b = TxBulletin::prepare(&orig_call, &dst_fmt, title, payload, block_size, compress, now)?;
        let bid = tx_b.bid;
        let total_blocks = tx_b.total_blocks;
        let total_bytes = tx_b.total_bytes;
        let hdr_bytes = tx_b.pack_header().map_err(|e| e.to_string())?;
        let mut blk_frames = Vec::with_capacity(total_blocks as usize);
        for idx in 0..total_blocks {
            let b = tx_b
                .pack_block(idx)
                .ok_or_else(|| "missing prepared block".to_owned())?
                .map_err(|e| e.to_string())?;
            blk_frames.push(b);
        }

        // Queue header first, then all data blocks (all validated by regulatory policy inside send_datagram)
        self.send_datagram(
            &dst_fmt,
            &hdr_bytes,
            Some(eff_gear),
            StreamId::Bulletin as u8,
            None,
            0,
            false,
            carrier_hz,
            0.0,
        )
        .map_err(|e| e.to_string())?;
        for blk in blk_frames {
            self.send_datagram(
                &dst_fmt,
                &blk,
                Some(eff_gear),
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        }

        let tx_ev = BulletinEvent {
            phase: "tx_started".into(),
            bid,
            orig: orig_call,
            dst: dst_fmt.clone(),
            title: tx_b.title.clone(),
            total_blocks,
            received_blocks: total_blocks,
            missing_blocks: Vec::new(),
            want_header: false,
            total_bytes,
            sha256_hex: None,
            sha_ok: None,
            data_b64: None,
            requester: None,
            snr_db: None,
            error: None,
        };
        self.core.state.lock().unwrap().bulletins.register_tx(tx_b);
        if let Some(cb) = self.core.callbacks.lock().unwrap().on_bulletin_rx.clone() {
            cb(tx_ev);
        }
        self.core.trace(&format!(
            "[BULLETIN] Queued bid={bid} to {dst_fmt} ({total_bytes} B in {total_blocks} blocks @ {})",
            eff_gear.as_str()
        ));
        self.core.emit_status();
        Ok((bid, total_blocks))
    }

    /// Transmit a compact FLAMP-style missing-block fill request (`op="req"`) for an incomplete inbound bulletin.
    /// Hard-refused in `--unattended` mode.
    pub fn request_bulletin_fills(
        &self,
        orig: &str,
        bid: u16,
        dst: &str,
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<u16, String> {
        let req_bytes = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Bulletin fill requests are attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            st.bulletins.build_fill_request(orig, bid)?
        };
        let seq = self
            .send_datagram(
                dst,
                &req_bytes,
                gear,
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        self.core.trace(&format!(
            "[BULLETIN] Queued fill request for {orig} bid={bid} -> {dst}"
        ));
        self.core.emit_status();
        Ok(seq)
    }

    /// Rebroadcast missing blocks (and optionally header) for a local/completed bulletin.
    /// `orig` names the bulletin's author; `None` works only when one held bulletin has `bid`.
    /// Hard-refused in `--unattended` mode.
    #[allow(clippy::too_many_arguments)]
    pub fn send_bulletin_fills(
        &self,
        bid: u16,
        orig: Option<&str>,
        dst_override: Option<&str>,
        explicit_blocks: &[u16],
        include_header: bool,
        gear: Option<GearId>,
        carrier_hz: Option<f64>,
    ) -> Result<usize, String> {
        let clean_dst_override = dst_override.map(str::trim).filter(|s| !s.is_empty());
        if let Some(d) = clean_dst_override {
            CallsignAddress::parse(d)
                .map_err(|e| format!("Invalid bulletin fill destination {d:?}: {e}"))?;
        }
        let (default_dst, frames) = {
            let mut st = self.core.state.lock().unwrap();
            if st.unattended {
                st.regulatory_blocks += 1;
                return Err(
                    "Bulletin fill rebroadcast is attended-only and blocked in --unattended mode."
                        .to_owned(),
                );
            }
            if st.narrow_locked && gear.is_some_and(|g| !g.is_narrow()) {
                st.regulatory_blocks += 1;
                return Err(
                    "Wide gear refused for bulletin fills: --narrow-only ceiling is locked (<= 500 Hz)."
                        .to_owned(),
                );
            }
            st.bulletins
                .collect_fills(orig, bid, explicit_blocks, include_header)?
        };
        let target_dst = clean_dst_override.unwrap_or(&default_dst);
        let count = frames.len();
        for f in frames {
            self.send_datagram(
                target_dst,
                &f,
                gear,
                StreamId::Bulletin as u8,
                None,
                0,
                false,
                carrier_hz,
                0.0,
            )
            .map_err(|e| e.to_string())?;
        }
        self.core.trace(&format!(
            "[BULLETIN] Queued {count} fill frame(s) for bid={bid} -> {target_dst}"
        ));
        self.core.emit_status();
        Ok(count)
    }

    pub fn cancel_pending_tx(&self, seq: Option<u16>, kind: Option<&str>) -> usize {
        let now = self.core.clock.now();
        let norm_kind = kind.map(|k| k.trim().to_ascii_uppercase());
        let mut removed = Vec::new();
        let mut drained_acks: Vec<(u16, PendingAckDgram)> = Vec::new();
        let mut extra_timers = 0usize;
        {
            let mut st = self.core.state.lock().unwrap();
            if let Some(target) = seq {
                if norm_kind.as_deref().is_none_or(|k| k.starts_with("DGRAM")) {
                    let mut keep = Vec::new();
                    for d in st.pending_dgrams_tx.drain(..) {
                        let d_kind = format!("DGRAM/{}", port_name(d.frame.stream_id)).to_ascii_uppercase();
                        let kind_ok = norm_kind
                            .as_deref()
                            .is_none_or(|k| k == "DGRAM" || k == d_kind);
                        if d.frame.seq == target && kind_ok && removed.is_empty() {
                            removed.push(DroppedItem::Datagram(d));
                        } else {
                            keep.push(d);
                        }
                    }
                    st.pending_dgrams_tx = keep;
                    if let Some(pd) = st.pending_ack_dgrams.get(&target) {
                        let pd_kind = format!("DGRAM/{}", port_name(pd.frame.stream_id)).to_ascii_uppercase();
                        let kind_ok = norm_kind
                            .as_deref()
                            .is_none_or(|k| k == "DGRAM" || k == pd_kind);
                        if kind_ok {
                            if let Some(removed_pd) = st.pending_ack_dgrams.remove(&target) {
                                drained_acks.push((target, removed_pd));
                            }
                            st.recent_ack_req_dgrams.remove(&target);
                            if removed.is_empty() {
                                extra_timers += 1;
                            }
                        }
                    }
                }
                if (norm_kind.is_none() && removed.is_empty())
                    || norm_kind.as_deref() == Some("BEACON")
                {
                    let mut keep = Vec::new();
                    for b in st.pending_beacons_tx.drain(..) {
                        if b.seq_num == target && removed.is_empty() {
                            removed.push(DroppedItem::Beacon(b));
                        } else {
                            keep.push(b);
                        }
                    }
                    st.pending_beacons_tx = keep;
                }
                if (norm_kind.is_none() && removed.is_empty())
                    || norm_kind
                        .as_deref()
                        .is_some_and(|k| k != "BEACON" && !k.starts_with("DGRAM"))
                {
                    let mut keep = Vec::new();
                    for c in st.pending_control_tx.drain(..) {
                        let c_kind = control_kind(&c.frame).to_ascii_uppercase();
                        let kind_ok = norm_kind.as_deref().is_none_or(|k| k == c_kind);
                        if c.frame.seq == target && kind_ok && removed.is_empty() {
                            removed.push(DroppedItem::Control(c));
                        } else {
                            keep.push(c);
                        }
                    }
                    st.pending_control_tx = keep;
                }
            } else {
                let queued_seqs: BTreeSet<u16> = st.pending_dgrams_tx.iter().map(|d| d.frame.seq).collect();
                let drained: Vec<(u16, PendingAckDgram)> = st.pending_ack_dgrams.drain().collect();
                for (sq, _) in &drained {
                    st.recent_ack_req_dgrams.remove(sq);
                    if !queued_seqs.contains(sq) {
                        extra_timers += 1;
                    }
                }
                drained_acks = drained;
                removed.extend(st.pending_dgrams_tx.drain(..).map(DroppedItem::Datagram));
                removed.extend(st.pending_beacons_tx.drain(..).map(DroppedItem::Beacon));
                removed.extend(st.pending_control_tx.drain(..).map(DroppedItem::Control));
            }
        }
        let queued_seqs: BTreeSet<u16> = removed
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) => Some(d.frame.seq),
                _ => None,
            })
            .collect();
        let queued_ack_evts: Vec<DgramAckInfo> = removed
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) if d.frame.is_ack_req() => Some(DgramAckInfo {
                    src: d.frame.dst.format_call(),
                    ack_seq: d.frame.seq,
                    ok: false,
                    snr_db: None,
                    evm_db: None,
                    rec_gear: None,
                }),
                _ => None,
            })
            .collect();
        let n = removed.len() + extra_timers;
        for item in removed {
            self.core
                .drop_pending_item(item, "canceled", "canceled by operator", now);
        }
        self.core.emit_canceled_ack_dgrams(
            drained_acks,
            &queued_seqs,
            queued_ack_evts,
            "canceled",
            "canceled by operator",
        );
        if n > 0 {
            self.core.emit_status();
        }
        n
    }

    pub fn clear_tx_queue(&self, reason: &str) -> usize {
        self.core.clear_tx_queue_reason(reason)
    }

    pub fn set_monitor_dgrams(&self, enabled: bool) {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let ch = st.monitor_dgrams != enabled;
            st.monitor_dgrams = enabled;
            ch
        };
        if changed {
            self.core.emit_status();
        }
    }

    /// Reconfigure active 500 Hz narrowband monitor slots live without restarting the daemon or
    /// resetting the adaptive channel-busy noise floor.
    pub fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Result<Vec<f32>, String> {
        // A session on an off-center slot (e.g. S1 600 Hz) is only heard by that slot's detector:
        // never remove it mid-session, or the link goes deaf until it times out.
        {
            let st = self.core.state.lock().unwrap();
            let carrier = st.session_carrier_hz;
            if st.link_state != LinkState::Idle
                && (carrier - USB_CARRIER_HZ as f64).abs() > 50.0
                && !slots_hz.iter().any(|&f| (f - carrier).abs() <= 50.0)
            {
                return Err(format!(
                    "Cannot remove the {carrier:.0} Hz slot while a session is using it; \
                     change 4-Slot 500 Hz RX after the QSO ends"
                ));
            }
        }
        let Some(applied) = self.backend().set_narrow_slots_hz(slots_hz) else {
            return Err(
                "Live multi-slot 500 Hz RX switching is not supported by this backend".to_owned(),
            );
        };
        if applied.is_empty() {
            self.core
                .trace("[RX] Multi-slot 500 Hz RX disabled (single-carrier 1500 Hz mode).");
        } else {
            let list: Vec<String> = applied.iter().map(|f| format!("{f:.0} Hz")).collect();
            self.core.trace(&format!(
                "[RX] Multi-slot 500 Hz RX active: {}",
                list.join(", ")
            ));
        }
        self.core.emit_status();
        Ok(applied)
    }

    pub fn set_ignore_busy(&self, enabled: bool) -> bool {
        let (ok, changed) = {
            let mut st = self.core.state.lock().unwrap();
            if enabled && st.unattended {
                (false, false)
            } else {
                let ch = st.ignore_busy != enabled;
                st.ignore_busy = enabled;
                (true, ch)
            }
        };
        if !ok {
            self.core
                .trace("[BUSY] Override refused: not available in --unattended mode.");
            return false;
        }
        self.core.trace(&format!(
            "[BUSY] Operator override {}{}",
            if enabled {
                "ON: listen before transmitting!"
            } else {
                "OFF"
            },
            if changed { "" } else { " (already set)" }
        ));
        if changed {
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("enabled".to_owned(), json!(enabled));
                logger.log_event("busy_override", m);
            }
            self.core.emit_status();
        }
        true
    }

    pub fn set_tx_hold(&self, enabled: bool) -> bool {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let ch = st.tx_hold != enabled;
            st.tx_hold = enabled;
            self.core.backend.set_tx_inhibit(enabled);
            ch
        };
        if changed {
            self.core.trace(&format!(
                "[TX QUEUE] TX Hold {}",
                if enabled {
                    "ON: nothing will key; queued items stay pending"
                } else {
                    "OFF"
                }
            ));
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("enabled".to_owned(), json!(enabled));
                logger.log_event("tx_hold", m);
            }
            if enabled && self.core.backend.is_tx_active() {
                self.core.backend.abort_tx();
                self.core
                    .trace("[TX QUEUE] TX Hold aborted the burst in progress and dropped PTT");
            }
        }
        enabled
    }

    pub fn is_calibrating_tx(&self) -> bool {
        self.core.state.lock().unwrap().calibrating_tx
    }

    pub fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String, Option<f64>) {
        if self.is_calibrating_tx() || self.core.backend.is_tx_active() {
            return (
                false,
                "Cannot QSY while transmitting or calibrating TX".to_owned(),
                self.core.backend.get_dial_freq_hz(),
            );
        }
        let (ok, detail) = self.core.backend.set_dial_freq_hz(freq_hz);
        let actual = self.core.backend.get_dial_freq_hz();
        if ok {
            self.core.check_busy_context();
            self.core.service_tx_queue(self.core.clock.now(), false);
            self.core.cancel_stale_ack_dgrams_on_context_change(
                actual.or_else(|| self.core.backend.cached_dial_freq_hz()),
            );
            let shown = actual.unwrap_or(freq_hz);
            self.core
                .trace(&format!("[QSY] Tuned to {:.4} MHz ({detail})", shown / 1e6));
            if let Some(logger) = &self.core.logger {
                let mut m = JsonMap::new();
                m.insert("freq_hz".to_owned(), json!(round1(shown)));
                m.insert("source".to_owned(), json!(detail));
                logger.log_event("qsy", m);
            }
            return (true, detail, actual);
        }
        self.core.trace(&format!(
            "[QSY] Refused/failed ({:.4} MHz): {detail}",
            freq_hz / 1e6
        ));
        (false, detail, actual)
    }

    /// Return the current coordinated CAT QSY auto-accept configuration.
    pub fn qsy_config(&self) -> QsyConfig {
        self.core.state.lock().unwrap().qsy_config.clone()
    }

    /// Update coordinated CAT QSY policy (`auto_accept_same_band` and `auto_bands` antenna whitelist).
    pub fn set_qsy_config(
        &self,
        auto_accept_same_band: Option<bool>,
        auto_bands: Option<Vec<String>>,
    ) -> Result<QsyConfig, String> {
        let norm_bands = match auto_bands {
            Some(list) => Some(normalize_auto_bands(&list)?),
            None => None,
        };
        let cfg = {
            let mut st = self.core.state.lock().unwrap();
            let same_changes = auto_accept_same_band
                .is_some_and(|a| a != st.qsy_config.auto_accept_same_band);
            let bands_changes = norm_bands
                .as_ref()
                .is_some_and(|b| b != &st.qsy_config.auto_bands);
            if st.unattended && (same_changes || bands_changes) {
                st.regulatory_blocks += 1;
                return Err(
                    "Changing coordinated QSY auto-accept policy is blocked in --unattended mode."
                        .to_owned(),
                );
            }
            if let Some(a) = auto_accept_same_band {
                st.qsy_config.auto_accept_same_band = a;
            }
            if let Some(b) = norm_bands {
                st.qsy_config.auto_bands = b;
            }
            st.qsy_config.clone()
        };
        self.core.trace(&format!(
            "[QSY] Policy updated: auto_same_band={}, auto_bands={:?}",
            cfg.auto_accept_same_band, cfg.auto_bands
        ));
        self.core.emit_status();
        Ok(cfg)
    }

    /// Initiate a fail-safe coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`) on the active 1-to-1 session.
    ///
    /// Requires live CAT control, an active `CONNECTED` session, and a legally authorized target
    /// frequency under the active regional bandplan profile. Cross-band targets outside
    /// `auto_bands` (and frequencies carrying a voluntary bandplan advisory) require `confirmed = true`.
    pub fn propose_qsy(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
    ) -> Result<u16, String> {
        self.propose_qsy_detailed(target_freq_hz, fallback_sec, narrow, reason, confirmed)
            .map_err(|e| e.message)
    }

    /// Like [`Self::propose_qsy`], but the error says whether resending with
    /// `confirmed = true` would get past it (cross-band without `auto_bands`, or a voluntary
    /// bandplan advisory), so a frontend can offer a confirm dialog instead of a dead end.
    pub fn propose_qsy_detailed(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
    ) -> Result<u16, QsyProposeError> {
        let mut needs_confirm = false;
        self.propose_qsy_inner(
            target_freq_hz,
            fallback_sec,
            narrow,
            reason,
            confirmed,
            &mut needs_confirm,
        )
        .map_err(|message| QsyProposeError {
            message,
            needs_confirm,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn propose_qsy_inner(
        &self,
        target_freq_hz: f64,
        fallback_sec: Option<u16>,
        narrow: Option<bool>,
        reason: Option<&str>,
        confirmed: bool,
        needs_confirm: &mut bool,
    ) -> Result<u16, String> {
        if self.is_calibrating_tx() || self.core.backend.is_tx_active() {
            return Err("Cannot propose QSY while transmitting or calibrating TX.".to_owned());
        }
        let valid_band_range = (1_800_000.0..=54_000_000.0).contains(&target_freq_hz)
            || (70_000_000.0..=71_000_000.0).contains(&target_freq_hz);
        if !target_freq_hz.is_finite() || !valid_band_range {
            return Err(format!(
                "Target QSY frequency {:.4} MHz is outside HF/6m/4m (1.8-54.0 / 70.0-71.0 MHz).",
                target_freq_hz / 1e6
            ));
        }
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let old_freq_hz = self.core.backend.get_dial_freq_hz();
        if !has_live_cat || old_freq_hz.is_none() {
            return Err(
                "Coordinated CAT QSY requires live CAT frequency control (FLRIG / rigctld / CI-V / Kenwood)."
                    .to_owned(),
            );
        }
        let old_hz = old_freq_hz.unwrap();
        let target_hz = target_freq_hz.round();
        if (target_hz - old_hz).abs() < 500.0 {
            return Err(format!(
                "Target {:.4} MHz is within 500 Hz of current dial {:.4} MHz.",
                target_hz / 1e6,
                old_hz / 1e6
            ));
        }

        let fb_sec = fallback_sec
            .unwrap_or(QSY_DEFAULT_FALLBACK_SEC)
            .clamp(QSY_MIN_FALLBACK_SEC, QSY_MAX_FALLBACK_SEC);
        let reason_str: String = reason
            .unwrap_or("")
            .trim()
            .chars()
            .take(crate::qsy::MAX_QSY_REASON_CHARS)
            .collect();
        let now = self.core.clock.now();

        let (qid, ev) = {
            let mut st = self.core.state.lock().unwrap();
            if st.link_state != LinkState::Connected || st.session_id == 0 {
                return Err("Coordinated QSY requires an active CONNECTED session.".to_owned());
            }
            let Some(peer) = st.peer_addr.clone() else {
                return Err("Coordinated QSY requires an active connected peer.".to_owned());
            };
            if !st.qsy_state.is_idle() {
                return Err(format!(
                    "Coordinated QSY already in progress ({}).",
                    st.qsy_state.label()
                ));
            }
            if st.qsy_guard.is_some() {
                return Err(
                    "Waiting for peer to confirm previous QSY commit — try again in a moment."
                        .to_owned(),
                );
            }
            let old_narrow = st.narrow_only;
            let target_narrow = narrow.unwrap_or(st.narrow_only || st.narrow_locked);
            if st.narrow_locked && !target_narrow {
                st.regulatory_blocks += 1;
                return Err(
                    "Wide QSY refused: --narrow-only ceiling is locked (<= 500 Hz).".to_owned(),
                );
            }
            let probe_gear = if target_narrow { GearId::N1 } else { GearId::G1 };
            let probe_carrier_hz = if target_narrow {
                st.session_carrier_hz
            } else {
                USB_CARRIER_HZ as f64
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz: Some(target_hz),
                    has_live_cat: true,
                    gear: probe_gear,
                    carrier_hz: probe_carrier_hz,
                    tx_kind: "data",
                    stream_id: Some(StreamId::Chat as u8),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed {
                st.regulatory_blocks += 1;
                return Err(format!(
                    "Target {:.4} MHz blocked by {}: {}",
                    target_hz / 1e6,
                    st.profile.name,
                    dec.reason
                ));
            }
            let advisory = evaluate_bandplan_advisory(
                &st.profile,
                Some(target_hz),
                probe_carrier_hz,
                target_narrow,
            )
            .map(|a| a.message);
            let old_band = freq_to_band_name(old_hz);
            let new_band = freq_to_band_name(target_hz);
            let is_cross_band = old_band != new_band || old_band.is_none();

            if st.unattended && is_cross_band && !st.qsy_config.band_is_whitelisted(new_band) {
                st.regulatory_blocks += 1;
                return Err(format!(
                    "Cross-band QSY ({} -> {}) is blocked in --unattended mode unless '{}' is in auto_bands.",
                    old_band.unwrap_or("?"),
                    new_band.unwrap_or("?"),
                    new_band.unwrap_or("band")
                ));
            }
            if is_cross_band && !st.qsy_config.band_is_whitelisted(new_band) && !confirmed {
                *needs_confirm = true;
                return Err(format!(
                    "Cross-band QSY ({} -> {}) requires explicit confirmation (antenna/ATU check) or adding '{}' to auto_bands.",
                    old_band.unwrap_or("?"),
                    new_band.unwrap_or("?"),
                    new_band.unwrap_or("band")
                ));
            }
            if let Some(ref adv) = advisory {
                if !confirmed {
                    *needs_confirm = true;
                    return Err(format!(
                        "Bandplan advisory at {:.4} MHz: {adv} — confirm explicitly or select 500 Hz Narrow.",
                        target_hz / 1e6
                    ));
                }
            }

            let qid = st.alloc_qsy_qid();
            let req_payload = QsyReqPayload {
                qid,
                freq_hz: target_hz as u64,
                fallback_sec: fb_sec,
                narrow: target_narrow,
                reason: reason_str.clone(),
            };
            let seq = st.alloc_seq();
            let mut frame = L2Frame::new(FrameType::QsyReq, st.session_local_addr(), peer.clone());
            frame.seq = seq;
            frame.session_id = st.session_id;
            frame.meta = pack_qsy_req_meta(&req_payload);
            let ctrl_g = st.control_gear;
            let c_hz = st.session_carrier_hz;
            st.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, true, false, Some(old_hz));

            let (retry_sec, timeout_sec) = qsy_proposal_timing(ctrl_g);
            st.qsy_state = QsyState::Proposing {
                qid,
                peer: peer.format_call(),
                old_freq_hz: old_hz,
                target_freq_hz: target_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec: fb_sec,
                reason: reason_str.clone(),
                advisory: advisory.clone(),
                next_retry_at: now + Duration::from_secs_f64(retry_sec),
                retries_sent: 0,
                deadline: now + Duration::from_secs_f64(timeout_sec),
            };
            let ev = QsyPhaseEvent::new(
                "proposed",
                qid,
                peer.format_call(),
                old_hz,
                target_hz,
                target_narrow,
                fb_sec,
                false,
                advisory,
                if reason_str.is_empty() {
                    None
                } else {
                    Some(reason_str)
                },
            );
            (qid, ev)
        };

        self.core.trace(&format!(
            "[QSY] Proposed coordinated QSY qid={qid}: {:.4} -> {:.4} MHz (fallback {}s)",
            old_hz / 1e6,
            target_hz / 1e6,
            fb_sec
        ));
        self.core.emit_qsy(ev);
        self.core.emit_status();
        Ok(qid)
    }

    /// Accept or decline an incoming coordinated QSY request awaiting operator confirmation.
    pub fn respond_qsy(&self, accept: bool, qid_filter: Option<u16>) -> Result<(), String> {
        let has_live_cat = self.core.backend.has_live_cat_freq();
        let ev = {
            let mut st = self.core.state.lock().unwrap();
            let QsyState::AwaitingApproval {
                qid,
                peer,
                old_freq_hz,
                target_freq_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec,
                reason,
                advisory,
                ..
            } = st.qsy_state.clone()
            else {
                return Err("No incoming QSY request is awaiting approval.".to_owned());
            };
            if qid_filter.is_some_and(|q| q != qid) {
                return Err(format!("QSY qid mismatch (active qid={qid})."));
            }
            let Some(peer_addr) = st.peer_addr.clone() else {
                st.qsy_state = QsyState::Idle;
                return Err("Session is no longer connected.".to_owned());
            };

            if !accept {
                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                frame.seq = seq;
                frame.session_id = st.session_id;
                frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid,
                    ok: false,
                    stage: QsyAckStage::Reject,
                    freq_hz: target_freq_hz as u64,
                    reason: "operator_declined".into(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_with_reply_locked(
                    frame,
                    ctrl_g,
                    c_hz,
                    true,
                    false,
                    Some(old_freq_hz),
                );
                st.qsy_state = QsyState::Idle;
                QsyPhaseEvent::new(
                    "rejected",
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    Some("operator_declined".into()),
                )
            } else {
                if !has_live_cat {
                    return Err("Live CAT control is unavailable — cannot accept QSY.".to_owned());
                }
                let probe_gear = if target_narrow { GearId::N1 } else { GearId::G1 };
                let probe_carrier_hz = if target_narrow {
                    st.session_carrier_hz
                } else {
                    USB_CARRIER_HZ as f64
                };
                let dec = evaluate_tx_policy_with_profile(
                    &st.profile,
                    st.enforce_bandplan,
                    TxPolicyInput {
                        unattended: st.unattended,
                        narrow_locked: st.narrow_locked,
                        dial_hz: Some(target_freq_hz),
                        has_live_cat: true,
                        gear: probe_gear,
                        carrier_hz: probe_carrier_hz,
                        tx_kind: "data",
                        stream_id: Some(StreamId::Chat as u8),
                        is_interrogation_reply: st.connect_originator == "remote",
                    },
                );
                if !dec.allowed {
                    st.regulatory_blocks += 1;
                    return Err(format!(
                        "Cannot accept QSY to {:.4} MHz: {}",
                        target_freq_hz / 1e6,
                        dec.reason
                    ));
                }

                let seq = st.alloc_seq();
                let mut frame = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                frame.seq = seq;
                frame.session_id = st.session_id;
                frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid,
                    ok: true,
                    stage: QsyAckStage::Accept,
                    freq_hz: target_freq_hz as u64,
                    reason: String::new(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                let accept_ctrl_id = st.queue_control_tx_with_reply_locked(
                    frame,
                    ctrl_g,
                    c_hz,
                    true,
                    false,
                    Some(old_freq_hz),
                );
                st.qsy_state = QsyState::TuningAfterAccept {
                    qid,
                    peer: peer.clone(),
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason: reason.clone(),
                    advisory: advisory.clone(),
                    accept_ctrl_id,
                    deadline: self.core.clock.now()
                        + Duration::from_secs_f64(QSY_ACCEPT_TX_TIMEOUT_SEC),
                };
                QsyPhaseEvent::new(
                    "accepted",
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    if reason.is_empty() { None } else { Some(reason) },
                )
            }
        };

        self.core.trace(&format!(
            "[QSY] Operator {} incoming QSY qid={} ({:.4} -> {:.4} MHz)",
            if accept { "ACCEPTED" } else { "DECLINED" },
            ev.qid,
            ev.from_hz / 1e6,
            ev.to_hz / 1e6
        ));
        self.core.emit_qsy(ev);
        self.core.emit_status();
        Ok(())
    }

    /// Cancel an active coordinated QSY (rolling back CAT immediately if currently probing).
    pub fn cancel_qsy(&self) -> Result<(), String> {
        enum CancelAction {
            Idle,
            DeclineApproval,
            RollbackProbing,
            Cancelled(QsyPhaseEvent, u16),
        }
        let action = {
            let mut st = self.core.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Idle => CancelAction::Idle,
                QsyState::AwaitingApproval { .. } => CancelAction::DeclineApproval,
                QsyState::Probing { .. } => CancelAction::RollbackProbing,
                QsyState::Proposing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                }
                | QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.pending_control_tx.retain(|c| {
                        !matches!(c.frame.ftype, FrameType::QsyReq | FrameType::QsyAck)
                    });
                    st.qsy_state = QsyState::Idle;
                    // Tell the peer, so it drops its approval prompt / never retunes alone.
                    st.queue_qsy_ack_locked(
                        qid,
                        QsyAckStage::Reject,
                        false,
                        target_freq_hz as u64,
                        "cancelled",
                        true,
                        Some(old_freq_hz),
                    );
                    let ev = QsyPhaseEvent::new(
                        "cancelled",
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        Some("operator_cancelled".into()),
                    );
                    CancelAction::Cancelled(ev, qid)
                }
            }
        };
        match action {
            CancelAction::Idle => Err("No coordinated QSY is in progress.".to_owned()),
            CancelAction::DeclineApproval => self.respond_qsy(false, None),
            CancelAction::RollbackProbing => {
                self.core
                    .rollback_qsy_to_old_freq(self.core.clock.now(), "operator_cancelled");
                Ok(())
            }
            CancelAction::Cancelled(ev, qid) => {
                self.core
                    .trace(&format!("[QSY] Cancelled coordinated QSY qid={qid}"));
                self.core.emit_qsy(ev);
                self.core.emit_status();
                Ok(())
            }
        }
    }

    pub fn set_tx_gain(&self, gain: f64) -> f64 {
        let applied = self.core.backend.set_tx_gain(gain);
        self.core
            .trace(&format!("[TX] Digital TX gain set to {applied:.2}"));
        self.core.emit_status();
        applied
    }

    pub fn start_calibrate_tx(
        &self,
        mode: &str,
        duration_sec: Option<f64>,
        gain: Option<f64>,
    ) -> Result<JsonValue, String> {
        let m = if mode.trim().is_empty() {
            "burst_g4".to_owned()
        } else {
            mode.trim().to_ascii_lowercase()
        };
        if m != "burst_g4" && m != "tone" {
            return Err(format!("Unsupported CALIBRATE_TX mode: {mode:?}"));
        }
        let (narrow_only, narrow_locked, callsign, profile, enforce_bandplan) = {
            let st = self.core.state.lock().unwrap();
            if st.unattended {
                return Err("CALIBRATE_TX is disabled in --unattended mode".to_owned());
            }
            if st.tx_hold {
                return Err("CALIBRATE_TX is blocked while TX Hold is enabled".to_owned());
            }
            if self.core.stopping.load(Ordering::SeqCst) {
                return Err("Modem is stopping".to_owned());
            }
            if st.calibrating_tx || self.core.backend.is_tx_active() {
                return Err("Transmitter is already active".to_owned());
            }
            (
                st.narrow_only,
                st.narrow_locked,
                st.local_addr.format_call(),
                st.profile.clone(),
                st.enforce_bandplan,
            )
        };
        let cal_gear = if narrow_only { GearId::N1 } else { GearId::G4 };
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked,
                dial_hz: self.core.backend.get_dial_freq_hz(),
                has_live_cat: self.core.backend.has_live_cat_freq(),
                gear: cal_gear,
                carrier_hz: USB_CARRIER_HZ as f64,
                tx_kind: "dgram",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        if !dec.allowed {
            return Err(dec.reason);
        }
        if let Some(g) = gain {
            self.core.backend.set_tx_gain(g);
        }
        let wd_sec = self.core.backend.get_tx_timeout_sec();
        let req_dur = duration_sec.unwrap_or_else(|| wd_sec.min(15.0));
        let max_sec = req_dur.min(wd_sec).max(1.0);
        let (loop_audio, cal_gear) = {
            let phy = self.core.phy.lock().unwrap();
            build_calibration_waveform(&m, &callsign, narrow_only, Some(&phy))
                .map_err(|e| e.to_string())?
        };
        {
            let mut st = self.core.state.lock().unwrap();
            if self.core.stopping.load(Ordering::SeqCst)
                || st.tx_hold
                || st.calibrating_tx
                || self.core.backend.is_tx_active()
            {
                return Err("Transmitter is already active".to_owned());
            }
            st.calibrating_tx = true;
            st.cal_mode = Some(m.clone());
        }

        let core = Arc::clone(&self.core);
        let m_worker = m.clone();
        let tx_gain_used = self.core.backend.get_tx_gain();
        let handle = thread::Builder::new()
            .name("ohf-calibrate-tx".to_owned())
            .spawn(move || {
                core.trace(&format!(
                    "[CALIBRATE] Live TX started (mode={}, gear={}, max={:.1}s, tx_gain={:.2})",
                    m_worker,
                    cal_gear.as_str(),
                    max_sec,
                    tx_gain_used
                ));
                core.emit_ptt(true);
                core.emit_status();
                let res = core.backend.transmit_continuous(&loop_audio, max_sec);
                {
                    let mut st = core.state.lock().unwrap();
                    st.calibrating_tx = false;
                    st.cal_mode = None;
                    if res.keyed {
                        st.id_tracker.record_tx(core.clock.now(), false);
                    }
                }
                if let Some(logger) = &core.logger {
                    let mut m = JsonMap::new();
                    m.insert("mode".to_owned(), json!(m_worker));
                    m.insert("gear".to_owned(), json!(cal_gear.as_str()));
                    if m_worker == "burst_g4" {
                        m.insert("seq".to_owned(), json!(1));
                    }
                    m.insert("tx_gain".to_owned(), json!(round3(tx_gain_used)));
                    m.insert("max_sec".to_owned(), json!(round2(max_sec)));
                    m.insert("elapsed_sec".to_owned(), json!(round2(res.elapsed_sec)));
                    m.insert("timed_out".to_owned(), json!(res.timed_out));
                    m.insert("keyed".to_owned(), json!(res.keyed));
                    logger.log_event("tx_calibrate", m);
                }
                core.emit_ptt(false);
                core.trace(&format!(
                    "[CALIBRATE] Live TX stopped (mode={}, elapsed={:.2}s, timed_out={})",
                    m_worker, res.elapsed_sec, res.timed_out
                ));
                core.emit_status();
            })
            .map_err(|e| e.to_string())?;
        *self.cal_thread.lock().unwrap() = Some(handle);

        Ok(json!({
            "mode": m,
            "gear": cal_gear.as_str(),
            "duration_sec": round2(max_sec),
            "max_sec": round2(max_sec),
            "tx_gain": round3(self.core.backend.get_tx_gain()),
        }))
    }

    pub fn stop_calibrate_tx(&self) {
        self.core.backend.abort_tx();
        if let Some(h) = self.cal_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    pub fn configure_beacon(
        &self,
        grid: &str,
        pwr_dbm: u8,
        interval_sec: f64,
        caps: u8,
        narrow_mode: bool,
        carrier_hz: f64,
    ) -> BeaconConfig {
        let mut st = self.core.state.lock().unwrap();
        let iv = interval_sec.max(0.0);
        let next_tx_mono = if iv > 0.0 {
            let jitter = st.rng.gen_uniform(0.9, 1.1);
            Some(self.core.clock.now() + Duration::from_secs_f64(iv * jitter))
        } else {
            None
        };
        st.beacon_cfg = BeaconConfig {
            enabled: iv > 0.0,
            grid: grid.trim().to_owned(),
            pwr_dbm: pwr_dbm.min(63),
            caps,
            interval_sec: iv,
            narrow_mode,
            carrier_hz,
            next_tx_mono,
        };
        st.beacon_cfg.clone()
    }

    pub fn send_beacon_now(
        &self,
        grid: Option<&str>,
        pwr_dbm: Option<u8>,
        caps: Option<u8>,
        narrow_mode: Option<bool>,
        carrier_hz: Option<f64>,
    ) -> u16 {
        let dial_hz = self.core.backend.cached_dial_freq_hz();
        let (bseq, rec, exp) = {
            let mut st = self.core.state.lock().unwrap();
            st.beacon_seq = (st.beacon_seq + 1) & 0xFF;
            let bseq = st.beacon_seq;
            let use_narrow = narrow_mode.unwrap_or(st.beacon_cfg.narrow_mode);
            let b_grid = grid
                .map(|g| g.trim().to_owned())
                .unwrap_or_else(|| st.beacon_cfg.grid.clone());
            let b_pwr = pwr_dbm.unwrap_or(st.beacon_cfg.pwr_dbm).min(63);
            let b_caps = caps.unwrap_or(st.beacon_cfg.caps);
            let b_hz = carrier_hz.unwrap_or(st.beacon_cfg.carrier_hz);
            let id = st.alloc_item_id();
            let ctx_ignore = st.ignore_busy;
            let ctx_narrow = st.narrow_only;
            st.pending_beacons_tx.push(PendingBeacon {
                id,
                grid: b_grid,
                pwr_dbm: b_pwr,
                caps: b_caps,
                seq_num: bseq,
                narrow_mode: use_narrow,
                carrier_hz: b_hz,
                held_since: None,
                ctx_dial_hz: dial_hz,
                ctx_ignore_busy: ctx_ignore,
                ctx_narrow,
            });
            let gear = if use_narrow { GearId::G0 } else { GearId::G1 };
            let rec = st.record_tx_item_locked("queued", "BEACON", bseq, gear, 0, "", 0.0, None);
            (bseq, rec, st.expire_setting())
        };
        self.core.log_tx_item(&rec, exp);
        bseq
    }

    pub fn get_heard(&self, max_age_sec: Option<f64>) -> Vec<JsonValue> {
        let now = self.core.clock.now();
        let mut items: Vec<HeardStation> = self
            .core
            .state
            .lock()
            .unwrap()
            .heard
            .values()
            .cloned()
            .collect();
        if let Some(max_age) = max_age_sec {
            items.retain(|h| now.saturating_duration_since(h.last_seen_mono).as_secs_f64() <= max_age);
        }
        items.sort_by_key(|a| std::cmp::Reverse(a.last_seen_mono));
        items.iter().map(|h| h.to_json_value(now)).collect()
    }

    pub fn stream_tx_unacked_bytes(&self, stream_id: u8) -> u64 {
        self.core
            .state
            .lock()
            .unwrap()
            .stream_tx_unacked_bytes_locked(stream_id)
    }

    pub fn is_tx_held(&self) -> bool {
        self.core.is_tx_held()
    }

    pub fn is_burst_active(&self) -> bool {
        self.core.backend.is_burst_active()
    }

    /// True if the most recently decoded RX burst was a non-beacon, non-self `HDR_ONLY` burst
    /// (valid L1 header CRC, failed payload CRC).
    pub fn last_rx_was_hdr_only(&self) -> bool {
        self.core.state.lock().unwrap().last_rx_was_hdr_only
    }

    pub fn is_tx_active(&self) -> bool {
        self.core.backend.is_tx_active()
    }

    pub fn is_tx_idle(&self) -> bool {
        let st = self.core.state.lock().unwrap();
        st.in_flight.is_none()
            && st.retry_subframes.is_empty()
            && st.pending_control_tx.is_empty()
            && st.pending_dgrams_tx.is_empty()
            && st.pending_beacons_tx.is_empty()
            && st.streams.values().all(|s| !s.has_tx_data())
    }

    pub fn set_acm_mode(&self, mode: AcmMode) {
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let prev = st.acm_mode;
            st.acm_mode = mode;
            st.acm.mode = mode;
            if prev != mode {
                st.rx_channel_tracker.reset();
                st.last_ml_decision = None;
            }
            prev != mode
        };
        if changed {
            self.core.trace(&format!(
                "[ACM] Policy mode set to {} (model {})",
                mode.as_str(),
                ML_ACM_MODEL_VERSION
            ));
            self.core.emit_status();
        }
    }

    pub fn acm_mode(&self) -> AcmMode {
        self.core.state.lock().unwrap().acm_mode
    }

    /// Switch ML channel-busy classification policy live (`"classic"`, `"shadow"`, or `"ml"`).
    pub fn set_busy_ml_mode(&self, mode: &str) -> Result<String, String> {
        let norm = match mode.trim().to_ascii_lowercase().as_str() {
            "classic" | "rule" | "rules" | "off" => "classic",
            "shadow" | "log" | "eval" => "shadow",
            "ml" | "active" | "on" => "ml",
            _ => {
                return Err(format!(
                    "invalid BUSY ML mode {mode:?} (expected classic|shadow|ml)"
                ));
            }
        };
        let changed = {
            let mut st = self.core.state.lock().unwrap();
            let prev = st.busy_ml_mode.clone();
            // Apply to backend while holding state lock so concurrent callers cannot desync
            // `LinkStatus.busy_ml_mode` from `ChannelBusyDetector` (matches `set_busy_settings`).
            let applied = self.core.backend.request_busy_ml_mode(norm);
            if !applied && norm != "classic" {
                return Err(
                    "channel-BUSY detector is not active on this backend (staying in classic)"
                        .to_owned(),
                );
            }
            st.busy_ml_mode = norm.to_owned();
            prev != norm
        };
        if changed {
            self.core.trace(&format!(
                "[BUSY] ML policy mode set to {norm} (model {})",
                self.core
                    .backend
                    .busy_ml_model_version()
                    .unwrap_or("n/a")
            ));
            self.core.emit_status();
        }
        Ok(norm.to_owned())
    }

    pub fn busy_ml_mode(&self) -> String {
        self.core.state.lock().unwrap().busy_ml_mode.clone()
    }

    pub fn busy_ml_model_version(&self) -> Option<&'static str> {
        self.core.backend.busy_ml_model_version()
    }

    pub fn get_status(&self) -> LinkStatus {
        self.core.get_status()
    }

    /// Force the § 97.119 periodic ID timer to look overdue (for tests).
    pub fn force_periodic_id_due(&self) {
        let mut st = self.core.state.lock().unwrap();
        st.id_tracker.tx_since_last_id = true;
        st.id_tracker.last_id_monotonic =
            Some(self.core.clock.now() - Duration::from_secs_f64(st.id_tracker.max_interval_sec + 10.0));
    }

    /// True while OHFD deep-SNR scans should pause: a link is not idle, or the RX path recently
    /// shed scans under CPU load. Cheap (one state lock + RX-health snapshot) so the OHFD worker can
    /// poll it per audio block instead of building a full [`LinkStatus`] with `get_status`.
    pub fn ohfd_scans_should_pause(&self) -> bool {
        let busy_link = self.core.state.lock().unwrap().link_state != LinkState::Idle;
        busy_link || self.core.backend.rx_health().rx_scans_shed_recent > 0
    }

    /// Test helper: expose current link state.
    pub fn link_state(&self) -> LinkState {
        self.core.state.lock().unwrap().link_state
    }

    /// True when the session is actively tearing down (`LinkState::Disconnecting`) or flushing a
    /// small closing message before transmitting `DISCONNECT` (`pending_graceful_disconnect`, #154).
    pub fn is_disconnecting(&self) -> bool {
        let st = self.core.state.lock().unwrap();
        st.link_state == LinkState::Disconnecting || st.pending_graceful_disconnect.is_some()
    }

    /// Test helper: expose current ACM TX gear.
    pub fn current_tx_gear(&self) -> GearId {
        self.core.state.lock().unwrap().acm.current_gear().gear_id
    }

    /// Local station address (base callsign + native SSID).
    pub fn local_address(&self) -> CallsignAddress {
        self.core.state.lock().unwrap().local_addr.clone()
    }

    /// Whether `base_call` (no SSID) is this station's callsign or one of its registered aliases.
    /// Deep-SNR `OHFD` frames may only identify as the station itself (§97.119).
    pub fn is_own_base_callsign(&self, base_call: &str) -> bool {
        let c = base_call.trim().to_ascii_uppercase();
        let st = self.core.state.lock().unwrap();
        !c.is_empty()
            && (st.local_addr.callsign == c || st.local_aliases.iter().any(|a| a.callsign == c))
    }

    /// Gate for a Deep-SNR `OHFD` beacon, which is keyed outside the ARQ engine's own TX path.
    /// Applies the same refusals as other operator-initiated TX (unattended, TX Hold, transmitter
    /// busy), requires an idle link with no queued L2 TX, and evaluates the bandplan policy for a
    /// narrow emission at `carrier_hz`.
    ///
    /// Intentionally does NOT refuse on `is_channel_busy()`: the passband BUSY detector monitors
    /// `300–2480 Hz` (Narrow) / `300–2700 Hz` (Wide), so blocking on it wrongly locks out `OHFD`
    /// beacons at `2500–2700 Hz` whenever an `OHF500` QSO is active lower in the passband or
    /// another asynchronous `OHFD` signal occupies a different slice of the 200 Hz OHFD sub-band.
    pub fn check_ohfd_tx_allowed(&self, carrier_hz: f64) -> Result<(), String> {
        let (narrow_locked, profile, enforce_bandplan) = {
            let st = self.core.state.lock().unwrap();
            if st.unattended {
                return Err("OHFD_TX refused in unattended mode".to_owned());
            }
            if st.tx_hold {
                return Err("TX Hold is active".to_owned());
            }
            if self.core.stopping.load(Ordering::SeqCst) {
                return Err("Modem is stopping".to_owned());
            }
            if st.calibrating_tx || self.core.backend.is_tx_active() {
                return Err("Transmitter is already active".to_owned());
            }
            if st.link_state != LinkState::Idle {
                return Err(format!(
                    "OHFD_TX refused while a link session is {}",
                    st.link_state.as_str()
                ));
            }
            if st.busy_hold_started.is_some() {
                return Err("OHFD_TX refused: queued TX is waiting for a busy channel".to_owned());
            }
            (st.narrow_locked, st.profile.clone(), st.enforce_bandplan)
        };
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended: false,
                narrow_locked,
                dial_hz: self.core.backend.get_dial_freq_hz(),
                has_live_cat: self.core.backend.has_live_cat_freq(),
                gear: GearId::N1,
                carrier_hz,
                tx_kind: "ohfd",
                stream_id: None,
                is_interrogation_reply: false,
            },
        );
        if !dec.allowed {
            return Err(dec.reason);
        }
        Ok(())
    }

    /// Local station callsign string.
    pub fn local_callsign(&self) -> String {
        self.core.state.lock().unwrap().local_addr.format_call()
    }

    /// Active called station alias (if different from primary callsign) or primary callsign.
    pub fn active_called_callsign(&self) -> String {
        let st = self.core.state.lock().unwrap();
        st.active_called_addr
            .as_ref()
            .unwrap_or(&st.local_addr)
            .format_call()
    }

    /// The session peer advertised the wide-ladder N1 bridge ([`FLAG_WIDE_N1_BRIDGE`]).
    pub fn peer_supports_wide_n1(&self) -> bool {
        self.core.state.lock().unwrap().peer_wide_n1_bridge
    }

    /// `"local"` or `"remote"` depending on who initiated the active session.
    pub fn connect_originator(&self) -> String {
        self.core.state.lock().unwrap().connect_originator.clone()
    }

    /// Active connected peer callsign, if any.
    pub fn peer_callsign(&self) -> Option<String> {
        self.core
            .state
            .lock()
            .unwrap()
            .peer_addr
            .as_ref()
            .map(CallsignAddress::format_call)
    }

    /// Most recent decoded RX SNR (dB), if any.
    pub fn last_rx_snr_db(&self) -> Option<f64> {
        self.core.state.lock().unwrap().last_rx_snr_db
    }

    /// Current ACM gear net bitrate (bps).
    pub fn current_tx_bps(&self) -> u32 {
        self.core.state.lock().unwrap().acm.current_gear().net_bps
    }

    pub fn is_unattended(&self) -> bool {
        self.core.state.lock().unwrap().unattended
    }

    pub fn is_tx_hold(&self) -> bool {
        self.core.state.lock().unwrap().tx_hold
    }

    pub fn is_ignore_busy(&self) -> bool {
        self.core.state.lock().unwrap().ignore_busy
    }

    pub fn is_narrow_only(&self) -> bool {
        self.core.state.lock().unwrap().narrow_only
    }

    /// Register an upper-layer capability string (e.g. `"winlink"`, `"kiss"`) advertised on connect.
    pub fn add_capability(&self, cap: &str) {
        let mut st = self.core.state.lock().unwrap();
        if !st.capabilities.iter().any(|c| c == cap) {
            st.capabilities.push(cap.to_owned());
        }
    }

    /// Emit a trace line through the engine's registered `on_trace` callback.
    pub fn trace_line(&self, msg: &str) {
        self.core.trace(msg);
    }

    /// Write a structured JSONL event to the attached `FieldTrialLogger`, if configured.
    pub fn log_event(&self, kind: &str, fields: JsonMap<String, JsonValue>) {
        if let Some(ref logger) = self.core.logger {
            logger.log_event(kind, fields);
        }
    }

    /// Access the underlying rig backend.
    pub fn backend(&self) -> &Arc<dyn L2RigBackend> {
        &self.core.backend
    }
}

impl Drop for OpenHFLinkEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// EngineCore implementation (protocol state machine & event loop)
// ---------------------------------------------------------------------------

impl EngineCore {
    fn is_tx_held(&self) -> bool {
        let ignore = self.state.lock().unwrap().ignore_busy;
        if ignore {
            self.backend.is_burst_active()
        } else {
            self.backend.is_rx_active()
        }
    }

    /// An incoming Open-HF burst overlapping *our* session band (#62). A burst from another QSO on a
    /// different narrow slot of the same passband must not hold our SACKs, teardown, or DATA.
    fn session_burst_active_locked(&self, st: &EngineState) -> bool {
        self.backend
            .is_burst_active_near(st.session_carrier_hz, st.session_is_narrow_locked())
    }

    fn session_burst_active(&self) -> bool {
        let st = self.state.lock().unwrap();
        self.session_burst_active_locked(&st)
    }

    /// Hold for Connected-session DATA (#62, #140). Once two stations are in an active ARQ session
    /// (Wide or Narrow), they already hold the channel and defer only to an incoming Open-HF burst
    /// overlapping their session band (full 2.8 kHz passband for Wide, own 500 Hz slot for Narrow),
    /// matching VARA HF / PACTOR / ARDOP semantics. All initiating / non-connected TX (`CONNECT`,
    /// `BEACON`, `DGRAM`, idle `ID_FRAME`) still obeys full `ChannelBusyDetector` LBT.
    fn connected_data_held(&self) -> bool {
        self.session_burst_active()
    }

    fn trace(&self, msg: &str) {
        let cb = self.callbacks.lock().unwrap().on_trace.clone();
        if let Some(f) = cb {
            f(msg.to_owned());
        }
    }

    /// Emit trace lines queued by `EngineState` while the state lock was held. Call with the lock released.
    fn flush_deferred_traces(&self) {
        let msgs = std::mem::take(&mut self.state.lock().unwrap().deferred_traces);
        for m in msgs {
            self.trace(&m);
        }
    }

    fn emit_ptt(&self, keyed: bool) {
        let cb = self.callbacks.lock().unwrap().on_ptt_change.clone();
        if let Some(f) = cb {
            f(keyed);
        }
    }

    fn sync_busy_ohfd_guard(&self) {
        let slots = self.backend.get_narrow_slots_hz();
        let exclude = {
            let mut st = self.state.lock().unwrap();
            let exclude = effective_busy_exclude_band(st.narrow_only, st.ohfd_guard_band, &slots);
            if st.applied_busy_exclude == Some(exclude) {
                return;
            }
            st.applied_busy_exclude = Some(exclude);
            exclude
        };
        self.backend.set_busy_exclude_band_hz(exclude);
    }

    fn emit_status(&self) {
        self.sync_busy_ohfd_guard();
        let cb = self.callbacks.lock().unwrap().on_status_update.clone();
        if let Some(f) = cb {
            f(self.get_status());
        }
    }

    fn emit_qsy(&self, ev: QsyPhaseEvent) {
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("phase".to_owned(), json!(ev.phase));
            m.insert("qid".to_owned(), json!(ev.qid));
            m.insert("peer".to_owned(), json!(ev.peer));
            m.insert("from_hz".to_owned(), json!(round1(ev.from_hz)));
            m.insert("to_hz".to_owned(), json!(round1(ev.to_hz)));
            m.insert("is_cross_band".to_owned(), json!(ev.is_cross_band));
            m.insert("narrow".to_owned(), json!(ev.narrow));
            m.insert("fallback_sec".to_owned(), json!(ev.fallback_sec));
            m.insert("reason".to_owned(), json!(ev.reason));
            logger.log_event("qsy_coord", m);
        }
        let cb = self.callbacks.lock().unwrap().on_qsy_event.clone();
        if let Some(f) = cb {
            f(ev);
        }
    }

    fn emit_state(&self) {
        let (state_s, peer_s) = {
            let st = self.state.lock().unwrap();
            (
                st.link_state.as_str(),
                st.peer_addr.as_ref().map(CallsignAddress::format_call),
            )
        };
        let cb = self.callbacks.lock().unwrap().on_state_change.clone();
        if let Some(f) = cb {
            f(state_s, peer_s.as_deref());
        }
        self.emit_status();
    }

    fn log_tx_item(&self, rec: &TxHistoryItem, expire_sec: Option<f64>) {
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("utc".to_owned(), json!(rec.utc));
            m.insert("state".to_owned(), json!(rec.state));
            m.insert("item_kind".to_owned(), json!(rec.kind));
            m.insert("seq".to_owned(), json!(rec.seq));
            m.insert("gear".to_owned(), json!(rec.gear));
            m.insert("bytes".to_owned(), json!(rec.bytes));
            m.insert("held_sec".to_owned(), json!(rec.held_sec));
            m.insert("dur_sec".to_owned(), json!(rec.dur_sec));
            m.insert("reason".to_owned(), json!(rec.reason));
            m.insert("expire_sec".to_owned(), json!(expire_sec));
            logger.log_event("tx_item", m);
        }
    }

    fn get_status(&self) -> LinkStatus {
        let now = self.clock.now();
        let dial_hz = self.backend.get_dial_freq_hz();
        let cat = self.backend.cat_status();
        let rx_health = self.backend.rx_health();
        let (tx_audio_errors, last_tx_audio_error) = self.backend.tx_audio_health();
        let channel_busy = self.backend.is_channel_busy();
        let narrow_slots_hz = self.backend.get_narrow_slots_hz();
        let tx_gain = round3(self.backend.get_tx_gain()) as f32;
        let tx_check = self.tx_quality.status();

        let lbt_held = self.is_tx_held();
        let conn_held = self.connected_data_held();
        let st = self.state.lock().unwrap();
        let tx_q_bytes: u64 = st
            .streams
            .values()
            .map(StreamState::total_queued_tx_bytes)
            .sum::<u64>()
            + st.retry_subframes.iter().map(|sf| sf.raw_data.len() as u64).sum::<u64>();
        let g = st.acm.current_gear();

        let (tx_waiting_busy, tx_waiting_desc, tx_waiting_sec) = match st.busy_hold_started {
            None => (false, None, None),
            Some(started) => {
                let queued = st.queued_tx_items_locked(now, lbt_held, conn_held);
                let desc = if queued.is_empty() {
                    None
                } else if queued.len() > 3 {
                    Some(format!("{}; +{} more", queued[..3].join("; "), queued.len() - 3))
                } else {
                    Some(queued.join("; "))
                };
                (
                    true,
                    desc,
                    Some(round1(now.saturating_duration_since(started).as_secs_f64())),
                )
            }
        };

        let tx_pending = st.build_tx_pending_locked(now);
        let hist_start = st.tx_history.len().saturating_sub(50);
        let tx_history = st.tx_history[hist_start..].to_vec();

        let stream_tx_acked: BTreeMap<String, u64> = st
            .streams
            .iter()
            .map(|(sid, s)| (sid.to_string(), s.tx_acked_offset))
            .collect();
        let stream_tx_queued: BTreeMap<String, u64> = st
            .streams
            .iter()
            .map(|(sid, s)| (sid.to_string(), s.total_queued_tx_bytes()))
            .collect();
        let stream_tx_unacked: BTreeMap<String, u64> = st
            .streams
            .keys()
            .map(|&sid| (sid.to_string(), st.stream_tx_unacked_bytes_locked(sid)))
            .collect();

        LinkStatus {
            callsign: st.local_addr.format_call(),
            state: st.link_state.as_str().to_owned(),
            peer: st.peer_addr.as_ref().map(CallsignAddress::format_call),
            session_id: st.session_id,
            last_disconnect_reason: if st.last_disconnect_reason.is_empty() {
                None
            } else {
                Some(st.last_disconnect_reason.clone())
            },
            tx_gear: g.gear_id.as_str().to_owned(),
            tx_bps: g.net_bps,
            narrow_only: st.narrow_only,
            narrow_locked: st.narrow_locked,
            unattended: st.unattended,
            regulatory_blocks: st.regulatory_blocks,
            channel_busy,
            ignore_busy: st.ignore_busy,
            session_carrier_hz: round1(st.session_carrier_hz) as f32,
            narrow_slots_hz,
            monitor_dgrams: st.monitor_dgrams,
            dial_freq_hz: dial_hz.map(round1),
            cat_live: cat.cat_live,
            cat_rig_model: cat.cat_rig_model,
            cat_rig_name: cat.cat_rig_name,
            tx_waiting_busy,
            tx_waiting_desc,
            tx_waiting_sec,
            tx_hold: st.tx_hold,
            tx_expire_sec: st.expire_setting(),
            busy_sensitivity: Some(st.busy_sensitivity.clone()),
            busy_threshold_offset_db: Some(round2(st.busy_threshold_offset_db)),
            tx_pending,
            tx_history,
            rx_snr_db: st.last_rx_snr_db.map(|v| round2(v) as f32),
            rx_evm_db: st.last_rx_evm_db.map(|v| round2(v) as f32),
            tx_check,
            rx_cfo_hz: round2(st.last_rx_cfo_hz) as f32,
            hum_freq_hz: round2(st.last_hum_freq_hz) as f32,
            delay_spread_ms: round3(st.last_delay_spread_ms) as f32,
            doppler_coherence: round3(st.last_doppler_coherence) as f32,
            tx_queue_bytes: tx_q_bytes,
            pending_dgrams: st.pending_dgrams_tx.len() as u64,
            pending_beacons: st.pending_beacons_tx.len() as u64,
            heard_count: st.heard.len() as u64,
            in_flight_seq: st.in_flight.as_ref().map(|inf| inf.seq),
            in_flight_rv: st.in_flight.as_ref().map(|inf| inf.rv),
            frames_tx: st.frames_tx,
            frames_rx: st.frames_rx,
            harq_repairs_tx: st.harq_repairs_tx,
            harq_repairs_rx: st.harq_repairs_rx,
            bytes_tx_app: st.bytes_tx_app,
            bytes_rx_app: st.bytes_rx_app,
            bytes_tx_wire: st.bytes_tx_wire,
            stream_tx_acked,
            stream_tx_queued,
            stream_tx_unacked,
            capabilities: st.capabilities.clone(),
            peer_capabilities: st.peer_capabilities.clone(),
            beacon_enabled: st.beacon_cfg.enabled,
            beacon_grid: st.beacon_cfg.grid.clone(),
            beacon_interval_sec: st.beacon_cfg.interval_sec,
            id_count: st.id_tracker.id_count,
            id_due_in_sec: round1(st.id_tracker.seconds_until_id_due(now)),
            cw_id_enabled: st.cw_id_enabled,
            cw_id_tx_count: st.cw_id_tx_count,
            calibrating_tx: st.calibrating_tx,
            tx_gain: Some(tx_gain),
            rx_audio_drops: rx_health.rx_audio_drops,
            rx_queue_depth: rx_health.rx_queue_depth,
            rx_scans_shed: rx_health.rx_scans_shed,
            rx_scans_shed_recent: rx_health.rx_scans_shed_recent,
            rx_audio_stalls: rx_health.rx_audio_stalls,
            rx_audio_stalled: rx_health.rx_audio_stalled,
            rx_audio_silent: rx_health.rx_audio_silent,
            tx_audio_errors,
            last_tx_audio_error,
            rx_channel_seq: st.rx_channel_seq,
            rx_doppler_hz: round2(st.last_rx_doppler_hz) as f32,
            rx_blanked_frac: round4(st.last_rx_blanked_frac) as f32,
            rx_h_profile_db: st.last_rx_h_profile_db.clone(),
            rx_h_profile_wide: st.last_rx_h_profile_wide,
            peer_report_seq: st.peer_report_seq,
            peer_rx_snr_db: st.last_peer_rx_snr_db.map(|v| round2(v) as f32),
            peer_rx_evm_db: st.last_peer_rx_evm_db.map(|v| round2(v) as f32),
            peer_tx_gear: st.last_peer_tx_gear.map(|g| g.as_str().to_owned()),
            profile_id: st.profile.id.clone(),
            profile_name: st.profile.name.clone(),
            enforce_bandplan: st.enforce_bandplan,
            bandplan_advisory: evaluate_bandplan_advisory(
                &st.profile,
                dial_hz,
                if st.narrow_only || st.narrow_locked {
                    st.session_carrier_hz
                } else {
                    USB_CARRIER_HZ as f64
                },
                st.narrow_only || st.narrow_locked,
            ),
            nav_remaining_sec: round1(st.mac.nav_remaining_sec(now)) as f32,
            nav_source: st.mac.nav_source(now).map(str::to_owned),
            csma_backoff_sec: round1(st.mac.csma_remaining_sec(now)) as f32,
            accept_inbound_connects: st.accept_inbound_connects,
            joined_talkgroups: st.joined_talkgroups.iter().cloned().collect(),
            relay_enabled: st.relay_enabled && !st.unattended,
            relay_tx_count: st.relay_tx_count,
            qsy_state: st.qsy_state.label().to_owned(),
            qsy_qid: st.qsy_state.qid(),
            qsy_target_hz: st.qsy_state.target_freq_hz(),
            qsy_old_hz: st.qsy_state.old_freq_hz(),
            qsy_remaining_sec: (st.qsy_state.remaining_sec(now) * 10.0).round() / 10.0,
            qsy_cross_band: st.qsy_state.is_cross_band(),
            qsy_reason: st.qsy_state.reason(),
            qsy_advisory: st.qsy_state.advisory(),
            qsy_auto_same_band: st.qsy_config.auto_accept_same_band,
            qsy_auto_bands: st.qsy_config.auto_bands.clone(),
            pskreporter_active: None,
            ohfd_enabled: None,
            ohfd_center_hz: None,
            ohfd_rx_count: 0,
            ohfd_tx_count: 0,
            ohfd_tx_active: false,
            ohfd_tx_backoff_supported: false,
            ohfd_last_scan_ms: None,
            ohfd_last_error: None,
            ohfd_log_path: None,
            igate_active: None,
            igate_aprs_sent: 0,
            igate_sondehub_sent: 0,
            igate_psk_forwarded: 0,
            igate_last_error: None,
            igate_aprs_passcode_set: None,
            ml_telemetry_enabled: None,
            ml_telemetry_include_audio: false,
            ml_telemetry_uploaded: 0,
            ml_telemetry_queued: 0,
            ml_telemetry_last_upload_utc: None,
            ml_telemetry_last_error: None,
            acm_mode: Some(st.acm_mode.as_str().to_owned()),
            ml_acm_model_version: Some(ML_ACM_MODEL_VERSION.to_owned()),
            busy_ml_mode: Some(st.busy_ml_mode.clone()),
            ml_busy_model_version: self.backend.busy_ml_model_version().map(str::to_owned),
            responder_enabled: false,
        }
    }

    fn check_busy_context(&self) {
        struct DialChangedLog {
            old_freq_hz: Option<f64>,
            new_freq_hz: Option<f64>,
            old_band: Option<String>,
            new_band: Option<String>,
            reason: &'static str,
        }
        struct ContextAction {
            initial_band: Option<String>,
            reset_band: Option<Option<String>>,
            trace_msg: Option<String>,
            dial_log: Option<DialChangedLog>,
        }
        let dial = self.backend.cached_dial_freq_hz();
        let action = {
            let mut st = self.state.lock().unwrap();
            let narrow = st.narrow_only;
            let Some((mut p_dial, p_narrow)) = st.busy_ctx else {
                st.busy_ctx = Some((dial, narrow));
                let init_band = busy_band_key(dial, narrow);
                drop(st);
                if let Some(key) = init_band {
                    self.backend.request_busy_band_context(&key, true);
                }
                return;
            };
            let mut initial_band = None;
            if p_dial.is_none() && dial.is_some() {
                p_dial = dial;
                st.busy_ctx = Some((dial, p_narrow));
                initial_band = busy_band_key(dial, p_narrow);
            }
            let moved = match (dial, p_dial) {
                (Some(d), Some(pd)) => (d - pd).abs() >= BUSY_RELEARN_QSY_HZ,
                _ => false,
            };
            if moved || narrow != p_narrow {
                if moved {
                    st.mac.reset_on_qsy();
                    st.pending_auto_relays.clear();
                }
                let new_dial = dial.or(p_dial);
                st.busy_ctx = Some((new_dial, narrow));
                let old_band = busy_band_key(p_dial, p_narrow);
                let new_band = busy_band_key(new_dial, narrow);
                let why = if moved {
                    format!(
                        "QSY {:.4} -> {:.4} MHz",
                        p_dial.unwrap_or(0.0) / 1e6,
                        dial.unwrap_or(0.0) / 1e6
                    )
                } else {
                    "mode changed (wide/narrow)".to_owned()
                };
                ContextAction {
                    initial_band,
                    reset_band: Some(new_band.clone()),
                    trace_msg: Some(format!(
                        "[BUSY] {why}: relearning the noise baseline (or restoring this band's)"
                    )),
                    dial_log: Some(DialChangedLog {
                        old_freq_hz: p_dial.map(round1),
                        new_freq_hz: new_dial.map(round1),
                        old_band,
                        new_band,
                        reason: if moved { "qsy" } else { "mode" },
                    }),
                }
            } else {
                ContextAction {
                    initial_band,
                    reset_band: None,
                    trace_msg: None,
                    dial_log: None,
                }
            }
        };

        if let Some(key) = action.initial_band {
            self.backend.request_busy_band_context(&key, true);
        }
        if let Some(band_opt) = action.reset_band {
            self.backend.reset_busy_baseline(band_opt.as_deref());
        }
        if let Some(msg) = action.trace_msg {
            self.trace(&msg);
        }
        if let Some(dlog) = action.dial_log {
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("old_freq_hz".to_owned(), json!(dlog.old_freq_hz));
                m.insert("new_freq_hz".to_owned(), json!(dlog.new_freq_hz));
                m.insert("old_band".to_owned(), json!(dlog.old_band));
                m.insert("new_band".to_owned(), json!(dlog.new_band));
                m.insert("reason".to_owned(), json!(dlog.reason));
                logger.log_event("dial_changed", m);
            }
        }
    }

    fn track_busy_hold(&self, now: MonoTime, held: bool) {
        struct BusyLogAction {
            what: String,
            held_sec: f64,
            items: Vec<String>,
            ignore_busy: bool,
            expire_sec: Option<f64>,
        }
        let conn_held = if held { self.connected_data_held() } else { false };
        let any_held = held || conn_held;
        let log_action: Option<BusyLogAction> = {
            let mut st = self.state.lock().unwrap();
            let queued = if any_held || st.busy_hold_started.is_some() {
                st.queued_tx_items_locked(now, held, conn_held)
            } else {
                Vec::new()
            };
            let holding = any_held && !queued.is_empty();
            if holding && st.busy_hold_started.is_none() {
                st.busy_hold_started = Some(now);
                st.busy_hold_logged = Some(now);
                st.busy_hold_items = queued.clone();
                Some(BusyLogAction {
                    what: "TX held by BUSY".to_owned(),
                    held_sec: 0.0,
                    items: queued,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else if holding
                && st
                    .busy_hold_logged
                    .is_some_and(|t| now.saturating_duration_since(t).as_secs_f64() >= 5.0)
            {
                st.busy_hold_logged = Some(now);
                st.busy_hold_items = queued.clone();
                let held_sec = st
                    .busy_hold_started
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                Some(BusyLogAction {
                    what: "TX still held by BUSY".to_owned(),
                    held_sec,
                    items: queued,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else if !holding && st.busy_hold_started.is_some() {
                let held_sec = st
                    .busy_hold_started
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                let reason = if held {
                    "nothing queued any more"
                } else if st.ignore_busy {
                    "released by operator override"
                } else {
                    "channel clear"
                };
                let items = std::mem::take(&mut st.busy_hold_items);
                st.busy_hold_started = None;
                st.busy_hold_logged = None;
                Some(BusyLogAction {
                    what: format!("TX hold ended ({reason})"),
                    held_sec,
                    items,
                    ignore_busy: st.ignore_busy,
                    expire_sec: st.expire_setting(),
                })
            } else {
                None
            }
        };
        if let Some(BusyLogAction {
            what,
            held_sec,
            items,
            ignore_busy,
            expire_sec,
        }) = log_action
        {
            let levels = self.backend.busy_levels();
            let desc = if items.len() > 4 {
                format!("{}; +{} more", items[..4].join("; "), items.len() - 4)
            } else {
                items.join("; ")
            };
            let ov = if ignore_busy { "on" } else { "off" };
            self.trace(&format!(
                "[BUSY] {what}: {desc} — held {held_sec:.1}s, override {ov}{}",
                levels.format_suffix()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("what".to_owned(), json!(what));
                m.insert("queued".to_owned(), json!(items));
                m.insert("held_sec".to_owned(), json!(round2(held_sec)));
                m.insert("ignore_busy".to_owned(), json!(ignore_busy));
                m.insert("expire_sec".to_owned(), json!(expire_sec));
                for (k, v) in levels.fields {
                    m.insert(k, v);
                }
                logger.log_event("tx_busy_hold", m);
            }
        }
    }

    fn clear_phy_peers(&self, peers: &[String]) {
        if peers.is_empty() {
            return;
        }
        let mut phy = self.phy.lock().unwrap();
        for cs in peers {
            phy.clear_peer_entries(cs);
        }
    }

    fn drop_pending_item(&self, item: DroppedItem, state: &str, reason: &str, now: MonoTime) {
        let (kind, seq, gear, size, held, emit_state, old_peer) = match item {
            DroppedItem::Datagram(d) => {
                let held = d
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                {
                    let mut st = self.state.lock().unwrap();
                    st.pending_ack_dgrams.remove(&d.frame.seq);
                    st.recent_ack_req_dgrams.remove(&d.frame.seq);
                }
                (
                    format!("DGRAM/{}", port_name(d.frame.stream_id)),
                    d.frame.seq,
                    d.gear_id,
                    d.frame.payload.len(),
                    held,
                    false,
                    Vec::new(),
                )
            }
            DroppedItem::Beacon(b) => {
                let held = b
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                (
                    "BEACON".to_owned(),
                    b.seq_num,
                    if b.narrow_mode { GearId::G0 } else { GearId::G1 },
                    0,
                    held,
                    false,
                    Vec::new(),
                )
            }
            DroppedItem::Control(c) => {
                let held = c
                    .held_since
                    .map(|t| now.saturating_duration_since(t).as_secs_f64())
                    .unwrap_or(0.0);
                let mut emit_s = false;
                let mut old_p = Vec::new();
                {
                    let mut st = self.state.lock().unwrap();
                    if (c.frame.ftype == FrameType::Disconnect || c.ends_disconnect)
                        && st.link_state == LinkState::Disconnecting
                    {
                        old_p = st.finish_disconnect_to_idle_locked();
                        emit_s = true;
                    } else if c.frame.ftype == FrameType::IdFrame {
                        let retry_at = now + Duration::from_secs_f64(ID_DROP_RETRY_SEC);
                        st.id_retry_after = Some(st.id_retry_after.map_or(retry_at, |p| p.max(retry_at)));
                    }
                }
                (
                    control_kind(&c.frame),
                    c.frame.seq,
                    c.gear_id,
                    c.frame.payload.len(),
                    held,
                    emit_s,
                    old_p,
                )
            }
        };
        self.clear_phy_peers(&old_peer);
        if emit_state {
            self.emit_state();
        }
        self.trace(&format!(
            "[TX QUEUE] {}: {kind} seq={seq} — {reason}",
            state.to_ascii_uppercase()
        ));
        let (rec, exp) = {
            let mut st = self.state.lock().unwrap();
            let rec = st.record_tx_item_locked(state, &kind, seq, gear, size, reason, held, None);
            (rec, st.expire_setting())
        };
        self.log_tx_item(&rec, exp);
    }

    fn emit_canceled_ack_dgrams(
        &self,
        drained_acks: Vec<(u16, PendingAckDgram)>,
        queued_seqs: &BTreeSet<u16>,
        queued_ack_evts: Vec<DgramAckInfo>,
        state_label: &str,
        reason: &str,
    ) {
        let mut evts = Vec::with_capacity(drained_acks.len() + queued_ack_evts.len());
        let mut seen_seqs: BTreeSet<u16> = BTreeSet::new();
        let mut log_recs = Vec::new();
        let exp = {
            let mut st = self.state.lock().unwrap();
            for (sq, pd) in drained_acks {
                seen_seqs.insert(sq);
                if !queued_seqs.contains(&sq) {
                    let kind = format!("DGRAM/{}", port_name(pd.frame.stream_id));
                    let rec = st.record_tx_item_locked(
                        state_label,
                        &kind,
                        sq,
                        pd.gear_id,
                        pd.frame.payload.len(),
                        reason,
                        0.0,
                        None,
                    );
                    log_recs.push(rec);
                }
                evts.push(DgramAckInfo {
                    src: pd.frame.dst.format_call(),
                    ack_seq: sq,
                    ok: false,
                    snr_db: None,
                    evm_db: None,
                    rec_gear: None,
                });
            }
            st.expire_setting()
        };
        for rec in log_recs {
            self.log_tx_item(&rec, exp);
        }
        for q_ev in queued_ack_evts {
            if seen_seqs.insert(q_ev.ack_seq) {
                evts.push(q_ev);
            }
        }
        if !evts.is_empty() {
            let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
            if let Some(f) = cb {
                for ack in evts {
                    f(ack);
                }
            }
        }
    }

    fn clear_tx_queue_reason(&self, reason: &str) -> usize {
        let now = self.clock.now();
        let (removed, drained_acks): (Vec<DroppedItem>, Vec<(u16, PendingAckDgram)>) = {
            let mut st = self.state.lock().unwrap();
            let mut r = Vec::new();
            let drained: Vec<_> = st.pending_ack_dgrams.drain().collect();
            for (sq, _) in &drained {
                st.recent_ack_req_dgrams.remove(sq);
            }
            r.extend(st.pending_dgrams_tx.drain(..).map(DroppedItem::Datagram));
            r.extend(st.pending_beacons_tx.drain(..).map(DroppedItem::Beacon));
            r.extend(st.pending_control_tx.drain(..).map(DroppedItem::Control));
            st.active_tx_item = None;
            (r, drained)
        };
        let queued_seqs: BTreeSet<u16> = removed
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) => Some(d.frame.seq),
                _ => None,
            })
            .collect();
        let queued_ack_evts: Vec<DgramAckInfo> = removed
            .iter()
            .filter_map(|it| match it {
                DroppedItem::Datagram(d) if d.frame.is_ack_req() => Some(DgramAckInfo {
                    src: d.frame.dst.format_call(),
                    ack_seq: d.frame.seq,
                    ok: false,
                    snr_db: None,
                    evm_db: None,
                    rec_gear: None,
                }),
                _ => None,
            })
            .collect();
        let n = removed.len();
        for item in removed {
            self.drop_pending_item(item, "canceled", reason, now);
        }
        self.emit_canceled_ack_dgrams(drained_acks, &queued_seqs, queued_ack_evts, "canceled", reason);
        n
    }

    fn cancel_stale_ack_dgrams_on_context_change(&self, cur_dial: Option<f64>) {
        let mut canceled_evts: Vec<DgramAckInfo> = Vec::new();
        let mut traces: Vec<String> = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            let cur_narrow = st.narrow_only;
            let stale_seqs: Vec<u16> = st
                .pending_ack_dgrams
                .iter()
                .filter_map(|(&seq, pd)| {
                    let dial_moved = match (pd.ctx_dial_hz, cur_dial) {
                        (Some(orig_f), Some(now_f)) => (now_f - orig_f).abs() >= 100.0,
                        _ => false,
                    };
                    let mode_changed = pd.ctx_narrow != cur_narrow;
                    if dial_moved || mode_changed {
                        Some(seq)
                    } else {
                        None
                    }
                })
                .collect();
            for seq in stale_seqs {
                if let Some(pd) = st.pending_ack_dgrams.remove(&seq) {
                    st.recent_ack_req_dgrams.remove(&seq);
                    st.pending_dgrams_tx
                        .retain(|d| !(d.frame.seq == seq && d.frame.is_ack_req()));
                    let dst_s = pd.frame.dst.format_call();
                    traces.push(format!(
                        "[DGRAM] Canceled retry seq={seq} to {dst_s} (dial or mode changed)"
                    ));
                    canceled_evts.push(DgramAckInfo {
                        src: dst_s,
                        ack_seq: seq,
                        ok: false,
                        snr_db: None,
                        evm_db: None,
                        rec_gear: None,
                    });
                }
            }
        }
        for m in traces {
            self.trace(&m);
        }
        if !canceled_evts.is_empty() {
            let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
            if let Some(f) = cb {
                for ev in canceled_evts {
                    f(ev);
                }
            }
        }
    }

    fn service_tx_queue(&self, now: MonoTime, busy_held: bool) {
        let dial = self.backend.cached_dial_freq_hz();
        let mut drops: Vec<(DroppedItem, &'static str, String)> = Vec::new();
        let mut wait_logs: Vec<(TxHistoryItem, Option<f64>)> = Vec::new();
        let mut cw_disc_emit_state = false;
        let mut cw_disc_old_peer: Vec<String> = Vec::new();

        {
            let mut st = self.state.lock().unwrap();
            let tx_hold = st.tx_hold;
            let blocked = busy_held || tx_hold;
            let cur_ignore = st.ignore_busy;
            let cur_narrow = st.narrow_only;
            let timeout = st.tx_expire_sec;
            let exp_set = st.expire_setting();

            // 1. Datagrams
            let mut keep_d = Vec::new();
            let dgrams = std::mem::take(&mut st.pending_dgrams_tx);
            for mut item in dgrams {
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    let wait_reason = if tx_hold { "TX Hold" } else { "channel busy" };
                    let kind = format!("DGRAM/{}", port_name(item.frame.stream_id));
                    let rec = st.record_tx_item_locked(
                        "waiting",
                        &kind,
                        item.frame.seq,
                        item.gear_id,
                        item.frame.payload.len(),
                        wait_reason,
                        0.0,
                        None,
                    );
                    wait_logs.push((rec, exp_set));
                }
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    None,
                ) {
                    drops.push((DroppedItem::Datagram(item), drop_st, reason));
                } else {
                    keep_d.push(item);
                }
            }
            st.pending_dgrams_tx = keep_d;

            // 2. Beacons
            let mut keep_b = Vec::new();
            let beacons = std::mem::take(&mut st.pending_beacons_tx);
            for mut item in beacons {
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    let wait_reason = if tx_hold { "TX Hold" } else { "channel busy" };
                    let gear = if item.narrow_mode { GearId::G0 } else { GearId::G1 };
                    let rec = st.record_tx_item_locked(
                        "waiting",
                        "BEACON",
                        item.seq_num,
                        gear,
                        0,
                        wait_reason,
                        0.0,
                        None,
                    );
                    wait_logs.push((rec, exp_set));
                }
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    None,
                ) {
                    drops.push((DroppedItem::Beacon(item), drop_st, reason));
                } else {
                    keep_b.push(item);
                }
            }
            st.pending_beacons_tx = keep_b;

            // 3. Control frames
            let mut keep_c = Vec::new();
            let ctrls = std::mem::take(&mut st.pending_control_tx);
            for mut item in ctrls {
                let item_blocked = tx_hold
                    || if item.session_bound {
                        self.backend
                            .is_burst_active_near(item.carrier_hz, item.gear_id.is_narrow())
                    } else {
                        busy_held
                    };
                if item.ctx_dial_hz.is_none() && dial.is_some() && item.held_since.is_none() {
                    item.ctx_dial_hz = dial;
                }
                if cur_ignore && !item.ctx_ignore_busy {
                    item.ctx_ignore_busy = true;
                }
                if item_blocked && item.held_since.is_none() {
                    item.held_since = Some(now);
                    if item.ctx_dial_hz.is_none() {
                        item.ctx_dial_hz = dial;
                    }
                    item.ctx_ignore_busy = item.ctx_ignore_busy || cur_ignore;
                    item.ctx_narrow = cur_narrow;
                    st.tx_event_seq += 1;
                }
                let max_hold = if item.ends_disconnect {
                    Some(DISCONNECT_MAX_HOLD_SEC)
                } else if item.frame.ftype == FrameType::Disconnect {
                    Some(STALE_DISCONNECT_MAX_HOLD_SEC)
                } else {
                    None
                };
                if let Some((drop_st, reason)) = check_drop_condition(
                    now,
                    item.held_since,
                    item.ctx_dial_hz,
                    dial,
                    item.ctx_narrow,
                    cur_narrow,
                    item.ctx_ignore_busy,
                    cur_ignore,
                    timeout,
                    tx_hold,
                    max_hold,
                ) {
                    drops.push((DroppedItem::Control(item), drop_st, reason));
                } else {
                    keep_c.push(item);
                }
            }
            st.pending_control_tx = keep_c;

            // 4. Expire pending CW ID (even under tx_hold so Disconnecting never wedges).
            if let Some(cw) = &st.pending_cw_id {
                if now > cw.expires {
                    let is_disc_cw = cw.ends_disconnect;
                    st.pending_cw_id = None;
                    if is_disc_cw && st.link_state == LinkState::Disconnecting {
                        cw_disc_old_peer = st.finish_disconnect_to_idle_locked();
                        cw_disc_emit_state = true;
                    }
                }
            }
        }

        self.clear_phy_peers(&cw_disc_old_peer);
        if cw_disc_emit_state {
            self.emit_state();
        }
        for (rec, exp) in wait_logs {
            self.log_tx_item(&rec, exp);
        }
        let had_drops = !drops.is_empty();
        for (item, drop_st, reason) in drops {
            self.drop_pending_item(item, drop_st, &reason, now);
        }
        if had_drops {
            self.emit_status();
        }
    }

    fn check_tx_allowed(
        &self,
        tx_kind: &str,
        gear_id: GearId,
        carrier_hz: f64,
        stream_id: Option<u8>,
        is_interrogation_reply: bool,
    ) -> TxPolicyDecision {
        let dial_hz = self.backend.get_dial_freq_hz();
        let has_live_cat = self.backend.has_live_cat_freq();
        let (unattended, narrow_locked, profile, enforce_bandplan) = {
            let st = self.state.lock().unwrap();
            (
                st.unattended,
                st.narrow_locked,
                st.profile.clone(),
                st.enforce_bandplan,
            )
        };
        let dec = evaluate_tx_policy_with_profile(
            &profile,
            enforce_bandplan,
            TxPolicyInput {
                unattended,
                narrow_locked,
                dial_hz,
                has_live_cat,
                gear: gear_id,
                carrier_hz,
                tx_kind,
                stream_id,
                is_interrogation_reply,
            },
        );
        if !dec.allowed {
            self.state.lock().unwrap().regulatory_blocks += 1;
            self.trace(&format!("[REGULATORY] {}", dec.reason));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("tx_kind".to_owned(), json!(tx_kind));
                m.insert("gear".to_owned(), json!(gear_id.as_str()));
                m.insert("carrier_hz".to_owned(), json!(round1(carrier_hz)));
                m.insert("dial_freq_hz".to_owned(), json!(dial_hz));
                m.insert("reason".to_owned(), json!(dec.reason));
                logger.log_event("regulatory_block", m);
            }
        }
        dec
    }

    #[allow(clippy::too_many_arguments)]
    fn transmit_wire<F>(
        &self,
        wire_bytes: &[u8],
        gear_id: GearId,
        seq_num: u16,
        rv: u8,
        explicit_id: bool,
        label: &str,
        carrier_hz: f64,
        stream_id: Option<u8>,
        force_interrogation_reply: bool,
        pre_tx_gate: Option<F>,
    ) -> bool
    where
        F: FnOnce() -> bool,
    {
        self.transmit_wire_inner(
            wire_bytes,
            gear_id,
            seq_num,
            rv,
            explicit_id,
            label,
            carrier_hz,
            stream_id,
            force_interrogation_reply,
            None,
            pre_tx_gate,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn transmit_wire_inner<F>(
        &self,
        wire_bytes: &[u8],
        gear_id: GearId,
        seq_num: u16,
        rv: u8,
        explicit_id: bool,
        label: &str,
        mut carrier_hz: f64,
        stream_id: Option<u8>,
        force_interrogation_reply: bool,
        short_sack: Option<&ShortSack>,
        pre_tx_gate: Option<F>,
    ) -> bool
    where
        F: FnOnce() -> bool,
    {
        if !gear_id.is_narrow() {
            carrier_hz = USB_CARRIER_HZ as f64;
        }
        let lbl = label.to_ascii_uppercase();
        let tx_kind = lbl.to_ascii_lowercase();
        let (is_reply, local_call, narrow_only_tx, peer_dst) = {
            let st = self.state.lock().unwrap();
            let rep = force_interrogation_reply
                || match lbl.as_str() {
                    "CONN_ACK" | "CONN_BUSY" | "SACK" => true,
                    "DATA" | "DATA_BURST" | "DISCONNECT" | "STREAM_RESUME" | "QSY_REQ"
                    | "QSY_ACK" => st.connect_originator == "remote",
                    "ID_FRAME" => {
                        let now_id = self.clock.now();
                        st.connect_originator == "remote"
                            || st
                                .last_interrogation_mono
                                .is_some_and(|t| now_id.saturating_duration_since(t).as_secs_f64() <= 600.0)
                    }
                    _ => false,
                };
            let session_frame = matches!(
                lbl.as_str(),
                "DATA"
                    | "DATA_BURST"
                    | "SACK"
                    | "CONNECT"
                    | "CONN_ACK"
                    | "DISCONNECT"
                    | "STREAM_RESUME"
                    | "QSY_REQ"
                    | "QSY_ACK"
            );
            let dst = if session_frame {
                st.peer_addr.as_ref().map(|p| p.format_call())
            } else {
                None
            };
            let tx_call = if session_frame {
                st.session_local_addr().format_call()
            } else {
                st.local_addr.format_call()
            };
            (rep, tx_call, st.narrow_only, dst)
        };
        let eff_stream_id = stream_id.or_else(|| {
            if wire_bytes.len() >= 4 && matches!(lbl.as_str(), "DATA" | "DATA_BURST" | "DGRAM") {
                Some(wire_bytes[3])
            } else {
                None
            }
        });
        let dec = self.check_tx_allowed(&tx_kind, gear_id, carrier_hz, eff_stream_id, is_reply);
        if !dec.allowed {
            return false;
        }

        let tx_res = {
            let phy = self.phy.lock().unwrap();
            if let Some(ss) = short_sack {
                phy.encode_narrow_short_sack(ss, carrier_hz, DEFAULT_PEAK_DBFS)
            } else {
                match phy.encode_harq_burst(
                    wire_bytes,
                    gear_id,
                    &local_call,
                    seq_num,
                    rv,
                    carrier_hz,
                    DEFAULT_PEAK_DBFS,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        self.trace(&format!("[TX] Encode error for {label}: {e}"));
                        return false;
                    }
                }
            }
        };

        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // Half-duplex RX-to-TX turnaround guard on real soundcard rigs:
        // let the peer finish its post-TX tail + PTT drop + RX unmute before our preamble hits
        // the air (measured from burst arrival so LDPC encode time overlaps with the wait).
        if !self.wait_rx_turnaround_guard() {
            return false;
        }
        let had_gate = pre_tx_gate.is_some();
        if let Some(gate) = pre_tx_gate {
            if !gate() {
                return false;
            }
        }
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // fix10: Close any BUSY hold now, as LBT-cleared sending starts, so "TX hold ended" does
        // not count the blocking TX air time as held (including DATA/DATA_BURST/CONNECT).
        if had_gate || matches!(label, "DATA" | "DATA_BURST" | "CONNECT") {
            self.track_busy_hold(self.clock.now(), false);
        }

        let wire_len = if short_sack.is_some() {
            ohf_phy::SHORT_SACK_BYTES
        } else {
            wire_bytes.len()
        };
        let slot_s = if (carrier_hz - USB_CARRIER_HZ as f64).abs() > 1.0 {
            format!(" @{carrier_hz:.0}Hz")
        } else {
            String::new()
        };
        self.trace(&format!(
            "[TX] {label} seq={seq_num} gear={} rv={rv}{slot_s} ({} B, {:.2}s)",
            gear_id.as_str(),
            wire_len,
            tx_res.duration_sec
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("ftype".to_owned(), json!(label));
            m.insert("seq".to_owned(), json!(seq_num));
            m.insert("gear".to_owned(), json!(gear_id.as_str()));
            m.insert("rv".to_owned(), json!(rv));
            m.insert("carrier_hz".to_owned(), json!(round1(carrier_hz)));
            m.insert("wire_bytes".to_owned(), json!(wire_len));
            m.insert("dur_sec".to_owned(), json!(round3(tx_res.duration_sec)));
            m.insert("tx_gain".to_owned(), json!(round3(self.backend.get_tx_gain())));
            m.insert("narrow_only".to_owned(), json!(narrow_only_tx));
            if let Some(ref dst) = peer_dst {
                m.insert("dst".to_owned(), json!(dst));
            }
            if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
            }
            logger.log_event("tx", m);
        }

        self.emit_ptt(true);
        self.backend.transmit(&tx_res.baseband_iq, &tx_res.usb_audio);
        self.emit_ptt(false);

        let was_aborted = self.account_tx(explicit_id);
        if !was_aborted {
            let mut st = self.state.lock().unwrap();
            st.bytes_tx_wire += wire_len as u64;
            if rv > 0 {
                st.harq_repairs_tx += 1;
            }
        }
        self.emit_status();
        !was_aborted
    }

    fn account_tx(&self, explicit_id: bool) -> bool {
        let was_aborted = self.backend.was_tx_aborted();
        if !was_aborted {
            let mut st = self.state.lock().unwrap();
            st.frames_tx += 1;
            if matches!(
                st.link_state,
                LinkState::Connecting | LinkState::Connected | LinkState::Disconnecting
            ) {
                st.session_had_tx = true;
            }
            st.id_tracker.record_tx(self.clock.now(), explicit_id);
            return false;
        }
        let keyed = self.backend.was_tx_keyed();
        if keyed {
            let mut st = self.state.lock().unwrap();
            if matches!(
                st.link_state,
                LinkState::Connecting | LinkState::Connected | LinkState::Disconnecting
            ) {
                st.session_had_tx = true;
            }
            st.id_tracker.record_tx(self.clock.now(), false);
        }
        true
    }

    fn transmit_cw_id(&self, reason: &str, text: &str) -> bool {
        let (unattended, wpm, tone_hz) = {
            let st = self.state.lock().unwrap();
            if self.stopping.load(Ordering::SeqCst) || st.tx_hold || st.calibrating_tx {
                return false;
            }
            (st.unattended, st.cw_id_wpm, st.cw_id_tone_hz)
        };
        if unattended {
            let dial_hz = self.backend.get_dial_freq_hz();
            if !self.backend.has_live_cat_freq() || dial_hz.is_none_or(|d| d <= 0.0) {
                self.state.lock().unwrap().regulatory_blocks += 1;
                self.trace(
                    "[REGULATORY] CW ID blocked in --unattended mode: live CAT dial frequency is unknown.",
                );
                return false;
            }
        }
        let params = CwAudioParams {
            fs_hz: AUDIO_FS_HZ as f64,
            tone_hz,
            wpm,
            ..Default::default()
        };
        let cw_audio = match generate_cw_audio(text, params) {
            Ok(a) => a,
            Err(e) => {
                self.trace(&format!("[ID] CW ID synthesis failed for {text:?}: {e}"));
                return false;
            }
        };
        self.trace(&format!(
            "[ID] Sending CW ID '{text}' ({wpm:.0} WPM @ {tone_hz:.0} Hz, reason={reason})"
        ));
        self.emit_ptt(true);
        let completed = self.backend.transmit_cw(&cw_audio);
        self.emit_ptt(false);

        if completed {
            {
                let mut st = self.state.lock().unwrap();
                st.id_tracker.record_id_sent(self.clock.now());
                st.cw_id_tx_count += 1;
            }
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("text".to_owned(), json!(text));
                m.insert("reason".to_owned(), json!(reason));
                m.insert("wpm".to_owned(), json!(round1(wpm)));
                m.insert("tone_hz".to_owned(), json!(round1(tone_hz)));
                m.insert(
                    "duration_sec".to_owned(),
                    json!(round2(cw_audio.len() as f64 / AUDIO_FS_HZ as f64)),
                );
                logger.log_event("cw_id_tx", m);
            }
        } else if self.backend.was_tx_keyed() {
            self.state
                .lock()
                .unwrap()
                .id_tracker
                .record_tx(self.clock.now(), false);
        }
        self.emit_status();
        completed
    }

    fn transmit_beacon<F>(&self, bcn: &PendingBeacon, pre_tx_gate: Option<F>) -> bool
    where
        F: FnOnce() -> bool,
    {
        let bcn_gear = if bcn.narrow_mode { GearId::G0 } else { GearId::G1 };
        let eff_carrier = if bcn.narrow_mode {
            bcn.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let dec = self.check_tx_allowed("beacon", bcn_gear, eff_carrier, None, false);
        if !dec.allowed {
            return false;
        }
        let local_call = self.state.lock().unwrap().local_addr.format_call();
        let tx_res = {
            let phy = self.phy.lock().unwrap();
            match phy.encode_beacon(
                &local_call,
                &bcn.grid,
                bcn.pwr_dbm,
                bcn.caps,
                bcn.seq_num,
                bcn.narrow_mode,
                eff_carrier,
                DEFAULT_PEAK_DBFS,
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.trace(&format!("[TX] Beacon encode error: {e}"));
                    return false;
                }
            }
        };
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        if !self.wait_rx_turnaround_guard() {
            return false;
        }
        let had_gate = pre_tx_gate.is_some();
        if let Some(gate) = pre_tx_gate {
            if !gate() {
                return false;
            }
        }
        if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
            return false;
        }
        // fix10: Close any BUSY hold now, as gated sending starts, so "TX hold ended" does not
        // count the blocking TX air time as held.
        if had_gate {
            self.track_busy_hold(self.clock.now(), false);
        }

        let mode_s = if bcn.narrow_mode {
            "G0/500Hz"
        } else {
            "G1/Wide"
        };
        let grid_s = if bcn.grid.is_empty() { "-" } else { &bcn.grid };
        self.trace(&format!(
            "[TX] BEACON seq={} {mode_s} @{eff_carrier:.0}Hz grid={grid_s} pwr={}dBm ({:.2}s)",
            bcn.seq_num, bcn.pwr_dbm, tx_res.duration_sec
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("ftype".to_owned(), json!("BEACON"));
            m.insert("seq".to_owned(), json!(bcn.seq_num));
            m.insert("gear".to_owned(), json!(tx_res.header.gear_id.as_str()));
            m.insert("carrier_hz".to_owned(), json!(round1(eff_carrier)));
            m.insert("grid".to_owned(), json!(bcn.grid));
            m.insert("pwr_dbm".to_owned(), json!(bcn.pwr_dbm));
            m.insert("caps".to_owned(), json!(bcn.caps));
            m.insert("dur_sec".to_owned(), json!(round3(tx_res.duration_sec)));
            m.insert("tx_gain".to_owned(), json!(round3(self.backend.get_tx_gain())));
            m.insert("narrow_only".to_owned(), json!(bcn.narrow_mode));
            if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
            }
            logger.log_event("tx", m);
        }
        self.emit_ptt(true);
        self.backend.transmit(&tx_res.baseband_iq, &tx_res.usb_audio);
        self.emit_ptt(false);

        let was_aborted = self.account_tx(true);
        self.emit_status();
        !was_aborted
    }

    fn record_tx_quality(
        &self,
        peer_evm: Option<f64>,
        peer_snr: Option<f64>,
        gear: GearId,
        peer: &str,
    ) {
        let valid_wide_evm = gear.is_wide()
            && peer_evm.is_some_and(|e| e.is_finite() && -64.0 < e && e < 0.0);
        let newly_confirmed = self.tx_quality.record(peer_evm, gear, Some(peer), peer_snr);
        if !valid_wide_evm && !newly_confirmed {
            return;
        }
        let st = self.tx_quality.status();
        let best_evm_f64 = st.best_evm_db.map(|v| (f64::from(v) * 10.0).round() / 10.0);
        let cat = self.backend.cat_status();
        let dial_hz = self.backend.cached_dial_freq_hz();
        if let Some(logger) = &self.logger {
            if let Some(evm) = peer_evm.filter(|_| valid_wide_evm) {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer));
                m.insert("gear".to_owned(), json!(gear.as_str()));
                m.insert("evm_db".to_owned(), json!((evm * 10.0).round() / 10.0));
                if let Some(snr) = peer_snr.filter(|s| s.is_finite()) {
                    m.insert("snr_db".to_owned(), json!((snr * 10.0).round() / 10.0));
                }
                m.insert("best_evm_db".to_owned(), json!(best_evm_f64));
                m.insert("reports".to_owned(), json!(st.reports));
                m.insert("strong_reports".to_owned(), json!(st.strong_reports));
                m.insert("state".to_owned(), json!(st.state));
                m.insert("cat_rig_model".to_owned(), json!(cat.cat_rig_model));
                m.insert("cat_rig_name".to_owned(), json!(cat.cat_rig_name));
                m.insert(
                    "dial_freq_hz".to_owned(),
                    json!(dial_hz.map(|f| f.round() as i64)),
                );
                logger.log_event("tx_check_report", m);
            }
        }
        if newly_confirmed {
            self.trace(&format!(
                "[TX-CHECK] Transmitter confirmed clean: {peer} measured {:?} dB EVM on {} (splatter about -31.5 dBc or better)",
                best_evm_f64,
                gear.as_str()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer));
                m.insert("gear".to_owned(), json!(gear.as_str()));
                m.insert("evm_db".to_owned(), json!(best_evm_f64));
                m.insert("reports".to_owned(), json!(st.reports));
                m.insert("cat_rig_model".to_owned(), json!(cat.cat_rig_model));
                m.insert("cat_rig_name".to_owned(), json!(cat.cat_rig_name));
                m.insert(
                    "dial_freq_hz".to_owned(),
                    json!(dial_hz.map(|f| f.round() as i64)),
                );
                logger.log_event("tx_check_confirmed", m);
            }
        }
    }

    /// Wait out any remaining real-radio RX-to-TX turnaround guard (0 ms on simulated/UDP backends).
    /// Returns `false` if aborted by TX Hold or shutdown while waiting.
    fn wait_rx_turnaround_guard(&self) -> bool {
        let (last_rx, peer_fast) = {
            let st = self.state.lock().unwrap();
            (
                st.last_rx_burst_mono,
                st.peer_capabilities.iter().any(|c| c == CAP_FAST_TURN),
            )
        };
        let guard = if peer_fast {
            self.backend.rx_turnaround_guard_fast()
        } else {
            self.backend.rx_turnaround_guard()
        };
        if guard.is_zero() {
            return true;
        }
        if let Some(rx_t) = last_rx {
            let target = rx_t + guard;
            while self.clock.now() < target {
                if self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst) {
                    return false;
                }
                let rem = target.saturating_duration_since(self.clock.now());
                self.clock.sleep(rem.min(Duration::from_millis(20)));
            }
        }
        !(self.state.lock().unwrap().tx_hold || self.stopping.load(Ordering::SeqCst))
    }

    #[allow(clippy::too_many_arguments)]
    fn send_sack(
        &self,
        dst: CallsignAddress,
        ack_seq: u16,
        ok: bool,
        next_rv: u8,
        rx_res: &HarqRxResult,
        reply_narrow: Option<bool>,
        carrier_hz: f64,
        session_id: u16,
        ack_bitmap: Option<u16>,
        sub_count: u8,
        force_robust: bool,
        expect_peer_followup: bool,
    ) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut st = self.state.lock().unwrap();
        let use_narrow = reply_narrow.unwrap_or(st.narrow_only);
        let heard_narrow = rx_res.header.as_ref().is_some_and(|h| h.narrow_mode);
        let g2_idx = st.acm.index_of(GearId::G2);
        let sack_upgrade_blocked = st
            .sack_upgrade_blocked_at
            .is_some_and(|b| st.outbound_report_at.is_none_or(|t| t <= b));
        let fast_ok = ok
            && !force_robust
            && !sack_upgrade_blocked
            && rx_res.est_snr_db >= 12.0
            && rx_res.doppler_coherence >= 0.65
            && rx_res.delay_spread_ms < 2.0
            && g2_idx.is_some_and(|i| st.acm.max_idx >= i && st.acm.current_idx >= i)
            && !heard_narrow;
        let wide_reply = if fast_ok { GearId::G2 } else { st.control_gear };
        let sess_bound = session_id != 0
            || (st.link_state == LinkState::Connected && st.peer_addr.as_ref() == Some(&dst));
        // Only session-tagged (`session_id != 0`), non-duplicate (`!force_robust`) bursts update
        // `RxChannelTracker`. Connectionless `DGRAM` ACKs (always `session_id == 0`, even from the
        // active QSO peer) and duplicate DATA SACKs must never pollute channel history or inject
        // near-zero `dt_since_prev_sec` samples.
        let ml_observe_ok = session_id != 0 && !force_robust;
        // Full-burst gate: allow ML upshifts above Classic only on full `DATA_BURST`s (or single-
        // subframe gears like G0 where 1 subframe IS a full burst). Failed/partial bursts and
        // short tails/control frames can hold back conservatively but never upshift above Classic.
        let heard_max_subs = rx_res
            .header
            .as_ref()
            .map(|h| crate::acm::gear_profile_for_mode(h.gear_id, use_narrow).max_subframes)
            .unwrap_or(1);
        let allow_ml_upshift = ok
            && (heard_max_subs <= 1
                || (ack_bitmap.is_some() && (sub_count as usize) >= heard_max_subs));
        let allow_narrow_v2 =
            session_id != 0 && sess_bound && use_narrow && st.narrow_only && st.peer_narrow_v2;
        let allow_wide_g1h =
            session_id != 0 && sess_bound && !use_narrow && !st.narrow_only && st.peer_wide_g1h;
        let now_sec = self.clock.now().as_secs_f64();
        let (mut ack_gear, raw_rec_gear) = if ml_observe_ok {
            st.reply_and_rec_gear_for_session_locked(
                now_sec,
                rx_res,
                use_narrow,
                wide_reply,
                allow_ml_upshift,
                false,
            )
        } else {
            st.reply_and_rec_gear_ext_locked(rx_res, use_narrow, wide_reply, allow_narrow_v2)
        };
        let rec_gear =
            st.rec_gear_for_peer_locked(raw_rec_gear, use_narrow, allow_narrow_v2, allow_wide_g1h);
        if ml_observe_ok {
            if let (Some(l), Some(ml_dec)) = (self.logger.as_deref(), st.last_ml_decision) {
                if st.acm_mode != AcmMode::Classic {
                    let mut m = JsonMap::new();
                    let trigger = if st.acm_mode == AcmMode::Ml {
                        "rx_ml_active"
                    } else {
                        "rx_ml_shadow"
                    };
                    m.insert("trigger".to_owned(), json!(trigger));
                    m.insert("acm_mode".to_owned(), json!(st.acm_mode.as_str()));
                    m.insert("ml_model_ver".to_owned(), json!(ML_ACM_MODEL_VERSION));
                    m.insert("ml_rec_gear".to_owned(), json!(ml_dec.rec_gear.as_str()));
                    m.insert("ml_p_rv0".to_owned(), json!(round3(f64::from(ml_dec.p_rv0))));
                    m.insert("ml_p_rv01".to_owned(), json!(round3(f64::from(ml_dec.p_rv01))));
                    m.insert("peer_rec_gear".to_owned(), json!(rec_gear.as_str()));
                    let peer_cs = dst.format_call();
                    if !peer_cs.is_empty() {
                        m.insert("peer".to_owned(), json!(peer_cs));
                    }
                    m.insert("seq".to_owned(), json!(ack_seq));
                    if rx_res.est_snr_db.is_finite() {
                        m.insert("rx_snr_db".to_owned(), json!(round2(rx_res.est_snr_db)));
                    }
                    if rx_res.evm_db.is_finite() {
                        m.insert("rx_evm_db".to_owned(), json!(round2(rx_res.evm_db)));
                    }
                    m.insert("narrow_only".to_owned(), json!(use_narrow));
                    m.insert("acked".to_owned(), json!(ok));
                    m.insert("rv_used".to_owned(), json!(rx_res.rv));
                    if let Some(d) = dial_hz.filter(|&f| f > 0.0) {
                        m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                    }
                    l.log_event("acm_step", m);
                }
            }
        }
        // Asymmetric HF path optimization:
        // - In wide sessions, if the incoming peer burst was weak/narrow (G0/N1) but our OWN
        //   outbound path has proven wide G1+ (or N1) headroom via fresh peer reports, send our
        //   SACK at G1 or N1 instead of burning 7.94 s on G0.
        // - In 500 Hz narrow sessions, if BOTH incoming SNR and our fresh outbound SNR have strong
        //   headroom (not blocked by a prior lost SACK), upgrade positive session SACKs to N3
        //   (3.74 s) or N2 (3.94 s) instead of always N1 (4.34 s). Stateless DGRAM ACKs
        //   (`sess_bound == false`) and HARQ NACKs (`ok == false`) always stay at robust N1/G0.
        let now = self.clock.now();
        let fresh_outbound = st.outbound_report_at.is_some_and(|t| {
            now.saturating_duration_since(t).as_secs_f64() <= SACK_UPGRADE_MAX_REPORT_AGE_SEC
                && st.sack_upgrade_blocked_at.is_none_or(|b| t > b)
        });
        if sess_bound && ok && !force_robust && use_narrow && fresh_outbound && ack_gear == GearId::N1 {
            if let Some(out_snr) = st.acm.snr_ewma_db {
                let n3_idx = st.acm.index_of(GearId::N3);
                let n2_idx = st.acm.index_of(GearId::N2);
                if rx_res.est_snr_db >= 17.5
                    && out_snr >= 17.5
                    && rec_gear == GearId::N3
                    && n3_idx.is_some_and(|i| st.acm.max_idx >= i && st.acm.current_idx >= i)
                {
                    ack_gear = GearId::N3;
                } else if rx_res.est_snr_db >= 13.5
                    && out_snr >= 13.5
                    && matches!(rec_gear, GearId::N2 | GearId::N3)
                    && n2_idx.is_some_and(|i| st.acm.max_idx >= i && st.acm.current_idx >= i)
                {
                    ack_gear = GearId::N2;
                }
            }
        } else if sess_bound
            && ok
            && !force_robust
            && !use_narrow
            && fresh_outbound
            && !(st.peer_capabilities.iter().any(|c| c == CAP_FAST_TURN) && st.peer_sack_hint == 1)
        {
            if let Some(out_snr) = st.acm.snr_ewma_db {
                let out_gear = st.acm.current_gear().gear_id;
                if matches!(ack_gear, GearId::G0 | GearId::N1) {
                    if rx_res.delay_spread_ms < 3.25 && out_gear.is_wide() && out_snr >= 3.0 {
                        ack_gear = st.control_gear;
                    } else if ack_gear == GearId::G0 && out_gear == GearId::N1 && out_snr >= -1.5 {
                        ack_gear = GearId::N1;
                    }
                }
            }
        } else if force_robust {
            if sess_bound && session_id != 0 {
                // Peer re-sent a duplicate session frame (our previous SACK was lost): block SACK
                // upgrades until a newer outbound report succeeds, and on narrow bursts step
                // strictly down from whatever faster SACK gear we tried last.
                if let Some(prev_g) = st.last_sent_sack.as_ref().map(|ls| ls.gear_id) {
                    if prev_g != GearId::G0 {
                        st.sack_upgrade_blocked_at = Some(now);
                    }
                    if heard_narrow {
                        if (prev_g.is_wide() && ack_gear.is_wide())
                            || matches!(prev_g, GearId::N2 | GearId::N3)
                        {
                            ack_gear = if rx_res.est_snr_db >= NARROW_EST_SNR_FOR_N1_DB {
                                GearId::N1
                            } else {
                                GearId::G0
                            };
                        } else if (prev_g == GearId::N1 && ack_gear == GearId::N1)
                            || prev_g == GearId::G0
                        {
                            ack_gear = GearId::G0;
                        }
                    }
                }
            } else if use_narrow || heard_narrow {
                // Connectionless duplicate FLAG_ACK_REQ narrow DGRAM (session_id == 0):
                // step directly down to rugged G0 without touching any unrelated session's
                // `sack_upgrade_blocked_at` state.
                ack_gear = GearId::G0;
            } else if !matches!(ack_gear, GearId::G0 | GearId::N1 | GearId::G1) {
                // Connectionless duplicate FLAG_ACK_REQ wide DGRAM (session_id == 0):
                // step explicitly down to rugged wide G1 (independent of `control_gear`, which
                // may be G2) without touching any unrelated session's `sack_upgrade_blocked_at`.
                ack_gear = GearId::G1;
            }
        }

        // Apply zero-byte 2-bit reverse-SACK gear hint from `FLAG_FAST_TURN` peer on wide
        // positive session SACKs when `!force_robust`: avoids unproven G2 SACK suicide on
        // asymmetric 100W-vs-QRP links and avoids 4.34 s N1 SACKs when the peer's beam hears us
        // cleanly at G1+.
        if sess_bound
            && ok
            && !force_robust
            && !use_narrow
            && st.peer_sack_hint != 0
            && st.peer_capabilities.iter().any(|c| c == CAP_FAST_TURN)
        {
            match st.peer_sack_hint {
                1 if ack_gear == GearId::G2 => {
                    ack_gear = st.control_gear;
                }
                2 if ack_gear == GearId::G2 || rx_res.delay_spread_ms < 3.25 => {
                    ack_gear = st.control_gear;
                }
                3 if !heard_narrow
                    && !sack_upgrade_blocked
                    && g2_idx.is_some_and(|i| st.acm.max_idx >= i) =>
                {
                    ack_gear = GearId::G2;
                }
                3 if heard_narrow && rx_res.delay_spread_ms < 3.25 => {
                    ack_gear = st.control_gear;
                }
                _ => {}
            }
        }

        let mut meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((ack_seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(ok)),
            cbor_kv("next_rv", CborValue::Integer((next_rv as i64).into())),
            cbor_kv("sub_count", CborValue::Integer((sub_count as i64).into())),
            cbor_kv("snr", CborValue::Float(round1(rx_res.est_snr_db))),
            cbor_kv("evm", CborValue::Float(round1(rx_res.evm_db))),
            cbor_kv("rec_gear", CborValue::Text(rec_gear.as_str().to_owned())),
        ];
        if let Some(bm) = ack_bitmap {
            meta.push(cbor_kv("ack_bitmap", CborValue::Integer((bm as i64).into())));
        }
        let seq = st.alloc_seq();
        let mut sack = L2Frame::new(FrameType::Sack, st.session_local_addr(), dst.clone());
        sack.seq = seq;
        sack.session_id = session_id;
        sack.flags = FrameFlags {
            narrow: use_narrow,
            ..Default::default()
        }
        .to_u8();
        sack.meta = meta;
        let mut short_sack_tx: Option<ShortSack> = None;
        let mut short_sack_stepped_down = false;
        if allow_narrow_v2 && sub_count <= 8 && ack_bitmap.unwrap_or(0) <= 0xFF {
            // Compact Narrow Short-SACK (1.54 s Fast QPSK / 1.94 s Robust pi/2-BPSK).
            // Step-down chain on repeated `force_robust`: Fast QPSK -> Robust BPSK -> Legacy G0.
            // Routine HARQ NACKs (`!ok`) and transient `< 6.5 dB` bursts use Robust BPSK without
            // latching `short_sack_stepped_down`, so subsequent clean bursts recover to Fast QPSK.
            let prev_stepped_down = st
                .last_sent_sack
                .as_ref()
                .is_some_and(|ls| ls.short_sack_stepped_down);
            let prev_legacy_g0 = st
                .last_sent_sack
                .as_ref()
                .is_some_and(|ls| ls.short_sack_robust.is_none() && ls.gear_id == GearId::G0);
            if force_robust && (prev_stepped_down || prev_legacy_g0) {
                ack_gear = GearId::G0;
                short_sack_tx = None;
            } else {
                // 2.0 dB hysteresis around the Fast QPSK (1.48 s) <-> Robust BPSK (1.88 s) switch:
                // drop to Robust BPSK below 6.5 dB narrow SNR (~-1.3 dB in 2.5 kHz); once on Robust
                // BPSK, require >= 8.5 dB narrow SNR (~+0.7 dB in 2.5 kHz) to upgrade back to Fast
                // QPSK, avoiding SACK chatter on marginal Park-to-Park QRP links.
                let prev_robust = st
                    .last_sent_sack
                    .as_ref()
                    .and_then(|ls| ls.short_sack_robust);
                let snr_thresh = if prev_robust == Some(true) || prev_legacy_g0 { 8.5 } else { 6.5 };
                let robust_bpsk = !ok || force_robust || rx_res.est_snr_db < snr_thresh;
                short_sack_stepped_down = force_robust;
                short_sack_tx = Some(ShortSack {
                    session_id,
                    ack_seq,
                    ok,
                    next_rv,
                    sub_count,
                    ack_bitmap: ack_bitmap.unwrap_or(0) as u8,
                    rec_gear,
                    snr_db: Some(round1(rx_res.est_snr_db)),
                    evm_db: Some(round1(rx_res.evm_db)),
                    robust_bpsk,
                });
                ack_gear = if robust_bpsk { GearId::G0 } else { GearId::N0 };
            }
        }
        if sess_bound && session_id != 0 {
            st.last_sent_sack = Some(LastSentSack {
                sack_seq: seq,
                ack_seq,
                ok,
                ack_bitmap,
                sub_count,
                frame: sack.clone(),
                carrier_hz,
                sess_bound,
                gear_id: ack_gear,
                short_sack_robust: short_sack_tx.map(|ss| ss.robust_bpsk),
                short_sack_stepped_down,
                retried: false,
            });
        }
        st.queue_control_tx_locked(sack, ack_gear, carrier_hz, sess_bound, dial_hz);
        if let Some(last) = st.pending_control_tx.last_mut() {
            last.short_sack = short_sack_tx;
            if sess_bound && (!ok || expect_peer_followup) {
                last.expect_peer_followup = true;
            }
        }
    }

    fn maybe_reply_stale_disconnect_locked(
        st: &mut EngineState,
        now: MonoTime,
        frame: &L2Frame,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
        dial_hz: Option<f64>,
    ) -> Option<String> {
        if st.link_state != LinkState::Idle
            || st.tx_hold
            || !st.accept_inbound_connects
            || frame.session_id == 0
        {
            return None;
        }
        let (peer_str, disc_sid, disc_mono) = st.last_disconnected_session.clone()?;
        if now.saturating_duration_since(disc_mono).as_secs_f64() > 120.0 {
            st.last_disconnected_session = None;
            return None;
        }
        if frame.src.format_call() != peer_str || frame.session_id != disc_sid {
            return None;
        }
        if st
            .stale_disc_reply_mono
            .is_some_and(|t| now.saturating_duration_since(t).as_secs_f64() < 6.0)
        {
            return None;
        }
        st.stale_disc_reply_mono = Some(now);
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let use_narrow = heard_narrow || st.narrow_only || st.narrow_locked;
        let (reply_gear, _) = st.reply_and_rec_gear_ext_locked(rx, use_narrow, st.control_gear, false);
        let reply_slot = if heard_narrow {
            pkt.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };
        let seq = st.alloc_seq();
        let reply_src = if !frame.dst.broadcast && !frame.dst.callsign.is_empty() {
            frame.dst.clone()
        } else {
            st.local_addr.clone()
        };
        let mut disc = L2Frame::new(FrameType::Disconnect, reply_src, frame.src.clone());
        disc.seq = seq;
        disc.session_id = disc_sid;
        disc.flags = FrameFlags {
            eot_id: true,
            narrow: use_narrow,
            ..Default::default()
        }
        .to_u8();
        disc.meta = vec![cbor_kv(
            "id",
            CborValue::Text(format!("DE {} SK", st.local_addr.format_call())),
        )];
        st.queue_control_tx_with_reply_locked(disc, reply_gear, reply_slot, false, true, dial_hz);
        let what = if frame.ftype == FrameType::Sack {
            "SACK"
        } else {
            "DATA"
        };
        Some(format!(
            "[L2] Stale {what} from recently disconnected {peer_str} (sid=0x{disc_sid:04x}) — re-sending DISCONNECT ({})",
            reply_gear.as_str()
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn record_heard_and_spot(
        &self,
        src_call: &str,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
        ftype_name: &str,
        dst_str: &str,
        grid: &str,
        pwr_dbm: Option<u8>,
        caps: u8,
        stream_id: Option<u8>,
        emit_spot: bool,
    ) -> JsonValue {
        let now_mono = self.clock.now();
        let now_utc = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        let dial_hz = self.backend.get_dial_freq_hz();
        let carrier_hz = pkt.carrier_hz;
        let rf_freq_hz = dial_hz.and_then(|d| {
            if d > 0.0 {
                Some(d + carrier_hz + rx.total_cfo_hz)
            } else {
                None
            }
        });
        let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
        let wide_est = if heard_narrow {
            rx.est_snr_db - NARROW_SNR_OFFSET_DB
        } else {
            rx.est_snr_db
        };
        let wide_evm = if heard_narrow {
            rx.evm_db + NARROW_SNR_OFFSET_DB
        } else {
            rx.evm_db
        };
        let narrow_est = if heard_narrow {
            rx.est_snr_db
        } else {
            rx.est_snr_db + NARROW_SNR_OFFSET_DB
        };
        let narrow_evm = if heard_narrow {
            rx.evm_db
        } else {
            rx.evm_db - NARROW_SNR_OFFSET_DB
        };
        let gear_id = rx.header.as_ref().map_or(GearId::G0, |h| h.gear_id);
        let cs_key = src_call.trim().to_ascii_uppercase();

        let (local_call, rec_wide, rec_narrow) = {
            let mut st = self.state.lock().unwrap();
            let rec_wide = if !st.narrow_only {
                st.acm.recommend_gear_for_channel(
                    wide_est,
                    Some(wide_evm),
                    rx.delay_spread_ms,
                    rx.doppler_coherence,
                )
            } else {
                GearId::G2
            };
            let rec_narrow = recommend_narrow_gear_for_channel_ext(
                narrow_est,
                Some(narrow_evm),
                rx.delay_spread_ms,
                true,
            );
            let prev = st.heard.get(&cs_key).cloned();
            st.heard.insert(
                cs_key.clone(),
                HeardStation {
                    callsign: cs_key.clone(),
                    last_seen_utc: now_utc.clone(),
                    last_seen_mono: now_mono,
                    snr_db: rx.est_snr_db,
                    evm_db: rx.evm_db,
                    cfo_hz: rx.total_cfo_hz,
                    carrier_hz,
                    rf_freq_hz,
                    gear_id,
                    rec_wide_gear: rec_wide,
                    rec_narrow_gear: rec_narrow,
                    delay_spread_ms: rx.delay_spread_ms,
                    doppler_coherence: rx.doppler_coherence,
                    grid: if !grid.is_empty() {
                        grid.to_owned()
                    } else {
                        prev.as_ref().map(|p| p.grid.clone()).unwrap_or_default()
                    },
                    pwr_dbm: pwr_dbm.or_else(|| prev.as_ref().and_then(|p| p.pwr_dbm)),
                    caps: if caps != 0 {
                        caps
                    } else {
                        prev.as_ref().map_or(0, |p| p.caps)
                    },
                    last_ftype: ftype_name.to_owned(),
                    last_dst: dst_str.to_owned(),
                    rx_count: prev.as_ref().map_or(1, |p| p.rx_count + 1),
                },
            );
            st.heard
                .retain(|_, h| now_mono.saturating_duration_since(h.last_seen_mono).as_secs_f64() <= HEARD_TTL_SEC);
            while st.heard.len() > MAX_HEARD_STATIONS {
                if let Some(oldest_key) = st
                    .heard
                    .iter()
                    .min_by_key(|(_, h)| h.last_seen_mono)
                    .map(|(k, _)| k.clone())
                {
                    st.heard.remove(&oldest_key);
                } else {
                    break;
                }
            }
            (st.local_addr.format_call(), rec_wide, rec_narrow)
        };

        let spot = json!({
            "ts_utc": now_utc,
            "rx_call": local_call,
            "src": cs_key,
            "dst": dst_str,
            "ftype": ftype_name,
            "stream_id": stream_id,
            "gear": gear_id.as_str(),
            "rec_wide_gear": rec_wide.as_str(),
            "rec_narrow_gear": rec_narrow.as_str(),
            "mode": if heard_narrow { "OHF500" } else { "OHF2800" },
            "rf_freq_hz": rf_freq_hz.map(round1),
            "dial_freq_hz": dial_hz.map(round1),
            "carrier_hz": round1(carrier_hz),
            "cfo_hz": round2(rx.total_cfo_hz),
            "snr_db": round2(rx.est_snr_db),
            "evm_db": round2(rx.evm_db),
            "delay_spread_ms": round3(rx.delay_spread_ms),
            "coherence": round3(rx.doppler_coherence),
            "tx_grid": grid,
            "tx_pwr_dbm": pwr_dbm,
            "caps": caps,
        });

        let (spot_cb, telem_cb) = {
            let cbs = self.callbacks.lock().unwrap();
            (cbs.on_spot_rx.clone(), cbs.on_burst_telemetry.clone())
        };
        if emit_spot {
            if let Some(logger) = &self.logger {
                if let Some(obj) = spot.as_object() {
                    let mut m = obj.clone();
                    m.remove("ts_utc");
                    logger.log_event("spot_rx", m);
                }
            }
            if let Some(f) = spot_cb {
                f(spot.clone());
            }
        }
        if let Some(f) = telem_cb {
            f(rx.clone(), spot.clone());
        }
        spot
    }

    fn run_tick(&self, rx_timeout: Duration) {
        self.check_busy_context();
        let now = self.clock.now();
        let held = self.is_tx_held();
        self.track_busy_hold(now, held);
        self.service_tx_queue(now, held);

        // 1. Process incoming RF bursts first (drain a bounded batch of already-queued bursts so
        //    a valid CONN_ACK/SACK sitting behind noise is decoded before any timeout commits).
        if let Some(pkt) = self.backend.receive(rx_timeout) {
            self.handle_rx_packet(pkt);
            for _ in 1..MAX_RX_DRAIN_PER_TICK {
                if self.stopping.load(Ordering::SeqCst) || !self.backend.has_pending_rx() {
                    break;
                }
                if let Some(next_pkt) = self.backend.receive(Duration::ZERO) {
                    self.handle_rx_packet(next_pkt);
                } else {
                    break;
                }
            }
        }

        self.service_tx_queue(self.clock.now(), self.is_tx_held());
        self.service_qsy_timers(self.clock.now());
        self.service_abort_retries(self.clock.now());
        self.service_graceful_disconnect(self.clock.now());

        // Operator TX Hold or active live calibration: normal L2 TX must not key concurrently.
        {
            let st = self.state.lock().unwrap();
            if st.tx_hold || st.calibrating_tx {
                return;
            }
        }

        // 2. Enforce § 97.119 periodic 10-minute ID timer (active links only — never key up while IDLE)
        let now = self.clock.now();
        {
            let dial_hz = self.backend.cached_dial_freq_hz();
            let mut st = self.state.lock().unwrap();
            let retry_ok = st.id_retry_after.is_none_or(|t| now >= t);
            let link_active = matches!(st.link_state, LinkState::Connecting | LinkState::Connected);
            if link_active && st.id_tracker.id_due_periodic(now) && retry_ok {
                if st.cw_id_enabled {
                    if st.pending_cw_id.is_none() {
                        st.queue_cw_id_locked(now, "periodic", "", 0.0, 30.0);
                    }
                } else if !st
                    .pending_control_tx
                    .iter()
                    .any(|c| c.frame.ftype == FrameType::IdFrame)
                {
                    let dst = st
                        .peer_addr
                        .clone()
                        .unwrap_or_else(|| CallsignAddress::parse("CQ").unwrap());
                    let seq = st.alloc_seq();
                    let mut frame = L2Frame::new(FrameType::IdFrame, st.local_addr.clone(), dst);
                    frame.seq = seq;
                    frame.session_id = if st.link_state == LinkState::Connected {
                        st.session_id
                    } else {
                        0
                    };
                    frame.flags = FrameFlags {
                        eot_id: true,
                        ..Default::default()
                    }
                    .to_u8();
                    frame.meta = vec![cbor_kv(
                        "id",
                        CborValue::Text(format!("DE {} OPEN-HF-2800", st.local_addr.format_call())),
                    )];
                    let ctrl_g = st.control_gear;
                    let c_hz = st.session_carrier_hz;
                    let s_bound = st.link_state == LinkState::Connected;
                    let id = st.queue_control_tx_with_reply_locked(frame, ctrl_g, c_hz, s_bound, false, dial_hz);
                    if let Some(item) = st.pending_control_tx.iter_mut().find(|c| c.id == id) {
                        item.is_periodic_id = true;
                    }
                }
            }
        }

        // 3. Drain immediate control frames
        let ctrl_cand = {
            let held_now = self.is_tx_held();
            let st = self.state.lock().unwrap();
            st.pending_control_tx
                .iter()
                .find(|c| {
                    if c.session_bound {
                        !self
                            .backend
                            .is_burst_active_near(c.carrier_hz, c.gear_id.is_narrow())
                    } else {
                        !held_now
                    }
                })
                .cloned()
        };
        if let Some(ctrl_item) = ctrl_cand {
            let frm = ctrl_item.frame.clone();
            let g = ctrl_item.gear_id;
            let c_hz = ctrl_item.carrier_hz;
            let item_id = ctrl_item.id;
            let session_bound = ctrl_item.session_bound;
            let expect_peer_followup = ctrl_item.expect_peer_followup;
            let ends_disconnect = ctrl_item.ends_disconnect;
            let is_id = match frm.ftype {
                FrameType::IdFrame
                | FrameType::Disconnect
                | FrameType::Connect
                | FrameType::ConnBusy => true,
                FrameType::ConnAck => {
                    let local_base = self.state.lock().unwrap().local_addr.callsign.clone();
                    frm.src.callsign.eq_ignore_ascii_case(&local_base)
                }
                _ => false,
            };

            let gate_passed = Arc::new(AtomicBool::new(false));
            let held_or_gone = Arc::new(AtomicBool::new(false));
            let gp = Arc::clone(&gate_passed);
            let hog = Arc::clone(&held_or_gone);

            let wire = pack_l2_frame(&frm).unwrap_or_default();
            let sent_ctrl = self.transmit_wire_inner(
                &wire,
                g,
                frm.seq,
                0,
                is_id,
                ftype_name(frm.ftype),
                c_hz,
                None,
                ctrl_item.is_interrogation_reply,
                ctrl_item.short_sack.as_ref(),
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let mut st = self.state.lock().unwrap();
                    let Some(pos) = st.pending_control_tx.iter().position(|c| c.id == item_id) else {
                        hog.store(true, Ordering::SeqCst);
                        return false;
                    };
                    if self.stopping.load(Ordering::SeqCst)
                        || st.tx_hold
                        || if session_bound {
                            self.backend
                                .is_burst_active_near(c_hz, g.is_narrow())
                        } else {
                            h
                        }
                    {
                        hog.store(true, Ordering::SeqCst);
                        return false;
                    }
                    st.pending_control_tx.remove(pos);
                    st.tx_event_seq += 1;
                    gp.store(true, Ordering::SeqCst);
                    true
                }),
            );

            let passed = gate_passed.load(Ordering::SeqCst);
            let deferred = held_or_gone.load(Ordering::SeqCst);
            let tx_hold_now = self.state.lock().unwrap().tx_hold;
            let stopping_now = self.stopping.load(Ordering::SeqCst);
            let held_mid_encode = !sent_ctrl && !deferred && (tx_hold_now || stopping_now);

            if held_mid_encode && passed && !stopping_now {
                let mut st = self.state.lock().unwrap();
                if !st.pending_control_tx.iter().any(|c| c.id == item_id) {
                    st.pending_control_tx.insert(0, ctrl_item);
                    st.tx_event_seq += 1;
                }
            } else if !passed && !deferred && !held_mid_encode {
                let mut st = self.state.lock().unwrap();
                if let Some(pos) = st.pending_control_tx.iter().position(|c| c.id == item_id) {
                    st.pending_control_tx.remove(pos);
                    st.tx_event_seq += 1;
                }
            }

            if sent_ctrl && frm.ftype == FrameType::Sack && expect_peer_followup {
                let y = self.backend.post_sack_yield();
                if !y.is_zero() {
                    self.state.lock().unwrap().sack_yield_until = Some(self.clock.now() + y);
                }
            }

            if !sent_ctrl && frm.ftype == FrameType::IdFrame && !tx_hold_now {
                self.state.lock().unwrap().id_retry_after =
                    Some(self.clock.now() + Duration::from_secs_f64(5.0));
            }

            if sent_ctrl && frm.ftype == FrameType::QsyAck {
                self.maybe_complete_qsy_tune_after_accept(item_id);
            }
            if sent_ctrl && frm.ftype == FrameType::QsyReq {
                let req_qid = unpack_qsy_req_meta(&frm.meta).ok().map(|p| p.qid);
                let now_req = self.clock.now();
                self.state
                    .lock()
                    .unwrap()
                    .rearm_qsy_proposal_after_req_tx_locked(req_qid, now_req);
            }

            if (frm.ftype == FrameType::Disconnect || ends_disconnect)
                && !held_mid_encode
                && (passed || !deferred)
            {
                let now_disc = self.clock.now();
                let (emit_s, old_p) = {
                    let mut st = self.state.lock().unwrap();
                    if st.link_state == LinkState::Disconnecting {
                        if frm.ftype == FrameType::Disconnect
                            && st.cw_id_enabled
                            && sent_ctrl
                            && !stopping_now
                            && !st.tx_hold
                        {
                            let op = st.reset_session_state_locked(false);
                            st.purge_session_control_tx_locked();
                            st.peer_addr = None;
                            st.active_called_addr = None;
                            st.connect_originator.clear();
                            st.session_carrier_hz = USB_CARRIER_HZ as f64;
                            st.queue_cw_id_locked(now_disc, "disconnect", "", 0.0, DISCONNECT_MAX_HOLD_SEC);
                            // Hold Disconnecting until the EOT CW ID completes so shared-radio hosts
                            // (e.g. linbpq) do not see DISCONNECTED while PTT is still about to key.
                            (false, op)
                        } else {
                            let op = st.finish_disconnect_to_idle_locked();
                            (true, op)
                        }
                    } else {
                        (false, Vec::new())
                    }
                };
                self.clear_phy_peers(&old_p);
                if emit_s {
                    self.emit_state();
                }
            }
            return;
        }

        // 3a. Drain queued audio CW ID
        let (cw_job, cw_expired_emit, cw_expired_old_p): (Option<PendingCwId>, bool, Vec<String>) = {
            let now_cw = self.clock.now();
            let burst_cw = self.session_burst_active();
            let mut st = self.state.lock().unwrap();
            if let Some(cw) = st.pending_cw_id.clone() {
                if now_cw > cw.expires {
                    let is_disc_cw = cw.ends_disconnect;
                    st.pending_cw_id = None;
                    if cw.reason == "periodic" && !is_disc_cw && !st.tx_hold {
                        // Never drop a due §97.119 periodic ID at TTL expiry if burst_cw deferred it.
                        (Some(cw), false, Vec::new())
                    } else if is_disc_cw && st.link_state == LinkState::Disconnecting {
                        (None, true, st.finish_disconnect_to_idle_locked())
                    } else {
                        (None, false, Vec::new())
                    }
                } else if now_cw >= cw.not_before
                    && (cw.reason != "peer_disconnect"
                        || !burst_cw
                        || cw.expires.saturating_duration_since(now_cw).as_secs_f64() <= 2.0)
                    && (cw.reason != "periodic"
                        || !burst_cw
                        || cw.expires.saturating_duration_since(now_cw).as_secs_f64() <= 2.0)
                {
                    st.pending_cw_id = None;
                    (Some(cw), false, Vec::new())
                } else {
                    (None, false, Vec::new())
                }
            } else {
                (None, false, Vec::new())
            }
        };
        self.clear_phy_peers(&cw_expired_old_p);
        if cw_expired_emit {
            self.emit_state();
        }
        if let Some(cw) = cw_job {
            let sent_cw = self.transmit_cw_id(&cw.reason, &cw.text);
            if !sent_cw && cw.reason == "periodic" && !self.state.lock().unwrap().tx_hold {
                self.state.lock().unwrap().id_retry_after =
                    Some(self.clock.now() + Duration::from_secs_f64(5.0));
            }
            if cw.ends_disconnect {
                let (emit_s, old_p) = {
                    let mut st = self.state.lock().unwrap();
                    if st.link_state == LinkState::Disconnecting {
                        (true, st.finish_disconnect_to_idle_locked())
                    } else {
                        (false, Vec::new())
                    }
                };
                self.clear_phy_peers(&old_p);
                if emit_s {
                    self.emit_state();
                }
            }
            return;
        }

        // 3b. Dead-peer watchdog while channel is continuously busy (#5)
        {
            let now = self.clock.now();
            let held_now = self.is_tx_held();
            let conn_held_now = self.connected_data_held();
            let mut watchdog_fired: Option<(String, f64, Vec<String>, bool)> = None;
            {
                let mut st = self.state.lock().unwrap();
                let wants_tx = matches!(st.link_state, LinkState::Connecting | LinkState::Connected)
                    && (st.in_flight.as_ref().is_some_and(|inf| !inf.is_probe)
                        || !st.retry_subframes.is_empty()
                        || st.streams.values().any(StreamState::has_tx_data));
                // VARA HF / PACTOR LBT semantics: Connecting defers to full passband BUSY, while an
                // already-Connected ARQ link (Wide or Narrow) defers only to an incoming Open-HF
                // burst overlapping its session band (#62, #140).
                let data_held_now = if st.link_state == LinkState::Connected {
                    conn_held_now
                } else {
                    held_now
                };
                if wants_tx && data_held_now {
                    let since = *st.busy_tx_wait_since.get_or_insert(now);
                    let busy_dead_sec = (st.max_link_timeouts as f64 * st.ack_timeout_sec * 2.0)
                        .max(st.ack_timeout_sec * 3.0);
                    let elapsed = now.saturating_duration_since(since).as_secs_f64();
                    if elapsed >= busy_dead_sec {
                        let peer_s = st
                            .peer_addr
                            .as_ref()
                            .map(CallsignAddress::format_call)
                            .unwrap_or_else(|| "peer".to_owned());
                        // Channel has been continuously occupied for busy_dead_sec — drop cleanly
                        // to IDLE without queuing a delayed EOT ID_FRAME onto a busy frequency.
                        let eot_skipped = st.eot_id_owed_locked();
                        let old_p = st.finish_disconnect_to_idle_locked();
                        st.last_disconnect_reason = "timeout".to_owned();
                        watchdog_fired = Some((peer_s, elapsed, old_p, eot_skipped));
                    }
                } else {
                    st.busy_tx_wait_since = None;
                }
            }
            if let Some((peer_s, elapsed, old_p, eot_skipped)) = watchdog_fired {
                self.clear_phy_peers(&old_p);
                self.trace(&format!(
                    "[WATCHDOG] Peer {peer_s} unreachable while channel busy for {elapsed:.1}s — auto-disconnecting to IDLE"
                ));
                if let Some(logger) = &self.logger {
                    let mut m = JsonMap::new();
                    m.insert("peer".to_owned(), json!(peer_s));
                    m.insert("silent_sec".to_owned(), json!(round2(elapsed)));
                    m.insert("eot_id_skipped".to_owned(), json!(eot_skipped));
                    logger.log_event("dead_peer_busy_timeout", m);
                }
                if eot_skipped {
                    // § 97.119 audit trail: the owed end-of-communication ID is deliberately not sent
                    // onto a channel that has been occupied for the whole hold (#62).
                    self.trace(&format!(
                        "[ID] EOT station ID skipped: channel occupied {elapsed:.0} s (dead_peer_busy_timeout)"
                    ));
                }
                self.emit_state();
                return;
            }
        }

        // Listen-Before-Talk (LBT) + CSMA/CA deferral tracking for connectionless traffic (auto-relays,
        // datagrams, beacons) and outbound CONNECT setup. Connected ARQ session DATA (Wide or Narrow)
        // below bypasses passive passband BUSY (VARA HF / PACTOR semantics) and defers only to an
        // incoming Open-HF burst overlapping its session band (#62, #140).
        let lbt_held = self.is_tx_held();
        if lbt_held {
            let mut st = self.state.lock().unwrap();
            if !st.pending_dgrams_tx.is_empty() {
                st.mac.note_deferred();
            }
        }

        // 3c. Promote any matured attended-only 1-hop auto-relays into pending_dgrams_tx
        if !lbt_held {
            let now = self.clock.now();
            let matured: Vec<LastRelayableMsg> = {
                let mut st = self.state.lock().unwrap();
                if st.unattended || !st.relay_enabled || st.tx_hold || !st.accept_inbound_connects {
                    st.pending_auto_relays.clear();
                    Vec::new()
                } else {
                    let mut ready = Vec::new();
                    let mut keep = Vec::new();
                    for item in st.pending_auto_relays.drain(..) {
                        if now >= item.ready_at {
                            ready.push(item.msg);
                        } else {
                            keep.push(item);
                        }
                    }
                    st.pending_auto_relays = keep;
                    ready
                }
            };
            for msg in matured {
                let env = RelayEnvelope {
                    orig: msg.orig.clone(),
                    seq: msg.seq,
                    hop: 1,
                    stream_id: msg.stream_id,
                    payload: msg.payload.clone(),
                };
                if let Ok(wire_body) = pack_relay_envelope(&env) {
                    if let Ok(dst_addr) = CallsignAddress::parse(&msg.group) {
                        let cached_dial = self.backend.cached_dial_freq_hz();
                        let mut st = self.state.lock().unwrap();
                        let rate_ok = st.last_auto_relay_mono.is_none_or(|t| {
                            now.saturating_duration_since(t).as_secs_f64() >= RELAY_MIN_INTERVAL_SEC
                        });
                        if rate_ok && !st.unattended && st.relay_enabled && !st.tx_hold && st.accept_inbound_connects {
                            let use_seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::Dgram, st.local_addr.clone(), dst_addr);
                            frame.seq = use_seq;
                            frame.stream_id = StreamId::Relay as u8;
                            frame.flags = FrameFlags {
                                eot_id: true,
                                ..Default::default()
                            }
                            .to_u8();
                            frame.payload = wire_body;
                            let id = st.alloc_item_id();
                            let ctx_ignore = st.ignore_busy;
                            let ctx_narrow = st.narrow_only;
                            st.pending_dgrams_tx.push(PendingDatagram {
                                id,
                                frame,
                                gear_id: msg.gear_id,
                                rv: 0,
                                carrier_hz: msg.carrier_hz,
                                ready_at: now,
                                held_since: None,
                                ctx_dial_hz: cached_dial,
                                ctx_ignore_busy: ctx_ignore,
                                ctx_narrow,
                                max_retries: 0,
                                retry_timeout_sec: 10.0,
                                is_retry: false,
                            });
                            st.relay_tx_count += 1;
                            st.last_auto_relay_mono = Some(now);
                            st.deferred_traces.push(format!(
                                "[RELAY] Auto-relaying 1-hop {} (seq={}) to {}",
                                msg.orig, msg.seq, msg.group
                            ));
                        } else if !rate_ok && !st.unattended && st.relay_enabled && !st.tx_hold && st.accept_inbound_connects {
                            // Rate-limited: defer (never drop) until the minimum relay spacing has
                            // passed. Another station's relay of the same message still cancels it.
                            let next_at = st
                                .last_auto_relay_mono
                                .map(|t| t + Duration::from_secs_f64(RELAY_MIN_INTERVAL_SEC))
                                .unwrap_or(now);
                            if st.pending_auto_relays.len() >= MAX_PENDING_AUTO_RELAYS {
                                st.pending_auto_relays.remove(0);
                                st.deferred_traces.push(
                                    "[RELAY] Auto-relay backlog full; dropped the oldest pending relay"
                                        .to_owned(),
                                );
                            }
                            st.deferred_traces.push(format!(
                                "[RELAY] Rate limit: deferring 1-hop relay of {} (seq={}) to {} by {:.1}s",
                                msg.orig,
                                msg.seq,
                                msg.group,
                                next_at.saturating_duration_since(now).as_secs_f64()
                            ));
                            st.pending_auto_relays.push(PendingAutoRelay {
                                msg,
                                ready_at: next_at,
                            });
                        }
                    }
                }
            }
            self.flush_deferred_traces();
        }

        // 4. Drain connectionless FEC-only datagrams (gated by Virtual Carrier Sense NAV + CSMA/CA)
        // 3d. Service automatic 2-turn ACKed DGRAM turn-retry timers (Chase `rv = 3` retry on
        //     missing peer SACK, or emit timeout `on_dgram_ack(ok=false)` after final attempt).
        {
            let now = self.clock.now();
            let cached_dial = self.backend.cached_dial_freq_hz();
            self.cancel_stale_ack_dgrams_on_context_change(cached_dial);
            let mut timed_out_evts: Vec<DgramAckInfo> = Vec::new();
            let mut retry_traces: Vec<String> = Vec::new();
            {
                let mut st = self.state.lock().unwrap();
                let expired_seqs: Vec<u16> = st
                    .pending_ack_dgrams
                    .iter()
                    .filter_map(|(&seq, pd)| pd.deadline.filter(|&dl| now >= dl).map(|_| seq))
                    .collect();
                for seq in expired_seqs {
                    let Some(mut pd) = st.pending_ack_dgrams.remove(&seq) else {
                        continue;
                    };
                    if pd.retries_left > 0 {
                        // Drop retry cleanly if the operator QSY'd (>= 100 Hz) or switched
                        // narrow/wide mode since the original datagram was sent (never transmit a
                        // stale retry on a new band/frequency).
                        let dial_moved = match (pd.ctx_dial_hz, cached_dial) {
                            (Some(orig_f), Some(cur_f)) => (cur_f - orig_f).abs() >= 100.0,
                            _ => false,
                        };
                        let mode_changed = pd.ctx_narrow != st.narrow_only;
                        if dial_moved || mode_changed {
                            st.recent_ack_req_dgrams.remove(&seq);
                            let dst_s = pd.frame.dst.format_call();
                            retry_traces.push(format!(
                                "[DGRAM] Canceled retry seq={seq} (dial or mode changed)"
                            ));
                            timed_out_evts.push(DgramAckInfo {
                                src: dst_s,
                                ack_seq: seq,
                                ok: false,
                                snr_db: None,
                                evm_db: None,
                                rec_gear: None,
                            });
                            continue;
                        }
                        pd.retries_left -= 1;
                        pd.attempts = pd.attempts.saturating_add(1);
                        pd.deadline = None; // re-armed once the retry burst actually finishes TX
                        // Keep L2 frame bytes bit-identical to attempt 1 so the L1 `rv = 3`
                        // Chase retry soft-combines cleanly with any prior RV0 soft buffer.
                        let retry_frame = pd.frame.clone();
                        let id = st.alloc_item_id();
                        let g = pd.gear_id;
                        let c_hz = pd.carrier_hz;
                        let rem = pd.retries_left;
                        let rt_sec = pd.retry_timeout_sec;
                        let att = pd.attempts;
                        let orig_dial = pd.ctx_dial_hz.or(cached_dial);
                        let orig_ignore = pd.ctx_ignore_busy;
                        let orig_narrow = pd.ctx_narrow;
                        let dst_s = retry_frame.dst.format_call();
                        st.pending_dgrams_tx.push(PendingDatagram {
                            id,
                            frame: retry_frame,
                            gear_id: g,
                            rv: 3,
                            carrier_hz: c_hz,
                            ready_at: now,
                            held_since: None,
                            ctx_dial_hz: orig_dial,
                            ctx_ignore_busy: orig_ignore,
                            ctx_narrow: orig_narrow,
                            max_retries: rem,
                            retry_timeout_sec: rt_sec,
                            is_retry: true,
                        });
                        st.pending_ack_dgrams.insert(seq, pd);
                        retry_traces.push(format!(
                            "[DGRAM] Retry seq={seq} to {dst_s} via {} rv=3 (attempt {att}, {rem} retries left)",
                            g.as_str()
                        ));
                    } else {
                        st.recent_ack_req_dgrams.remove(&seq);
                        let dst_s = pd.frame.dst.format_call();
                        retry_traces.push(format!(
                            "[DGRAM] ACK timeout seq={seq} to {dst_s} after {} attempt(s)",
                            pd.attempts
                        ));
                        timed_out_evts.push(DgramAckInfo {
                            src: dst_s,
                            ack_seq: seq,
                            ok: false,
                            snr_db: None,
                            evm_db: None,
                            rec_gear: None,
                        });
                    }
                }
            }
            for m in retry_traces {
                self.trace(&m);
            }
            if !timed_out_evts.is_empty() {
                let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
                if let Some(f) = cb {
                    for ev in timed_out_evts {
                        f(ev);
                    }
                }
            }
        }

        let dgram_cand = if lbt_held {
            None
        } else {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            if st.in_flight.is_none() {
                let has_ready = st.pending_dgrams_tx.first().is_some_and(|d| now >= d.ready_at);
                if has_ready {
                    let bypass_mac = st.ignore_busy && !st.unattended;
                    let mac_ready = if bypass_mac {
                        true
                    } else {
                        let nav_held = st.mac.is_nav_active(now);
                        let rng_val = st.rng.next_u64() as u32;
                        st.mac.poll_csma_ready(now, nav_held, rng_val)
                    };
                    if mac_ready {
                        st.pending_dgrams_tx.first().cloned()
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(dgram_item) = dgram_cand {
            let kind = format!("DGRAM/{}", port_name(dgram_item.frame.stream_id));
            let size = dgram_item.frame.payload.len();
            let item_id = dgram_item.id;
            let seq = dgram_item.frame.seq;
            let gear = dgram_item.gear_id;

            let started = Arc::new(AtomicBool::new(false));
            let deferred = Arc::new(AtomicBool::new(false));
            let held_out = Arc::new(Mutex::new(0.0_f64));
            let t0_out = Arc::new(Mutex::new(self.clock.now()));

            let s_flag = Arc::clone(&started);
            let d_flag = Arc::clone(&deferred);
            let h_ref = Arc::clone(&held_out);
            let t0_ref = Arc::clone(&t0_out);

            let wire = pack_l2_frame(&dgram_item.frame).unwrap_or_default();
            let sent = self.transmit_wire(
                &wire,
                gear,
                seq,
                dgram_item.rv,
                true,
                "DGRAM",
                dgram_item.carrier_hz,
                Some(dgram_item.frame.stream_id),
                false,
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let (rec, exp) = {
                        let mut st = self.state.lock().unwrap();
                        let Some(pos) = st.pending_dgrams_tx.iter().position(|d| d.id == item_id) else {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        };
                        if self.stopping.load(Ordering::SeqCst)
                            || st.tx_hold
                            || h
                            || st.in_flight.is_some()
                        {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        }
                        let removed = st.pending_dgrams_tx.remove(pos);
                        let now_send = self.clock.now();
                        let held_sec = removed
                            .held_since
                            .map(|t| now_send.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(0.0);
                        *h_ref.lock().unwrap() = held_sec;
                        st.active_tx_item = Some(TxQueueItem {
                            kind: kind.clone(),
                            seq,
                            gear: gear.as_str().to_owned(),
                            bytes: size as u64,
                            state: "sending".to_owned(),
                            reason: String::new(),
                            held_sec: round1(held_sec),
                            expires_in_sec: None,
                        });
                        s_flag.store(true, Ordering::SeqCst);
                        *t0_ref.lock().unwrap() = now_send;
                        let rec = st.record_tx_item_locked("sending", &kind, seq, gear, size, "", held_sec, None);
                        (rec, st.expire_setting())
                    };
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                    true
                }),
            );
            self.state.lock().unwrap().active_tx_item = None;

            if started.load(Ordering::SeqCst) {
                let aborted = self.backend.was_tx_aborted();
                // Deliberate difference: Python reaches "failed" through its `tx_exc` path
                // (backend raises, reason "TX error: ..."); see GEMINI.md PR #97.
                let tx_err = self.backend.last_tx_error();
                let tx_hold_now = self.state.lock().unwrap().tx_hold;
                let mut evicted_ack_evt: Option<DgramAckInfo> = None;
                let (end_state, end_reason): (&str, String) = if let Some(ref err) = tx_err {
                    self.trace(&format!("[TX] {kind} seq={seq} FAILED: TX audio error: {err}"));
                    ("failed", format!("TX audio error: {err}"))
                } else if sent && !aborted {
                    let now_done = self.clock.now();
                    let mut st = self.state.lock().unwrap();
                    st.mac.on_shared_tx_completed();
                    if dgram_item.frame.is_ack_req() && !dgram_item.frame.dst.broadcast {
                        let dl = now_done + Duration::from_secs_f64(dgram_item.retry_timeout_sec);
                        if dgram_item.is_retry {
                            // Retries ONLY re-arm an existing entry: if a SACK or cancel cleared
                            // it while `transmit()` was in flight, never resurrect a zombie timer!
                            if let Some(pd) = st.pending_ack_dgrams.get_mut(&seq) {
                                pd.deadline = Some(dl);
                            }
                        } else if dgram_item.max_retries > 0
                            && st.recent_ack_req_dgrams.contains_key(&seq)
                        {
                            if st.pending_ack_dgrams.len() >= 16 {
                                if let Some(oldest_k) = st
                                    .pending_ack_dgrams
                                    .iter()
                                    .min_by_key(|(_, v)| v.created_at)
                                    .map(|(&k, _)| k)
                                {
                                    if let Some(evicted) = st.pending_ack_dgrams.remove(&oldest_k) {
                                        st.recent_ack_req_dgrams.remove(&oldest_k);
                                        evicted_ack_evt = Some(DgramAckInfo {
                                            src: evicted.frame.dst.format_call(),
                                            ack_seq: oldest_k,
                                            ok: false,
                                            snr_db: None,
                                            evm_db: None,
                                            rec_gear: None,
                                        });
                                    }
                                }
                            }
                            st.pending_ack_dgrams.insert(
                                seq,
                                PendingAckDgram {
                                    frame: dgram_item.frame.clone(),
                                    gear_id: gear,
                                    carrier_hz: dgram_item.carrier_hz,
                                    retries_left: dgram_item.max_retries,
                                    attempts: 1,
                                    retry_timeout_sec: dgram_item.retry_timeout_sec,
                                    deadline: Some(dl),
                                    created_at: now_done,
                                    ctx_dial_hz: dgram_item.ctx_dial_hz,
                                    ctx_ignore_busy: dgram_item.ctx_ignore_busy,
                                    ctx_narrow: dgram_item.ctx_narrow,
                                },
                            );
                        }
                    }
                    ("sent", String::new())
                } else {
                    (
                        "canceled",
                        if tx_hold_now {
                            "aborted by TX Hold".to_owned()
                        } else if self.stopping.load(Ordering::SeqCst) {
                            "modem stopped".to_owned()
                        } else {
                            "TX aborted".to_owned()
                        },
                    )
                };
                if let Some(ev) = evicted_ack_evt {
                    self.trace(&format!(
                        "[DGRAM] Evicted oldest pending ACK seq={} to {} (16-entry cap)",
                        ev.ack_seq, ev.src
                    ));
                    let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
                    if let Some(f) = cb {
                        f(ev);
                    }
                }
                let held_sec = *held_out.lock().unwrap();
                let dur = self
                    .clock
                    .now()
                    .saturating_duration_since(*t0_out.lock().unwrap())
                    .as_secs_f64();
                let (rec, exp) = {
                    let mut st = self.state.lock().unwrap();
                    if end_state != "sent" {
                        st.pending_ack_dgrams.remove(&seq);
                        st.recent_ack_req_dgrams.remove(&seq);
                    }
                    let rec = st.record_tx_item_locked(
                        end_state,
                        &kind,
                        seq,
                        gear,
                        size,
                        &end_reason,
                        held_sec,
                        Some(dur),
                    );
                    (rec, st.expire_setting())
                };
                self.log_tx_item(&rec, exp);
                self.emit_status();
            } else if !deferred.load(Ordering::SeqCst)
                && !self.state.lock().unwrap().tx_hold
                && !self.stopping.load(Ordering::SeqCst)
            {
                let removed = {
                    let mut st = self.state.lock().unwrap();
                    st.pending_dgrams_tx
                        .iter()
                        .position(|d| d.id == item_id)
                        .map(|pos| {
                            let d = st.pending_dgrams_tx.remove(pos);
                            st.pending_ack_dgrams.remove(&seq);
                            st.recent_ack_req_dgrams.remove(&seq);
                            let held_sec = d
                                .held_since
                                .map(|t| self.clock.now().saturating_duration_since(t).as_secs_f64())
                                .unwrap_or(0.0);
                            let rec = st.record_tx_item_locked(
                                "failed",
                                &kind,
                                seq,
                                gear,
                                size,
                                "TX not allowed (regulatory)",
                                held_sec,
                                None,
                            );
                            (rec, st.expire_setting())
                        })
                };
                if let Some((rec, exp)) = removed {
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                }
            }
            return;
        }

        // 4b. Drain queued or scheduled periodic micro-beacons
        let (beacon_cand, queued_beacon) = if lbt_held {
            (None, false)
        } else {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            if st.in_flight.is_none() && !st.pending_beacons_tx.is_empty() {
                (Some(st.pending_beacons_tx[0].clone()), true)
            } else if st.link_state == LinkState::Idle
                && st.accept_inbound_connects
                && st.in_flight.is_none()
                && st.beacon_cfg.enabled
                && st.beacon_cfg.next_tx_mono.is_some_and(|t| now >= t)
                && !self.backend.is_rx_active()
            {
                let iv = st.beacon_cfg.interval_sec;
                let jitter = st.rng.gen_uniform(0.9, 1.1);
                st.beacon_cfg.next_tx_mono = Some(now + Duration::from_secs_f64(iv * jitter));
                st.beacon_seq = (st.beacon_seq + 1) & 0xFF;
                let bseq = st.beacon_seq;
                let id = st.alloc_item_id();
                let b = PendingBeacon {
                    id,
                    grid: st.beacon_cfg.grid.clone(),
                    pwr_dbm: st.beacon_cfg.pwr_dbm,
                    caps: st.beacon_cfg.caps,
                    seq_num: bseq,
                    narrow_mode: st.beacon_cfg.narrow_mode,
                    carrier_hz: st.beacon_cfg.carrier_hz,
                    held_since: None,
                    ctx_dial_hz: None,
                    ctx_ignore_busy: false,
                    ctx_narrow: st.narrow_only,
                };
                (Some(b), false)
            } else {
                (None, false)
            }
        };
        if let Some(bcn_item) = beacon_cand {
            let bcn_gear = if bcn_item.narrow_mode { GearId::G0 } else { GearId::G1 };
            let item_id = bcn_item.id;
            let bseq = bcn_item.seq_num;

            let started = Arc::new(AtomicBool::new(false));
            let deferred = Arc::new(AtomicBool::new(false));
            let held_out = Arc::new(Mutex::new(0.0_f64));
            let t0_out = Arc::new(Mutex::new(self.clock.now()));

            let s_flag = Arc::clone(&started);
            let d_flag = Arc::clone(&deferred);
            let h_ref = Arc::clone(&held_out);
            let t0_ref = Arc::clone(&t0_out);

            let sent_bcn = self.transmit_beacon(
                &bcn_item,
                Some(|| {
                    let h = self.is_tx_held();
                    self.service_tx_queue(self.clock.now(), h);
                    let mut log_rec = None;
                    {
                        let mut st = self.state.lock().unwrap();
                        if queued_beacon {
                            let Some(pos) = st.pending_beacons_tx.iter().position(|b| b.id == item_id) else {
                                d_flag.store(true, Ordering::SeqCst);
                                return false;
                            };
                            if self.stopping.load(Ordering::SeqCst)
                                || st.tx_hold
                                || h
                                || st.in_flight.is_some()
                            {
                                d_flag.store(true, Ordering::SeqCst);
                                return false;
                            }
                            let removed = st.pending_beacons_tx.remove(pos);
                            let now_bcn = self.clock.now();
                            let held_sec = removed
                                .held_since
                                .map(|t| now_bcn.saturating_duration_since(t).as_secs_f64())
                                .unwrap_or(0.0);
                            *h_ref.lock().unwrap() = held_sec;
                            st.active_tx_item = Some(TxQueueItem {
                                kind: "BEACON".to_owned(),
                                seq: bseq,
                                gear: bcn_gear.as_str().to_owned(),
                                bytes: 0,
                                state: "sending".to_owned(),
                                reason: String::new(),
                                held_sec: round1(held_sec),
                                expires_in_sec: None,
                            });
                            let rec = st.record_tx_item_locked("sending", "BEACON", bseq, bcn_gear, 0, "", held_sec, None);
                            log_rec = Some((rec, st.expire_setting()));
                        } else if self.stopping.load(Ordering::SeqCst)
                            || st.tx_hold
                            || self.backend.is_rx_active()
                            || st.in_flight.is_some()
                        {
                            d_flag.store(true, Ordering::SeqCst);
                            return false;
                        }
                        s_flag.store(true, Ordering::SeqCst);
                        *t0_ref.lock().unwrap() = self.clock.now();
                    }
                    if let Some((rec, exp)) = log_rec {
                        self.log_tx_item(&rec, exp);
                        self.emit_status();
                    }
                    true
                }),
            );
            self.state.lock().unwrap().active_tx_item = None;

            if queued_beacon {
                if started.load(Ordering::SeqCst) {
                    let aborted = self.backend.was_tx_aborted();
                    let tx_err = self.backend.last_tx_error();
                    let tx_hold_now = self.state.lock().unwrap().tx_hold;
                    let (end_state, end_reason): (&str, String) = if let Some(ref err) = tx_err {
                        self.trace(&format!(
                            "[TX] BEACON seq={bseq} FAILED: TX audio error: {err}"
                        ));
                        ("failed", format!("TX audio error: {err}"))
                    } else if sent_bcn && !aborted {
                        ("sent", String::new())
                    } else {
                        (
                            "canceled",
                            if tx_hold_now {
                                "aborted by TX Hold".to_owned()
                            } else if self.stopping.load(Ordering::SeqCst) {
                                "modem stopped".to_owned()
                            } else {
                                "TX aborted".to_owned()
                            },
                        )
                    };
                    let held_sec = *held_out.lock().unwrap();
                    let dur = self
                    .clock
                    .now()
                    .saturating_duration_since(*t0_out.lock().unwrap())
                    .as_secs_f64();
                    let (rec, exp) = {
                        let mut st = self.state.lock().unwrap();
                        let rec = st.record_tx_item_locked(
                            end_state,
                            "BEACON",
                            bseq,
                            bcn_gear,
                            0,
                            &end_reason,
                            held_sec,
                            Some(dur),
                        );
                        (rec, st.expire_setting())
                    };
                    self.log_tx_item(&rec, exp);
                    self.emit_status();
                } else if !deferred.load(Ordering::SeqCst)
                    && !self.state.lock().unwrap().tx_hold
                    && !self.stopping.load(Ordering::SeqCst)
                {
                    let removed = {
                        let mut st = self.state.lock().unwrap();
                        st.pending_beacons_tx
                            .iter()
                            .position(|b| b.id == item_id)
                            .map(|pos| {
                                let b = st.pending_beacons_tx.remove(pos);
                                let held_sec = b
                                    .held_since
                                    .map(|t| self.clock.now().saturating_duration_since(t).as_secs_f64())
                                    .unwrap_or(0.0);
                                let rec = st.record_tx_item_locked(
                                    "failed",
                                    "BEACON",
                                    bseq,
                                    bcn_gear,
                                    0,
                                    "TX not allowed (regulatory)",
                                    held_sec,
                                    None,
                                );
                                (rec, st.expire_setting())
                            })
                    };
                    if let Some((rec, exp)) = removed {
                        self.log_tx_item(&rec, exp);
                        self.emit_status();
                    }
                }
            }
            return;
        }

        // 5. Schedule next reliable DATA / DATA_BURST or retransmit/timeout active in-flight frame.
        // VARA HF / PACTOR LBT semantics: outbound CONNECT obeys full passband BUSY (`lbt_held`),
        // whereas an already-Connected ARQ link (Wide or Narrow) defers only to an incoming Open-HF
        // burst overlapping its session band (`connected_data_held`, #62, #140).
        {
            let connected = self.state.lock().unwrap().link_state == LinkState::Connected;
            let in_flight_held = if connected {
                self.connected_data_held()
            } else {
                lbt_held
            };
            if in_flight_held {
                return;
            }
        }
        struct ScheduledTx {
            wire_bytes: Vec<u8>,
            gear_id: GearId,
            seq: u16,
            rv: u8,
            is_id: bool,
            label: &'static str,
            carrier_hz: f64,
            prev_attempts: u32,
            prev_rv: u8,
            prev_gear_id: GearId,
            prev_nack_ready: bool,
            prev_last_tx_time: Option<MonoTime>,
            prev_retry_timeout_sec: f64,
        }
        let mut watchdog_drop: Option<(String, u32, GearId, Vec<String>)> = None;
        let dial_eot = self.backend.cached_dial_freq_hz();
        let to_tx: Option<ScheduledTx> = {
            let now = self.clock.now();
            let mut st = self.state.lock().unwrap();
            let qsy_active = !st.qsy_state.is_idle();
            let yielding_after_sack = st.sack_yield_until.is_some_and(|t| now < t);
            if !qsy_active && !yielding_after_sack && st.in_flight.is_none() {
                if let Some((frm, g, chosen)) = st.pick_next_data_frame_locked() {
                    st.set_in_flight_locked(frm, g, 0, Vec::new(), false, Some(chosen));
                }
            }
            let mut out = None;
            if !qsy_active {
            if let Some(inf_snapshot) = st.in_flight.clone() {
                let is_data_frame = matches!(
                    inf_snapshot.frame.ftype,
                    FrameType::Data | FrameType::DataBurst
                );
                let blocked = inf_snapshot.blocked_until.is_some_and(|t| now < t)
                    || (yielding_after_sack && is_data_frame);
                let timed_out = inf_snapshot
                    .last_tx_time
                    .is_some_and(|t| {
                        now.saturating_duration_since(t).as_secs_f64()
                            >= inf_snapshot.retry_timeout_sec
                    });
                if !blocked && (inf_snapshot.attempts == 0 || inf_snapshot.nack_ready || timed_out) {
                    let probe_limit = PEER_PROBE_ATTEMPTS.min(st.max_harq_attempts);
                    let probe_failed = inf_snapshot.is_probe && inf_snapshot.attempts >= probe_limit;
                    let is_data_like = matches!(
                        inf_snapshot.frame.ftype,
                        FrameType::Data | FrameType::DataBurst
                    );
                    let above_g1 = st
                        .acm
                        .index_of(GearId::G1)
                        .and_then(|g1i| st.acm.index_of(inf_snapshot.gear_id).map(|ii| ii > g1i))
                        .unwrap_or(false);
                    let attempt_limit = if is_data_like
                        && !inf_snapshot.is_probe
                        && (st.consecutive_link_timeouts > 0 || above_g1)
                        && !inf_snapshot.had_harq_nack
                        && !inf_snapshot.peer_has_rv0
                    {
                        st.max_harq_attempts.min(SILENT_CYCLE_HARQ_ATTEMPTS)
                    } else {
                        st.max_harq_attempts
                    };
                    let mut prev_state_for_defer: Option<(u32, u8, GearId, bool, Option<MonoTime>, f64)> = None;
                    if probe_failed || inf_snapshot.attempts >= attempt_limit {
                        // Before committing a timeout or replacing the in-flight seq, yield once
                        // (bounded by MAX_RX_DRAIN_PER_TICK) if another RX burst arrived mid-tick.
                        if self.backend.has_pending_rx() && st.rx_timeout_defers < MAX_RX_DRAIN_PER_TICK {
                            st.rx_timeout_defers += 1;
                            return;
                        }
                        st.rx_timeout_defers = 0;
                        st.consecutive_link_timeouts += 1;
                        st.peer_sack_hint = 0;
                        let min_gear_id = st.acm.ladder()[st.acm.min_idx].gear_id;
                        // DATA only gives up after a cycle at the survival floor (#4); the final
                        // cycle below jumps straight there, so this costs at most one extra cycle.
                        let at_survival_floor = !is_data_like || inf_snapshot.gear_id == min_gear_id;
                        if probe_failed
                            || (at_survival_floor && st.consecutive_link_timeouts >= st.max_link_timeouts)
                        {
                            let peer_s = st
                                .peer_addr
                                .as_ref()
                                .map(CallsignAddress::format_call)
                                .unwrap_or_else(|| "peer".to_owned());
                            let cycles = st.consecutive_link_timeouts;
                            let last_g = inf_snapshot.gear_id;
                            let old_p = st.end_session_after_eot_locked(now, 0.0, dial_eot);
                            st.last_disconnect_reason = "timeout".to_owned();
                            watchdog_drop = Some((peer_s, cycles, last_g, old_p));
                        } else {
                            let prev_gear = st.acm.current_gear().gear_id;
                            let final_cycle =
                                st.consecutive_link_timeouts >= st.max_link_timeouts.saturating_sub(1);
                            let new_gear = if final_cycle {
                                st.acm.reset_to(min_gear_id);
                                min_gear_id
                            } else {
                                st.acm.update_from_feedback(None, None, None, false, 0)
                            };
                            let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                            log_acm_step_locked(
                                self.logger.as_deref(),
                                &st.acm,
                                if final_cycle { "timeout_reset" } else { "timeout" },
                                prev_gear,
                                new_gear,
                                None,
                                Some(inf_snapshot.gear_id),
                                peer_cs.as_deref(),
                                false,
                                0,
                                None,
                                None,
                                Some(inf_snapshot.seq),
                                dial_eot,
                            );
                            if is_data_like {
                                if !st.rechunk_in_flight_for_current_gear_locked() {
                                    let new_seq = st.alloc_seq();
                                    if let Some(inf) = st.in_flight.as_mut() {
                                        inf.gear_id = new_gear;
                                        inf.rv = 0;
                                        inf.attempts = 0;
                                        inf.nack_ready = false;
                                        inf.peer_has_rv0 = false;
                                        inf.had_harq_nack = false;
                                        inf.frame.seq = new_seq;
                                        // Clear any stale pre-fade reverse-SACK hint bits (5..6) on fallback re-pack.
                                        inf.frame.flags &= !(0x03u8 << 5);
                                        inf.seq = new_seq;
                                        inf.wire_bytes = pack_l2_frame(&inf.frame).unwrap_or_default();
                                    }
                                }
                            } else {
                                let new_seq = st.alloc_seq();
                                let use_g = if final_cycle {
                                    min_gear_id
                                } else {
                                    st.control_gear
                                };
                                if let Some(inf) = st.in_flight.as_mut() {
                                    inf.gear_id = use_g;
                                    inf.rv = 0;
                                    inf.attempts = 0;
                                    inf.nack_ready = false;
                                    inf.peer_has_rv0 = false;
                                    inf.had_harq_nack = false;
                                    inf.frame.seq = new_seq;
                                    inf.seq = new_seq;
                                    inf.wire_bytes = pack_l2_frame(&inf.frame).unwrap_or_default();
                                }
                            }
                        }
                    } else {
                        st.rx_timeout_defers = 0;
                        if let Some(inf) = st.in_flight.as_mut() {
                            prev_state_for_defer = Some((
                                inf.attempts,
                                inf.rv,
                                inf.gear_id,
                                inf.nack_ready,
                                inf.last_tx_time,
                                inf.retry_timeout_sec,
                            ));
                            if inf.nack_ready {
                                inf.nack_ready = false;
                            } else if inf.attempts > 0 && is_data_like {
                                if !inf.peer_has_rv0 {
                                    inf.rv = if inf.rv == 0 { 3 } else { 0 };
                                } else {
                                    inf.rv = if inf.rv >= 2 { 3 } else { inf.rv + 1 };
                                }
                            }
                        }
                    }

                    if watchdog_drop.is_none() {
                        let min_g = st.acm.ladder()[st.acm.min_idx].gear_id;
                        let carrier = st.session_carrier_hz;
                        let is_probe_cur = st.in_flight.as_ref().is_some_and(|i| i.is_probe);
                        let is_connect_cur = st
                            .in_flight
                            .as_ref()
                            .is_some_and(|i| i.frame.ftype == FrameType::Connect);
                        let gear_cur = st
                            .in_flight
                            .as_ref()
                            .map(|i| i.gear_id)
                            .unwrap_or(st.control_gear);
                        let retry_t = st.compute_retry_timeout_locked(
                            is_data_like,
                            is_probe_cur,
                            is_connect_cur,
                            gear_cur,
                        );
                        if let Some(inf) = st.in_flight.as_mut() {
                            let (
                                prev_attempts,
                                prev_rv,
                                prev_gear_id,
                                prev_nack_ready,
                                prev_last_tx_time,
                                prev_retry_timeout_sec,
                            ) = prev_state_for_defer.unwrap_or((
                                inf.attempts,
                                inf.rv,
                                inf.gear_id,
                                inf.nack_ready,
                                inf.last_tx_time,
                                inf.retry_timeout_sec,
                            ));
                            if inf.is_probe && inf.attempts == probe_limit.saturating_sub(1) {
                                inf.gear_id = min_g;
                                inf.rv = 0;
                            }
                            inf.attempts += 1;
                            inf.last_tx_time = Some(now);
                            inf.retry_timeout_sec = retry_t;
                            let is_id = matches!(
                                inf.frame.ftype,
                                FrameType::Connect | FrameType::Disconnect | FrameType::IdFrame
                            );
                            out = Some(ScheduledTx {
                                wire_bytes: inf.wire_bytes.clone(),
                                gear_id: inf.gear_id,
                                seq: inf.seq,
                                rv: inf.rv,
                                is_id,
                                label: ftype_name(inf.frame.ftype),
                                carrier_hz: carrier,
                                prev_attempts,
                                prev_rv,
                                prev_gear_id,
                                prev_nack_ready,
                                prev_last_tx_time,
                                prev_retry_timeout_sec,
                            });
                        }
                    }
                }
            }
            }
            out
        };

        if let Some((peer_s, cycles, last_g, old_p)) = watchdog_drop {
            self.clear_phy_peers(&old_p);
            self.trace(&format!(
                "[WATCHDOG] Peer {peer_s} unresponsive after {cycles} cycles (tried {}) — auto-disconnecting to IDLE",
                last_g.as_str()
            ));
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("peer".to_owned(), json!(peer_s));
                m.insert("cycles".to_owned(), json!(cycles));
                m.insert("last_gear".to_owned(), json!(last_g.as_str()));
                logger.log_event("dead_peer_timeout", m);
            }
            self.emit_state();
            return;
        }

        if let Some(tx) = to_tx {
            let tx_seq = tx.seq;
            let deferred_for_rx = AtomicBool::new(false);
            let sent = self.transmit_wire(
                &tx.wire_bytes,
                tx.gear_id,
                tx.seq,
                tx.rv,
                tx.is_id,
                tx.label,
                tx.carrier_hz,
                None,
                false,
                Some(|| {
                    {
                        let st = self.state.lock().unwrap();
                        if !st.in_flight.as_ref().is_some_and(|i| i.seq == tx_seq) {
                            return false;
                        }
                    }
                    // RX and TX run on one worker loop: if an ACK/SACK arrived in the backend RX
                    // queue (or a session burst started) while sleeping in wait_rx_turnaround_guard,
                    // defer keying so the next loop tick decodes it before retrying.
                    if self.backend.has_pending_rx() || self.session_burst_active() {
                        deferred_for_rx.store(true, Ordering::SeqCst);
                        return false;
                    }
                    true
                }),
            );
            let mut reg_abort_trace: Option<String> = None;
            let mut emit_s = false;
            let mut old_p: Vec<String> = Vec::new();
            {
                let mut st = self.state.lock().unwrap();
                let stopping = self.stopping.load(Ordering::SeqCst);
                let tx_hold = st.tx_hold;
                let max_block_sec =
                    (st.max_link_timeouts as f64 * st.ack_timeout_sec * 2.0).max(15.0);
                if !sent {
                    let is_same = st.in_flight.as_ref().is_some_and(|inf| inf.seq == tx.seq);
                    if is_same {
                        let ftype = st.in_flight.as_ref().unwrap().frame.ftype;
                        if tx_hold || stopping {
                            let inf = st.in_flight.as_mut().unwrap();
                            inf.attempts = tx.prev_attempts;
                            inf.rv = tx.prev_rv;
                            inf.gear_id = tx.prev_gear_id;
                            inf.nack_ready = tx.prev_nack_ready;
                            inf.last_tx_time = tx.prev_last_tx_time;
                            inf.retry_timeout_sec = tx.prev_retry_timeout_sec;
                        } else if deferred_for_rx.load(Ordering::SeqCst) {
                            let now_d = self.clock.now();
                            let max_defer_sec =
                                (st.max_link_timeouts as f64 * st.ack_timeout_sec * 2.0)
                                    .max(st.ack_timeout_sec * 3.0);
                            let since = *st.rx_defer_wait_since.get_or_insert(now_d);
                            let elapsed_d = now_d.saturating_duration_since(since).as_secs_f64();
                            if elapsed_d >= max_defer_sec {
                                let peer_s = st
                                    .peer_addr
                                    .as_ref()
                                    .map(CallsignAddress::format_call)
                                    .unwrap_or_else(|| "peer".to_owned());
                                reg_abort_trace = Some(format!(
                                    "[WATCHDOG] Peer {peer_s} unreachable while RX backlog persisted for {elapsed_d:.1}s — auto-disconnecting to IDLE"
                                ));
                                old_p = st.finish_disconnect_to_idle_locked();
                                st.last_disconnect_reason = "timeout".to_owned();
                                emit_s = true;
                            } else {
                                let inf = st.in_flight.as_mut().unwrap();
                                inf.attempts = tx.prev_attempts;
                                inf.rv = tx.prev_rv;
                                inf.gear_id = tx.prev_gear_id;
                                inf.nack_ready = tx.prev_nack_ready;
                                inf.last_tx_time = tx.prev_last_tx_time;
                                inf.retry_timeout_sec = tx.prev_retry_timeout_sec;
                            }
                        } else if ftype == FrameType::Connect {
                            old_p = st.finish_disconnect_to_idle_locked();
                            emit_s = true;
                        } else {
                            let now_b = self.clock.now();
                            let elapsed_b = {
                                let inf = st.in_flight.as_mut().unwrap();
                                inf.attempts = tx.prev_attempts;
                                inf.rv = tx.prev_rv;
                                inf.gear_id = tx.prev_gear_id;
                                inf.nack_ready = tx.prev_nack_ready;
                                inf.last_tx_time = tx.prev_last_tx_time;
                                inf.retry_timeout_sec = tx.prev_retry_timeout_sec;
                                let since = *inf.blocked_since.get_or_insert(now_b);
                                inf.blocked_until = Some(now_b + Duration::from_millis(500));
                                now_b.saturating_duration_since(since).as_secs_f64()
                            };
                            if elapsed_b >= max_block_sec {
                                let peer_s = st
                                    .peer_addr
                                    .as_ref()
                                    .map(CallsignAddress::format_call)
                                    .unwrap_or_else(|| "peer".to_owned());
                                reg_abort_trace = Some(format!(
                                    "[REGULATORY] Session with {peer_s} aborted: TX remained blocked for {elapsed_b:.1}s"
                                ));
                                old_p = st.finish_disconnect_to_idle_locked();
                                st.last_disconnect_reason = "regulatory_abort".to_owned();
                                emit_s = true;
                            }
                        }
                    }
                } else if let Some(inf) = st.in_flight.as_mut() {
                    if inf.seq == tx.seq {
                        inf.blocked_until = None;
                        inf.blocked_since = None;
                        inf.last_tx_time = Some(self.clock.now());
                        st.rx_defer_wait_since = None;
                    }
                }
            }
            self.clear_phy_peers(&old_p);
            if let Some(m) = reg_abort_trace {
                self.trace(&m);
            }
            if emit_s {
                self.emit_state();
            }
        }
    }

    fn handle_rx_packet(&self, pkt: RxBurstPacket) {
        self.handle_rx_packet_inner(pkt);
        let cb = self.callbacks.lock().unwrap().on_rx_burst_done.clone();
        if let Some(f) = cb {
            f();
        }
    }

    fn handle_rx_packet_inner(&self, pkt: RxBurstPacket) {
        {
            let mut st = self.state.lock().unwrap();
            st.last_rx_burst_mono = Some(self.clock.now());
            st.last_rx_was_hdr_only = false;
        }
        let (rx_peak, rx_rms) = pkt.peak_and_rms();
        let now_sec_phy = self.clock.now().as_secs_f64();
        let mut rx = {
            let mut phy = self.phy.lock().unwrap();
            phy.set_virtual_time_sec(Some(now_sec_phy));
            if pkt.is_baseband {
                let mut r = phy.decode_harq_baseband(
                    &pkt.baseband_iq,
                    pkt.mode_hint,
                    DEFAULT_MAX_CFO_HZ,
                    None,
                    DEFAULT_TURBO_PASSES,
                    pkt.carrier_hz,
                );
                r.carrier_hz = pkt.carrier_hz;
                r
            } else {
                phy.decode_harq_usb_audio(
                    &pkt.audio,
                    pkt.fs_hz,
                    pkt.carrier_hz,
                    pkt.mode_hint,
                    DEFAULT_MAX_CFO_HZ,
                    None,
                    DEFAULT_TURBO_PASSES,
                )
            }
        };

        if !rx.detected || !rx.header_ok || rx.header.is_none() {
            if rx.detected {
                let z = rx.sync.as_ref().map_or(0.0, |s| s.metric_z);
                self.trace(&format!(
                    "[RX] Preamble Z={z:.1} | Hdr=FAIL | CFO={:+.1}Hz SNR={:+.1}dB peak={rx_peak:.3}",
                    rx.total_cfo_hz, rx.est_snr_db
                ));
                if let Some(logger) = &self.logger {
                    let wav_p = if !pkt.is_baseband {
                        logger.maybe_save_failed_wav(&pkt.audio, pkt.fs_hz as u32, false, "hdrfail", "", 0)
                    } else {
                        None
                    };
                    let mut m = JsonMap::new();
                    m.insert("detected".to_owned(), json!(true));
                    m.insert("hdr_ok".to_owned(), json!(false));
                    m.insert("pay_ok".to_owned(), json!(false));
                    m.insert("z".to_owned(), json!(round1(z)));
                    m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                    m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                    m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                    m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
                    m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
                    if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                        m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                    }
                    m.insert("saved_wav".to_owned(), json!(wav_p));
                    logger.log_event("rx", m);
                }
            }
            return;
        }
        let hdr = rx.header.clone().unwrap();

        {
            let mut st = self.state.lock().unwrap();
            st.last_rx_snr_db = Some(rx.est_snr_db);
            st.last_rx_evm_db = Some(rx.evm_db);
            st.last_rx_cfo_hz = rx.total_cfo_hz;
            st.last_delay_spread_ms = rx.delay_spread_ms;
            st.last_doppler_coherence = rx.doppler_coherence;
            st.rx_channel_seq = st.rx_channel_seq.wrapping_add(1);
            st.last_rx_doppler_hz = rx.est_doppler_hz;
            st.last_rx_blanked_frac = rx.blanked_fraction;
            if !rx.ch_h_profile_db.is_empty() {
                st.last_rx_h_profile_db = rx
                    .ch_h_profile_db
                    .iter()
                    .map(|&v| (((v as f64) * 10.0).round() / 10.0) as f32)
                    .collect();
                st.last_rx_h_profile_wide = hdr.gear_id.is_wide();
            }
            if rx.hum_freq_hz > 0.0 {
                st.last_hum_freq_hz = rx.hum_freq_hz;
            }
            if rx.harq_combined && rx.payload_ok {
                st.harq_repairs_rx += 1;
            }
        }

        // Case -1: Compact Narrow Short-SACK (OHF500 Phase B, 1.48 s QPSK / 1.88 s pi/2-BPSK)
        if let Some(ss) = rx.short_sack {
            let mut switched_narrow_trace: Option<String> = None;
            let synth_opt: Option<L2Frame> = {
                let mut st = self.state.lock().unwrap();
                let slot_match = (pkt.carrier_hz - st.session_carrier_hz).abs() <= 150.0;
                // Only a 500 Hz v2 peer can emit a session-bound Short-SACK matching our active
                // session_id and carrier slot. Accept it even if we promoted as wide after a lost
                // CONN_ACK (#110/#134): its arrival proves the session is 500 Hz narrow v2.
                if st.link_state == LinkState::Connected
                    && st.session_id != 0
                    && st.session_id == ss.session_id
                    && slot_match
                {
                    if let Some(peer) = st.peer_addr.clone() {
                        if !st.narrow_only {
                            st.session_forced_narrow = true;
                            st.narrow_only = true;
                            st.peer_narrow_v2 = true;
                            st.acm = st.new_narrow_acm_locked(true);
                            st.rx_channel_tracker.reset();
                            st.last_ml_decision = None;
                            st.control_gear = GearId::N1;
                            switched_narrow_trace = Some(format!(
                                "[L2] Switched session to 500 Hz narrow v2 on matching-session SHORT_SACK (sid=0x{:04x})",
                                st.session_id
                            ));
                        } else if !st.peer_narrow_v2 {
                            st.peer_narrow_v2 = true;
                            st.acm.set_extended_narrow(true);
                            st.last_ml_decision = None;
                        }
                        st.frames_rx += 1;
                        st.consecutive_link_timeouts = 0;
                        st.last_peer_rx_mono = Some(self.clock.now());
                        st.busy_tx_wait_since = None;
                        st.rx_defer_wait_since = None;
                        let mut meta = vec![
                            cbor_kv("ack_seq", CborValue::Integer((ss.ack_seq as i64).into())),
                            cbor_kv("ok", CborValue::Bool(ss.ok)),
                            cbor_kv("next_rv", CborValue::Integer((ss.next_rv as i64).into())),
                            cbor_kv("sub_count", CborValue::Integer((ss.sub_count as i64).into())),
                            cbor_kv(
                                "rec_gear",
                                CborValue::Text(ss.rec_gear.as_str().to_owned()),
                            ),
                        ];
                        if ss.ack_bitmap != 0 {
                            meta.push(cbor_kv(
                                "ack_bitmap",
                                CborValue::Integer((ss.ack_bitmap as i64).into()),
                            ));
                        }
                        if let Some(s) = ss.snr_db {
                            meta.push(cbor_kv("snr", CborValue::Float(round1(s))));
                        }
                        if let Some(e) = ss.evm_db {
                            meta.push(cbor_kv("evm", CborValue::Float(round1(e))));
                        }
                        let mut f =
                            L2Frame::new(FrameType::Sack, peer, st.session_local_addr());
                        f.seq = ss.ack_seq;
                        f.session_id = ss.session_id;
                        f.flags = FrameFlags {
                            narrow: true,
                            ..Default::default()
                        }
                        .to_u8();
                        f.meta = meta;
                        Some(f)
                    } else {
                        None
                    }
                } else {
                    // Overheard third-party Short-SACK: reserve 2.5 s NAV so we don't key over the peer's next over.
                    st.mac.set_nav(
                        self.clock.now(),
                        2.5,
                        format!("SHORT_SACK 0x{:04x}", ss.session_id),
                    );
                    None
                }
            };
            if let Some(m) = switched_narrow_trace {
                self.trace(&m);
            }
            if let Some(synth_sack) = synth_opt {
                self.backend.notify_peer_frame_decoded();
                self.trace(&format!(
                    "[RX] SHORT_SACK{} sid=0x{:04x} ack={} ok={} rv={} rec={} | SNR={:+.1}dB",
                    if ss.robust_bpsk { "(BPSK)" } else { "(QPSK)" },
                    ss.session_id,
                    ss.ack_seq,
                    ss.ok,
                    ss.next_rv,
                    ss.rec_gear.as_str(),
                    rx.est_snr_db
                ));
                if let Some(logger) = &self.logger {
                    let mut m = JsonMap::new();
                    m.insert("detected".to_owned(), json!(true));
                    m.insert("hdr_ok".to_owned(), json!(true));
                    m.insert("pay_ok".to_owned(), json!(true));
                    m.insert("ftype".to_owned(), json!("SHORT_SACK"));
                    m.insert("src".to_owned(), json!(synth_sack.src.format_call()));
                    m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                    m.insert("seq".to_owned(), json!(ss.ack_seq));
                    m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                    m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                    m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                    m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                    insert_rx_channel_fields(&mut m, &rx);
                    m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                    m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                    if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                        m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                    }
                    logger.log_event("rx", m);
                }
                let telem_cb = self.callbacks.lock().unwrap().on_burst_telemetry.clone();
                if let Some(f) = telem_cb {
                    let spot = json!({
                        "src": synth_sack.src.format_call(),
                        "dst": synth_sack.dst.format_call(),
                        "ftype": "SHORT_SACK",
                        "gear": hdr.gear_id.as_str(),
                        "mode": "OHF500",
                        "carrier_hz": round1(pkt.carrier_hz),
                        "cfo_hz": round2(rx.total_cfo_hz),
                        "snr_db": round2(rx.est_snr_db),
                        "evm_db": round2(rx.evm_db),
                        "delay_spread_ms": round3(rx.delay_spread_ms),
                        "coherence": round3(rx.doppler_coherence),
                    });
                    f(rx.clone(), spot);
                }
                self.handle_sack(&synth_sack);
                self.emit_status();
            }
            return;
        }

        // Case 0: L1 Header-Only Micro-Beacon
        if hdr.is_beacon {
            if let Some(binfo) = hdr.beacon.clone() {
                self.state.lock().unwrap().frames_rx += 1;
                let caps_names = beacon_caps_names(binfo.caps);
                let grid_s = if binfo.grid.is_empty() { "-" } else { &binfo.grid };
                self.trace(&format!(
                    "[RX] BEACON {} ({} @{:.0}Hz seq={}) | grid={grid_s} pwr={}dBm caps={caps_names:?} | SNR={:+.1}dB tau={:.2}ms coh={:.2}",
                    hdr.callsign,
                    hdr.gear_id.as_str(),
                    pkt.carrier_hz,
                    binfo.beacon_seq,
                    binfo.pwr_dbm,
                    rx.est_snr_db,
                    rx.delay_spread_ms,
                    rx.doppler_coherence
                ));
                let spot = self.record_heard_and_spot(
                    &hdr.callsign,
                    &rx,
                    &pkt,
                    "BEACON",
                    "BEACON",
                    &binfo.grid,
                    Some(binfo.pwr_dbm),
                    binfo.caps,
                    Some(StreamId::Telemetry as u8),
                    true,
                );
                if let Some(logger) = &self.logger {
                    let mut m = JsonMap::new();
                    m.insert("detected".to_owned(), json!(true));
                    m.insert("hdr_ok".to_owned(), json!(true));
                    m.insert("pay_ok".to_owned(), json!(true));
                    m.insert("ftype".to_owned(), json!("BEACON"));
                    m.insert("src".to_owned(), json!(hdr.callsign));
                    m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                    m.insert("seq".to_owned(), json!(binfo.beacon_seq));
                    m.insert("grid".to_owned(), json!(binfo.grid));
                    m.insert("pwr_dbm".to_owned(), json!(binfo.pwr_dbm));
                    m.insert("caps".to_owned(), json!(binfo.caps));
                    m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                    m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                    m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                    m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                    insert_rx_channel_fields(&mut m, &rx);
                    m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                    m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                    if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                        m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                    }
                    logger.log_event("rx", m);
                }
                let cb = self.callbacks.lock().unwrap().on_beacon_rx.clone();
                if let Some(f) = cb {
                    f(BeaconRxInfo {
                        spot,
                        beacon_seq: binfo.beacon_seq,
                        caps_names,
                    });
                }
                self.emit_status();
                return;
            }
        }

        // Case A: Header OK, outer Payload CRC-32 FAILED
        if !rx.payload_ok {
            if !rx.raw_decoded_bytes.is_empty() {
                if let Some(partial) = unpack_partial_data_burst(&rx.raw_decoded_bytes) {
                    let p_hdr = partial.header_frame;
                    let p_bm = partial.ack_bitmap;
                    let p_sc = partial.sub_count;
                    let p_valid = partial.valid_subframes;
                    // Break-even IR-HARQ gate: only discard the soft LLR buffer for partial-burst
                    // selective RV0 retransmission when >= 50% of subframes passed (making RV0
                    // selective retry strictly cheaper than a 50%-length RV1 IR-HARQ repair) or
                    // when soft combining has already run through RV2+.
                    let salvage_worthwhile = p_valid.len() * 2 >= p_sc || rx.rv >= 2;
                    if p_bm != 0 && p_sc > 0 && p_hdr.seq == hdr.seq_num && salvage_worthwhile {
                        let mut delivered_p = Vec::new();
                        let mut salvaged_ok = false;
                        let mut reply_slot_p = USB_CARRIER_HZ as f64;
                        let mut sess_id_p = 0u16;
                        {
                            let mut st = self.state.lock().unwrap();
                            let p_to_us = st.is_addressed_to_us(&p_hdr.dst);
                            let sess_ok_p = st.session_id == 0 || p_hdr.session_id == st.session_id;
                            if p_to_us
                                && st.link_state == LinkState::Connected
                                && st.peer_addr.as_ref() == Some(&p_hdr.src)
                                && sess_ok_p
                            {
                                salvaged_ok = true;
                                if !hdr.callsign.is_empty()
                                    && !hdr.callsign.eq_ignore_ascii_case(&p_hdr.src.format_call())
                                {
                                    st.peer_l1_callsign = Some(hdr.callsign.clone());
                                }
                                st.frames_rx += 1;
                                st.consecutive_link_timeouts = 0;
                                st.last_peer_rx_mono = Some(self.clock.now());
                                st.busy_tx_wait_since = None;
                                st.rx_defer_wait_since = None;
                                reply_slot_p = st.session_carrier_hz;
                                sess_id_p = st.session_id;
                                for (sub_i, sf) in &p_valid {
                                    delivered_p.extend(st.deliver_stream_subframe_locked(
                                        p_hdr.seq,
                                        *sub_i as i16,
                                        sf.stream_id,
                                        sf.stream_offset as u64,
                                        &sf.payload,
                                        sf.comp_alg(),
                                        sf.is_fin(),
                                        sf.is_urgent(),
                                        sf.tx_epoch(),
                                    ));
                                }
                            }
                        }
                        self.flush_deferred_traces();
                        if salvaged_ok {
                            self.backend.notify_peer_frame_decoded();
                            self.phy
                                .lock()
                                .unwrap()
                                .clear_harq_entry(&hdr.callsign, hdr.seq_num);
                            let all_ok = p_valid.len() == p_sc;
                            self.record_heard_and_spot(
                                &p_hdr.src.format_call(),
                                &rx,
                                &pkt,
                                "DATA_BURST",
                                &p_hdr.dst.format_call(),
                                "",
                                None,
                                0,
                                Some(p_hdr.stream_id),
                                true,
                            );
                            self.trace(&format!(
                                "[RX] DATA_BURST PARTIAL {}->{} ({} seq={}) salvaged {}/{} (bitmap=0x{:04x}) -> selective SACK",
                                p_hdr.src.format_call(),
                                p_hdr.dst.format_call(),
                                hdr.gear_id.as_str(),
                                p_hdr.seq,
                                p_valid.len(),
                                p_sc,
                                p_bm
                            ));
                            if let Some(logger) = &self.logger {
                                let mut m = JsonMap::new();
                                m.insert("detected".to_owned(), json!(true));
                                m.insert("hdr_ok".to_owned(), json!(true));
                                m.insert("pay_ok".to_owned(), json!(all_ok));
                                m.insert("ftype".to_owned(), json!("DATA_BURST_PARTIAL"));
                                m.insert("src".to_owned(), json!(p_hdr.src.format_call()));
                                m.insert("dst".to_owned(), json!(p_hdr.dst.format_call()));
                                m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                                m.insert("seq".to_owned(), json!(p_hdr.seq));
                                m.insert("rv".to_owned(), json!(rx.rv));
                                m.insert("salvaged".to_owned(), json!(p_valid.len()));
                                m.insert("sub_count".to_owned(), json!(p_sc));
                                m.insert("ack_bitmap".to_owned(), json!(p_bm));
                                m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                                m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                                m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                                m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                                insert_rx_channel_fields(&mut m, &rx);
                                m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                                m.insert("sro_ppm".to_owned(), json!(round1(rx.sro_ppm)));
                                m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                                m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
                                m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
                                if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                                    m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                                }
                                logger.log_event("rx", m);
                            }
                            self.send_sack(
                                p_hdr.src,
                                p_hdr.seq,
                                all_ok,
                                0,
                                &rx,
                                None,
                                reply_slot_p,
                                sess_id_p,
                                Some(p_bm),
                                p_sc as u8,
                                false,
                                true,
                            );
                            let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
                            if let Some(f) = cb {
                                for (sid, off, chunk, fin) in delivered_p {
                                    f(sid, off, chunk, fin);
                                }
                            }
                            self.emit_status();
                            return;
                        }
                    }
                }
            }

            self.record_heard_and_spot(&hdr.callsign, &rx, &pkt, "HDR_ONLY", "", "", None, 0, None, false);
            {
                let now_nav = self.clock.now();
                let mut st = self.state.lock().unwrap();
                let connect_capable = rx.rv == 0
                    && matches!(
                        hdr.gear_id,
                        GearId::G0 | GearId::G1 | GearId::N0 | GearId::N1
                    );
                st.last_rx_was_hdr_only = connect_capable
                    && !hdr.callsign.is_empty()
                    && !st.is_local_l1_call(&hdr.callsign);
                let from_our_peer = st.is_peer_l1_call(&hdr.callsign);
                if let Some((dur, src_lbl)) =
                    nav_reservation_for_overheard(None, &hdr, false, false, from_our_peer)
                {
                    st.mac.set_nav(now_nav, dur, src_lbl);
                }
            }
            let (peer_opt, reply_slot, sess_id, already_acked) = {
                let mut st = self.state.lock().unwrap();
                let is_peer =
                    st.link_state == LinkState::Connected && st.is_peer_l1_call(&hdr.callsign);
                let p = if is_peer { st.peer_addr.clone() } else { None };
                let dup_ack = if is_peer && st.last_data_ack_seq == Some(hdr.seq_num) {
                    // Peer resent RV2/RV3 of a burst we ALREADY completely decoded (our earlier
                    // positive SACK was lost, and our HARQ entry for this seq was already cleared):
                    // re-send the positive ACK robustly instead of trapping the peer in a NACK loop.
                    let cached = st
                        .last_sent_sack
                        .as_ref()
                        .filter(|ls| ls.ack_seq == hdr.seq_num && ls.ok)
                        .map(|ls| (ls.ack_bitmap, ls.sub_count))
                        .unwrap_or((None, 0));
                    if st.last_sent_sack.as_ref().is_some_and(|ls| ls.gear_id != GearId::G0) {
                        st.sack_upgrade_blocked_at = Some(self.clock.now());
                    }
                    if st
                        .last_sent_sack
                        .as_ref()
                        .is_some_and(|ls| matches!(ls.gear_id, GearId::G2 | GearId::N2 | GearId::N3))
                        && st.acm.snr_ewma_db.is_none()
                    {
                        let cg = st.control_gear;
                        st.acm.set_gear(cg);
                    }
                    Some(cached)
                } else {
                    None
                };
                (p, st.session_carrier_hz, st.session_id, dup_ack)
            };
            if already_acked.is_some() {
                self.phy
                    .lock()
                    .unwrap()
                    .clear_harq_entry(&hdr.callsign, hdr.seq_num);
                self.trace(&format!(
                    "[RX] Hdr=OK ({} {} seq={} rv={}) | already decoded -> re-ACK (force_robust) | SNR={:+.1}dB EVM={:.1}dB CFO={:+.1}Hz peak={rx_peak:.3}",
                    hdr.callsign,
                    hdr.gear_id.as_str(),
                    hdr.seq_num,
                    rx.rv,
                    rx.est_snr_db,
                    rx.evm_db,
                    rx.total_cfo_hz
                ));
            } else {
                self.trace(&format!(
                    "[RX] Hdr=OK ({} {} seq={} rv={}) | Pay=CRC_FAIL -> NACK next_rv={} | SNR={:+.1}dB EVM={:.1}dB CFO={:+.1}Hz peak={rx_peak:.3}",
                    hdr.callsign,
                    hdr.gear_id.as_str(),
                    hdr.seq_num,
                    rx.rv,
                    rx.next_rv_needed,
                    rx.est_snr_db,
                    rx.evm_db,
                    rx.total_cfo_hz
                ));
            }
            if let Some(logger) = &self.logger {
                let wav_p = if !pkt.is_baseband {
                    logger.maybe_save_failed_wav(
                        &pkt.audio,
                        pkt.fs_hz as u32,
                        false,
                        &format!("crcfail_rv{}", rx.rv),
                        hdr.gear_id.as_str(),
                        hdr.seq_num,
                    )
                } else {
                    None
                };
                let mut m = JsonMap::new();
                m.insert("detected".to_owned(), json!(true));
                m.insert("hdr_ok".to_owned(), json!(true));
                m.insert("pay_ok".to_owned(), json!(false));
                m.insert("src".to_owned(), json!(hdr.callsign));
                m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
                m.insert("seq".to_owned(), json!(hdr.seq_num));
                m.insert("rv".to_owned(), json!(rx.rv));
                m.insert("harq_rvs".to_owned(), json!(rx.harq_rv_count));
                m.insert("next_rv".to_owned(), json!(rx.next_rv_needed));
                m.insert("payload_bytes".to_owned(), json!(hdr.payload_len));
                m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
                m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
                m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
                m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
                insert_rx_channel_fields(&mut m, &rx);
                m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
                m.insert("sro_ppm".to_owned(), json!(round1(rx.sro_ppm)));
                m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
                m.insert("hum_hz".to_owned(), json!(round2(rx.hum_freq_hz)));
                m.insert("hum_gain_db".to_owned(), json!(round2(rx.hum_gain_db)));
                m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
                m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
                if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                    m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
                }
                m.insert("saved_wav".to_owned(), json!(wav_p));
                logger.log_event("rx", m);
            }
            if let Some(peer) = peer_opt {
                if let Some((cached_bm, cached_subs)) = already_acked {
                    self.send_sack(
                        peer,
                        hdr.seq_num,
                        true,
                        0,
                        &rx,
                        None,
                        reply_slot,
                        sess_id,
                        cached_bm,
                        cached_subs,
                        true,
                        false,
                    );
                } else {
                    self.send_sack(
                        peer,
                        hdr.seq_num,
                        false,
                        rx.next_rv_needed,
                        &rx,
                        None,
                        reply_slot,
                        sess_id,
                        Some(0),
                        0,
                        false,
                        true,
                    );
                }
            }
            return;
        }

        // Case B: Payload CRC-32 PASSED -> unpack L2Frame
        let Ok(frame) = unpack_l2_frame(&rx.payload) else {
            return;
        };
        let hum_s = if rx.hum_freq_hz > 0.0 {
            format!(" Hum={:.0}Hz", rx.hum_freq_hz)
        } else {
            String::new()
        };
        let comb_s = if rx.harq_combined {
            format!(" HARQ({}RVs)", rx.harq_rv_count)
        } else {
            String::new()
        };
        self.trace(&format!(
            "[RX] {} {}->{} ({} @{:.0}Hz seq={} rv={}{comb_s}) | SNR={:+.1}dB EVM={:.1}dB tau={:.2}ms CFO={:+.1}Hz peak={rx_peak:.3}{hum_s}",
            ftype_name(frame.ftype),
            frame.src.format_call(),
            frame.dst.format_call(),
            hdr.gear_id.as_str(),
            pkt.carrier_hz,
            frame.seq,
            rx.rv,
            rx.est_snr_db,
            rx.evm_db,
            rx.delay_spread_ms,
            rx.total_cfo_hz
        ));
        if let Some(logger) = &self.logger {
            let mut m = JsonMap::new();
            m.insert("detected".to_owned(), json!(true));
            m.insert("hdr_ok".to_owned(), json!(true));
            m.insert("pay_ok".to_owned(), json!(true));
            m.insert("ftype".to_owned(), json!(ftype_name(frame.ftype)));
            m.insert("src".to_owned(), json!(frame.src.format_call()));
            m.insert("dst".to_owned(), json!(frame.dst.format_call()));
            m.insert("stream_id".to_owned(), json!(frame.stream_id));
            m.insert("gear".to_owned(), json!(hdr.gear_id.as_str()));
            m.insert("carrier_hz".to_owned(), json!(round1(pkt.carrier_hz)));
            m.insert("seq".to_owned(), json!(frame.seq));
            m.insert("rv".to_owned(), json!(rx.rv));
            m.insert("harq_rvs".to_owned(), json!(rx.harq_rv_count));
            m.insert("payload_bytes".to_owned(), json!(rx.payload.len()));
            m.insert("snr_db".to_owned(), json!(round2(rx.est_snr_db)));
            m.insert("evm_db".to_owned(), json!(round2(rx.evm_db)));
            m.insert("delay_spread_ms".to_owned(), json!(round3(rx.delay_spread_ms)));
            m.insert("coherence".to_owned(), json!(round3(rx.doppler_coherence)));
            insert_rx_channel_fields(&mut m, &rx);
            m.insert("cfo_hz".to_owned(), json!(round2(rx.total_cfo_hz)));
            m.insert("sro_ppm".to_owned(), json!(round1(rx.sro_ppm)));
            m.insert("hum_hz".to_owned(), json!(round2(rx.hum_freq_hz)));
            m.insert("hum_gain_db".to_owned(), json!(round2(rx.hum_gain_db)));
            m.insert("rx_peak".to_owned(), json!(round4(rx_peak)));
            m.insert("rx_rms".to_owned(), json!(round4(rx_rms)));
            if let Some(d) = self.backend.cached_dial_freq_hz().filter(|&f| f > 0.0) {
                m.insert("dial_freq_hz".to_owned(), json!(d.round() as i64));
            }
            logger.log_event("rx", m);
        }

        // Extract optional telemetry grid/power for Heard List + unified SPOT_RX
        let mut tx_grid = String::new();
        let mut tx_pwr_dbm: Option<u8> = None;
        if frame.ftype == FrameType::Dgram
            && frame.stream_id == StreamId::Telemetry as u8
            && !frame.payload.is_empty()
        {
            if let Ok(CborValue::Map(entries)) = cbor_loads(&frame.payload) {
                for (k, v) in &entries {
                    if let Some(ks) = cbor_as_str(k) {
                        if ks == "grid" {
                            if let Some(gs) = cbor_as_str(v) {
                                tx_grid = gs.trim().to_owned();
                            }
                        } else if ks == "pwr_dbm" {
                            if let Some(p) = cbor_as_i64(v) {
                                tx_pwr_dbm = Some(p.clamp(0, 63) as u8);
                            }
                        }
                    }
                }
            }
        }

        rx.carrier_hz = pkt.carrier_hz;
        let spot = self.record_heard_and_spot(
            &frame.src.format_call(),
            &rx,
            &pkt,
            ftype_name(frame.ftype),
            &frame.dst.format_call(),
            &tx_grid,
            tx_pwr_dbm,
            0,
            Some(frame.stream_id),
            true,
        );

        let (addressed_to_us, monitor_dgrams) = {
            let now_nav = self.clock.now();
            let mut st = self.state.lock().unwrap();
            let to_us = st.is_addressed_to_us(&frame.dst);
            let from_our_peer = st
                .peer_addr
                .as_ref()
                .is_some_and(|p| p.format_call().eq_ignore_ascii_case(&frame.src.format_call()));
            if from_our_peer
                && to_us
                && matches!(st.link_state, LinkState::Connecting | LinkState::Connected)
                && frame.ftype != FrameType::Dgram
                && (st.session_id == 0 || frame.session_id == st.session_id)
                && !hdr.callsign.is_empty()
                && !hdr.callsign.eq_ignore_ascii_case(&frame.src.format_call())
            {
                st.peer_l1_callsign = Some(hdr.callsign.clone());
            }
            if let Some((dur, src_lbl)) = nav_reservation_for_overheard(
                Some(frame.ftype),
                &hdr,
                frame.is_ack_req(),
                to_us,
                from_our_peer,
            ) {
                st.mac.set_nav(now_nav, dur, src_lbl);
            }
            (to_us, st.monitor_dgrams)
        };

        // Connectionless DGRAM
        if frame.ftype == FrameType::Dgram {
            if !addressed_to_us && !frame.dst.broadcast && !monitor_dgrams {
                return;
            }
            let now_mono = self.clock.now();
            let dedup_key = (frame.src.format_call(), frame.seq);
            let (is_dup, should_ack, force_n) = {
                let mut st = self.state.lock().unwrap();
                st.frames_rx += 1;
                let prev_ts = st.rx_dgram_dedup.get(&dedup_key).copied();
                let is_dup = prev_ts
                    .is_some_and(|t| now_mono.saturating_duration_since(t).as_secs_f64() <= st.dgram_dedup_ttl_sec);
                st.rx_dgram_dedup.insert(dedup_key, now_mono);
                if st.rx_dgram_dedup.len() > 256 {
                    let ttl = st.dgram_dedup_ttl_sec;
                    st.rx_dgram_dedup
                        .retain(|_, ts| now_mono.saturating_duration_since(*ts).as_secs_f64() <= ttl);
                    while st.rx_dgram_dedup.len() > 256 {
                        if let Some(oldest_k) = st
                            .rx_dgram_dedup
                            .iter()
                            .min_by_key(|(_, &ts)| ts)
                            .map(|(k, _)| k.clone())
                        {
                            st.rx_dgram_dedup.remove(&oldest_k);
                        } else {
                            break;
                        }
                    }
                }

                let want_ack = frame.is_ack_req()
                    && !st.tx_hold
                    && st.accept_inbound_connects
                    && (addressed_to_us || (frame.dst.broadcast && st.auto_ack_anycast_dgrams));
                let mut fn_flag = hdr.narrow_mode || st.narrow_only || st.narrow_locked;
                if want_ack {
                    st.last_interrogation_mono = Some(now_mono);
                    if st.unattended {
                        let dial_hz = self.backend.get_dial_freq_hz();
                        if (!self.backend.has_live_cat_freq() && st.profile.rules.unattended_requires_cat)
                            || dial_hz.is_none_or(|d| {
                                !in_profile_acds_wide(&st.profile, d, pkt.carrier_hz, GearId::G2)
                            })
                        {
                            fn_flag = true;
                        }
                    }
                }
                (is_dup, want_ack, fn_flag)
            };

            if should_ack {
                // On a duplicate ACK_REQ DGRAM, the sender retried because our previous SACK was
                // not heard: set `force_robust = is_dup` so the re-SACK steps down to G0 / G1.
                self.send_sack(
                    frame.src.clone(),
                    frame.seq,
                    true,
                    0,
                    &rx,
                    Some(force_n),
                    pkt.carrier_hz,
                    0,
                    None,
                    0,
                    is_dup,
                    false,
                );
            }

            if !is_dup {
                let src_fmt = frame.src.format_call();
                let dst_fmt = frame.dst.format_call();
                let rf_freq_hz = spot.get("rf_freq_hz").and_then(|v| v.as_f64());

                // 1. FLAMP-style Multicast Bulletin (`StreamId::Bulletin = 13`)
                if frame.stream_id == StreamId::Bulletin as u8 {
                    if let Ok(op) = unpack_bulletin_op(&frame.payload) {
                        let is_fill_req = matches!(op, BulletinOp::FillReq { .. });
                        let b_ev = {
                            let mut st = self.state.lock().unwrap();
                            if is_fill_req
                                && !src_fmt.eq_ignore_ascii_case(&st.local_addr.format_call())
                            {
                                st.mac.set_nav(now_mono, 1.5, format!("{src_fmt} FILL_REQ"));
                            }
                            st.bulletins.on_rx_op(
                                &src_fmt,
                                &dst_fmt,
                                op,
                                Some(round2(rx.est_snr_db) as f32),
                                now_mono,
                            )
                        };
                        if let Some(ev) = b_ev {
                            if let Some(cb) = self.callbacks.lock().unwrap().on_bulletin_rx.clone() {
                                cb(ev);
                            }
                        }
                    }
                }
                // 2. Attended-Only 1-Hop Skip-Zone Relay (`StreamId::Relay = 14`)
                else if frame.stream_id == StreamId::Relay as u8 {
                    if let Ok(env) = unpack_relay_envelope(&frame.payload) {
                        let deliver_tg = {
                            let mut st = self.state.lock().unwrap();
                            // Relay suppression: another bridge station already relayed this frame!
                            st.pending_auto_relays.retain(|r| {
                                !(r.msg.orig.eq_ignore_ascii_case(&env.orig)
                                    && r.msg.seq == env.seq
                                    && r.msg.group.eq_ignore_ascii_case(&dst_fmt))
                            });
                            if st.rx_relay_dedup.len() > 256 {
                                st.rx_relay_dedup.retain(|_, ts| {
                                    now_mono.saturating_duration_since(*ts).as_secs_f64()
                                        <= RELAY_DEDUP_TTL_SEC
                                });
                            }
                            let key = (env.orig.clone(), env.seq, dst_fmt.clone());
                            let already_seen = st.rx_relay_dedup.get(&key).is_some_and(|t| {
                                now_mono.saturating_duration_since(*t).as_secs_f64()
                                    <= RELAY_DEDUP_TTL_SEC
                            });
                            st.rx_relay_dedup.insert(key, now_mono);
                            let from_us = env.orig.eq_ignore_ascii_case(&st.local_addr.format_call());
                            let want_group = dst_fmt.starts_with('#')
                                && (st.joined_talkgroups.contains(&dst_fmt) || st.monitor_dgrams);
                            if !already_seen && !from_us && want_group {
                                Some(TalkgroupRxEvent {
                                    group: dst_fmt.clone(),
                                    orig: env.orig.clone(),
                                    via: Some(src_fmt.clone()),
                                    hop: env.hop,
                                    seq: env.seq,
                                    gear: hdr.gear_id,
                                    snr_db: round2(rx.est_snr_db),
                                    carrier_hz: round1(pkt.carrier_hz),
                                    rf_freq_hz,
                                    text: String::from_utf8_lossy(&env.payload).into_owned(),
                                })
                            } else {
                                None
                            }
                        };
                        if let Some(tg_ev) = deliver_tg {
                            if let Some(cb) = self.callbacks.lock().unwrap().on_talkgroup_rx.clone() {
                                cb(tg_ev);
                            }
                        }
                    }
                }
                // 3. Direct `#TALKGROUP` Roundtable Chat (`StreamId::Chat` to `#GROUP`)
                else if frame.stream_id == StreamId::Chat as u8 && dst_fmt.starts_with('#') {
                    let deliver_tg = {
                        let mut st = self.state.lock().unwrap();
                        if st.rx_relay_dedup.len() > 256 {
                            st.rx_relay_dedup.retain(|_, ts| {
                                now_mono.saturating_duration_since(*ts).as_secs_f64()
                                    <= RELAY_DEDUP_TTL_SEC
                            });
                        }
                        let key = (src_fmt.clone(), frame.seq, dst_fmt.clone());
                        let already_seen = st.rx_relay_dedup.get(&key).is_some_and(|t| {
                            now_mono.saturating_duration_since(*t).as_secs_f64()
                                <= RELAY_DEDUP_TTL_SEC
                        });
                        st.rx_relay_dedup.insert(key, now_mono);
                        let from_us = src_fmt.eq_ignore_ascii_case(&st.local_addr.format_call());
                        let is_joined = st.joined_talkgroups.contains(&dst_fmt);

                        if !from_us && !already_seen {
                            let rel_msg = LastRelayableMsg {
                                group: dst_fmt.clone(),
                                orig: src_fmt.clone(),
                                seq: frame.seq,
                                stream_id: frame.stream_id,
                                payload: frame.payload.clone(),
                                gear_id: hdr.gear_id,
                                carrier_hz: pkt.carrier_hz,
                            };
                            st.last_relayable_msg = Some(rel_msg.clone());
                            // Queue attended-only 1-hop auto-relay with randomized backoff for suppression
                            if !st.unattended
                                && st.relay_enabled
                                && !st.tx_hold
                                && st.accept_inbound_connects
                                && is_joined
                            {
                                let delay = st.rng.gen_uniform(
                                    RELAY_BACKOFF_MIN_SEC,
                                    RELAY_BACKOFF_MIN_SEC + RELAY_BACKOFF_SPAN_SEC,
                                );
                                if st.pending_auto_relays.len() >= MAX_PENDING_AUTO_RELAYS {
                                    st.pending_auto_relays.remove(0);
                                }
                                st.pending_auto_relays.push(PendingAutoRelay {
                                    msg: rel_msg,
                                    ready_at: now_mono + Duration::from_secs_f64(delay),
                                });
                            }
                        }

                        if !already_seen && (is_joined || st.monitor_dgrams) {
                            Some(TalkgroupRxEvent {
                                group: dst_fmt.clone(),
                                orig: src_fmt.clone(),
                                via: None,
                                hop: 0,
                                seq: frame.seq,
                                gear: hdr.gear_id,
                                snr_db: round2(rx.est_snr_db),
                                carrier_hz: round1(pkt.carrier_hz),
                                rf_freq_hz,
                                text: String::from_utf8_lossy(&frame.payload).into_owned(),
                            })
                        } else {
                            None
                        }
                    };
                    if let Some(tg_ev) = deliver_tg {
                        if let Some(cb) = self.callbacks.lock().unwrap().on_talkgroup_rx.clone() {
                            cb(tg_ev);
                        }
                    }
                }

                let (dgram_cb, meta_cb) = {
                    let cbs = self.callbacks.lock().unwrap();
                    (cbs.on_dgram_rx.clone(), cbs.on_dgram_rx_meta.clone())
                };
                if let Some(f) = dgram_cb {
                    f(frame.src.clone(), frame.stream_id, frame.payload.clone(), rx.est_snr_db);
                }
                if let Some(f) = meta_cb {
                    f(DgramRxMeta {
                        src: src_fmt,
                        dst: dst_fmt,
                        addressed_to_us,
                        broadcast: frame.dst.broadcast,
                        stream_id: frame.stream_id,
                        seq: frame.seq,
                        gear: hdr.gear_id,
                        rv: rx.rv,
                        harq_combined: rx.harq_combined,
                        ack_req: frame.is_ack_req(),
                        snr_db: round2(rx.est_snr_db),
                        evm_db: round2(rx.evm_db),
                        cfo_hz: round2(rx.total_cfo_hz),
                        carrier_hz: round1(pkt.carrier_hz),
                        rf_freq_hz,
                        delay_spread_ms: round3(rx.delay_spread_ms),
                        coherence: round3(rx.doppler_coherence),
                        ts_utc: spot
                            .get("ts_utc")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned(),
                        payload: frame.payload.clone(),
                    });
                }
            }
            self.emit_status();
            return;
        }

        if !addressed_to_us && !frame.dst.broadcast {
            return;
        }

        let is_from_peer = {
            let mut st = self.state.lock().unwrap();
            st.frames_rx += 1;
            let sess_matches = st.session_id == 0 || frame.session_id == st.session_id;
            let from_peer = st.peer_addr.as_ref() == Some(&frame.src)
                && (frame.ftype == FrameType::Connect || sess_matches);
            if from_peer {
                st.consecutive_link_timeouts = 0;
                st.last_peer_rx_mono = Some(self.clock.now());
                st.busy_tx_wait_since = None;
                st.rx_defer_wait_since = None;
                if rx.est_snr_db.is_finite() {
                    let heard_narrow = rx.header.as_ref().is_some_and(|h| h.narrow_mode);
                    let wide_snr = if heard_narrow {
                        rx.est_snr_db - NARROW_SNR_OFFSET_DB
                    } else {
                        rx.est_snr_db
                    };
                    st.last_peer_rx_wide_snr_db = Some(wide_snr);
                    st.last_peer_rx_coh = rx.doppler_coherence;
                    st.last_peer_rx_tau_ms = rx.delay_spread_ms;
                }
            }
            from_peer
        };
        if is_from_peer {
            self.backend.notify_peer_frame_decoded();
            if is_qsy_commit_evidence(frame.ftype) {
                self.maybe_commit_qsy_from_peer_frame();
            }
        }

        match frame.ftype {
            FrameType::IdFrame => {
                self.emit_status();
            }
            FrameType::Connect => {
                if !addressed_to_us {
                    return;
                }
                self.handle_connect(&frame, &hdr, &rx, &pkt);
            }
            FrameType::ConnBusy => {
                if !addressed_to_us {
                    return;
                }
                self.handle_conn_busy(&frame);
            }
            FrameType::ConnAck => {
                if !addressed_to_us {
                    return;
                }
                self.handle_conn_ack(&frame);
            }
            FrameType::Disconnect => {
                if !addressed_to_us {
                    return;
                }
                self.handle_disconnect(&frame);
            }
            FrameType::StreamResume => {
                if !addressed_to_us {
                    return;
                }
                self.handle_stream_resume(&frame, &rx);
            }
            FrameType::Sack => {
                if !addressed_to_us {
                    return;
                }
                self.maybe_reemit_narrow_conn_ack_on_wide_rx(&frame, &rx);
                self.handle_sack(&frame);
                if frame.session_id != 0 {
                    let stale_msg = {
                        let mut st = self.state.lock().unwrap();
                        Self::maybe_reply_stale_disconnect_locked(
                            &mut st,
                            self.clock.now(),
                            &frame,
                            &rx,
                            &pkt,
                            self.backend.cached_dial_freq_hz(),
                        )
                    };
                    if let Some(m) = stale_msg {
                        self.trace(&m);
                    }
                }
            }
            FrameType::Data => {
                if !addressed_to_us {
                    return;
                }
                self.handle_data(&frame, &rx, &pkt);
            }
            FrameType::DataBurst => {
                if !addressed_to_us {
                    return;
                }
                self.handle_data_burst(&frame, &rx, &pkt);
            }
            FrameType::QsyReq => {
                if !addressed_to_us {
                    return;
                }
                self.handle_qsy_req(&frame);
            }
            FrameType::QsyAck => {
                if !addressed_to_us {
                    return;
                }
                self.handle_qsy_ack(&frame);
            }
            FrameType::Dgram => {}
        }
    }

    fn rollback_qsy_to_old_freq(&self, now: MonoTime, reason: &str) {
        let info = {
            let mut st = self.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Probing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.pending_control_tx.retain(|c| {
                        !matches!(c.frame.ftype, FrameType::QsyReq | FrameType::QsyAck)
                    });
                    st.apply_qsy_narrow_locked(old_narrow);
                    st.qsy_state = QsyState::Idle;
                    // Refresh liveness timestamp so a QSY fallback never trips dead-peer timeout.
                    st.last_peer_rx_mono = Some(now);
                    st.consecutive_link_timeouts = 0;
                    Some((
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        advisory,
                    ))
                }
                _ => None,
            }
        };
        let Some((qid, peer, old_hz, target_hz, target_narrow, fallback_sec, advisory)) = info
        else {
            return;
        };
        let (ok, detail) = self.backend.set_dial_freq_hz(old_hz);
        self.check_busy_context();
        self.trace(&format!(
            "[QSY] ROLLBACK qid={qid}: {:.4} -> {:.4} MHz ({reason}; cat_ok={ok}, {detail})",
            target_hz / 1e6,
            old_hz / 1e6
        ));
        self.emit_qsy(QsyPhaseEvent::new(
            "rolled_back",
            qid,
            peer,
            old_hz,
            target_hz,
            target_narrow,
            fallback_sec,
            false,
            advisory,
            Some(reason.to_owned()),
        ));
        self.emit_status();
    }

    /// Report (and, if the rig had already retuned, undo) a QSY that a session reset interrupted.
    fn finish_aborted_qsy(&self, prev: QsyState) {
        let (Some(qid), Some(old_hz), Some(target_hz)) =
            (prev.qid(), prev.old_freq_hz(), prev.target_freq_hz())
        else {
            return;
        };
        let (peer, narrow, fallback_sec) = match &prev {
            QsyState::Proposing { peer, target_narrow, fallback_sec, .. }
            | QsyState::AwaitingApproval { peer, target_narrow, fallback_sec, .. }
            | QsyState::TuningAfterAccept { peer, target_narrow, fallback_sec, .. }
            | QsyState::Probing { peer, target_narrow, fallback_sec, .. } => {
                (peer.clone(), *target_narrow, *fallback_sec)
            }
            QsyState::Idle => return,
        };
        let phase = if prev.is_probing() {
            // The rig is on the target: put it back where the operator left it. The session's
            // narrow/wide mode is restored by the disconnect path itself.
            let (ok, detail) = self.backend.set_dial_freq_hz(old_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] ROLLBACK qid={qid}: session ended while probing — {:.4} -> {:.4} MHz (cat_ok={ok}, {detail})",
                target_hz / 1e6,
                old_hz / 1e6
            ));
            "rolled_back"
        } else {
            self.trace(&format!(
                "[QSY] Session ended during {} qid={qid} — QSY abandoned",
                prev.label()
            ));
            "cancelled"
        };
        self.emit_qsy(QsyPhaseEvent::new(
            phase,
            qid,
            peer,
            old_hz,
            target_hz,
            narrow,
            fallback_sec,
            false,
            prev.advisory(),
            Some("session_ended".into()),
        ));
        self.emit_status();
    }

    fn maybe_complete_qsy_tune_after_accept(&self, ctrl_id: u64) {
        let info = {
            let st = self.state.lock().unwrap();
            match &st.qsy_state {
                QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    accept_ctrl_id,
                    ..
                } if *accept_ctrl_id == ctrl_id => Some((
                    *qid,
                    peer.clone(),
                    *old_freq_hz,
                    *target_freq_hz,
                    *old_narrow,
                    *target_narrow,
                    *is_cross_band,
                    *fallback_sec,
                    reason.clone(),
                    advisory.clone(),
                )),
                _ => None,
            }
        };
        let Some((
            qid,
            peer,
            old_hz,
            target_hz,
            old_narrow,
            target_narrow,
            is_cross_band,
            fallback_sec,
            reason,
            advisory,
        )) = info
        else {
            return;
        };

        let (ok, detail) = self.backend.set_dial_freq_hz(target_hz);
        let now = self.clock.now();
        if !ok {
            {
                let mut st = self.state.lock().unwrap();
                if matches!(
                    &st.qsy_state,
                    QsyState::TuningAfterAccept { qid: q, accept_ctrl_id: cid, .. }
                        if *q == qid && *cid == ctrl_id
                ) {
                    st.qsy_state = QsyState::Idle;
                }
            }
            self.trace(&format!(
                "[QSY] CAT tune failed on responder qid={qid} ({:.4} MHz): {detail}",
                target_hz / 1e6
            ));
            self.emit_qsy(QsyPhaseEvent::new(
                "failed",
                qid,
                peer,
                old_hz,
                target_hz,
                target_narrow,
                fallback_sec,
                false,
                advisory,
                Some(format!("CAT tune failed: {detail}")),
            ));
            self.emit_status();
            return;
        }
        let still_active = {
            let mut st = self.state.lock().unwrap();
            let valid = st.link_state == LinkState::Connected
                && matches!(
                    &st.qsy_state,
                    QsyState::TuningAfterAccept { qid: q, accept_ctrl_id: cid, .. }
                        if *q == qid && *cid == ctrl_id
                );
            if valid {
                st.apply_qsy_narrow_locked(target_narrow);
                st.qsy_state = QsyState::Probing {
                    role: QsyRole::Responder,
                    qid,
                    peer: peer.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason: reason.clone(),
                    advisory: advisory.clone(),
                    next_probe_at: None,
                    probes_sent: 0,
                    deadline: now + Duration::from_secs(fallback_sec as u64),
                };
            }
            valid
        };
        if !still_active {
            // Cancelled or disconnected while CAT was tuning: restore old_hz immediately.
            let _ = self.backend.set_dial_freq_hz(old_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] Responder QSY qid={qid} was cancelled/ended during CAT tune — restored {:.4} MHz",
                old_hz / 1e6
            ));
            return;
        }
        self.check_busy_context();
        self.trace(&format!(
            "[QSY] Responder tuned to {:.4} MHz (qid={qid}), awaiting peer confirm within {}s",
            target_hz / 1e6,
            fallback_sec
        ));
        self.emit_qsy(QsyPhaseEvent::new(
            "probing",
            qid,
            peer,
            old_hz,
            target_hz,
            target_narrow,
            fallback_sec,
            false,
            advisory,
            if reason.is_empty() { None } else { Some(reason) },
        ));
        self.emit_status();
    }

    fn service_qsy_timers(&self, now: MonoTime) {
        enum TimerAction {
            None,
            Emit(QsyPhaseEvent, String),
            Rollback(&'static str),
        }
        let (aborted, guard_expired) = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected && !st.qsy_state.is_idle() {
                let prev = std::mem::take(&mut st.qsy_state);
                st.qsy_aborted = Some(prev);
            }
            if st.link_state != LinkState::Connected {
                st.qsy_guard = None;
            }
            let aborted = st.qsy_aborted.take();
            let mut guard_expired = None;
            if let Some(g) = st.qsy_guard.clone() {
                if now >= g.deadline {
                    st.qsy_guard = None;
                    st.last_committed_qsy = None;
                    st.apply_qsy_narrow_locked(g.old_narrow);
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    st.last_peer_rx_mono = Some(now);
                    st.consecutive_link_timeouts = 0;
                    guard_expired = Some(g);
                } else if g.probes_sent < 2 && g.next_probe_at.is_some_and(|t| now >= t) {
                    // LBT-gated, like the initiator's probes.
                    st.queue_qsy_ack_locked(
                        g.qid,
                        QsyAckStage::Confirm,
                        true,
                        g.target_freq_hz as u64,
                        "",
                        false,
                        Some(g.target_freq_hz),
                    );
                    let sent = g.probes_sent + 1;
                    let gap = (g.fallback_sec as f64 * 0.3).max(2.0);
                    st.qsy_guard = Some(QsyCommitGuard {
                        probes_sent: sent,
                        next_probe_at: (sent < 2).then(|| now + Duration::from_secs_f64(gap)),
                        ..g
                    });
                }
            }
            (aborted, guard_expired)
        };
        if let Some(prev) = aborted {
            self.finish_aborted_qsy(prev);
        }
        if let Some(g) = guard_expired {
            let (ok, detail) = self.backend.set_dial_freq_hz(g.old_freq_hz);
            self.check_busy_context();
            self.trace(&format!(
                "[QSY] ROLLBACK qid={} after commit: peer never confirmed on {:.4} MHz -> {:.4} MHz (cat_ok={ok}, {detail})",
                g.qid,
                g.target_freq_hz / 1e6,
                g.old_freq_hz / 1e6
            ));
            self.emit_qsy(QsyPhaseEvent::new(
                "rolled_back",
                g.qid,
                g.peer,
                g.old_freq_hz,
                g.target_freq_hz,
                g.target_narrow,
                g.fallback_sec,
                false,
                g.advisory,
                Some("peer did not confirm commit on target frequency".into()),
            ));
            self.emit_status();
        }
        let action = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected {
                return;
            }
            match st.qsy_state.clone() {
                QsyState::Idle => TimerAction::None,
                QsyState::TuningAfterAccept {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    accept_ctrl_id,
                    deadline,
                    ..
                } => {
                    if now >= deadline {
                        st.pending_control_tx.retain(|c| c.id != accept_ctrl_id);
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "failed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("QSY_ACK accept was never transmitted".into()),
                            ),
                            format!(
                                "[QSY] Accept for qid={qid} was not transmitted within {QSY_ACCEPT_TX_TIMEOUT_SEC:.0}s — staying on {:.4} MHz",
                                old_freq_hz / 1e6
                            ),
                        )
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::Proposing {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    next_retry_at,
                    retries_sent,
                    deadline,
                } => {
                    if now >= deadline {
                        st.pending_control_tx
                            .retain(|c| c.frame.ftype != FrameType::QsyReq);
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "failed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("peer did not respond to QSY_REQ".into()),
                            ),
                            format!("[QSY] Proposal qid={qid} timed out — staying on {:.4} MHz", old_freq_hz / 1e6),
                        )
                    } else if now >= next_retry_at
                        && retries_sent < 2
                        && st.qsy_req_still_queued_locked()
                    {
                        // The previous REQ hasn't gone on air yet: wait for it instead of stacking a
                        // second one behind it (its TX end re-arms the retry).
                        let retry_sec = qsy_proposal_timing(st.control_gear).0;
                        if let QsyState::Proposing { next_retry_at, .. } = &mut st.qsy_state {
                            *next_retry_at = now + Duration::from_secs_f64(retry_sec);
                        }
                        TimerAction::None
                    } else if now >= next_retry_at
                        && retries_sent < 2
                        && now + Duration::from_secs_f64(qsy_proposal_timing(st.control_gear).0)
                            <= deadline
                    {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyReq, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_req_meta(&QsyReqPayload {
                                qid,
                                freq_hz: target_freq_hz as u64,
                                fallback_sec,
                                narrow: target_narrow,
                                reason: reason.clone(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                true,
                                false,
                                Some(old_freq_hz),
                            );
                        }
                        st.qsy_state = QsyState::Proposing {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                            next_retry_at: now
                                + Duration::from_secs_f64(qsy_proposal_timing(st.control_gear).0),
                            retries_sent: retries_sent + 1,
                            deadline,
                        };
                        TimerAction::None
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::AwaitingApproval {
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    deadline,
                    ..
                } => {
                    if now >= deadline {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                                qid,
                                ok: false,
                                stage: QsyAckStage::Reject,
                                freq_hz: target_freq_hz as u64,
                                reason: "approval_timeout".into(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                true,
                                false,
                                Some(old_freq_hz),
                            );
                        }
                        st.qsy_state = QsyState::Idle;
                        TimerAction::Emit(
                            QsyPhaseEvent::new(
                                "rejected",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                Some("approval_timeout".into()),
                            ),
                            format!("[QSY] Incoming request qid={qid} timed out without operator confirmation"),
                        )
                    } else {
                        TimerAction::None
                    }
                }
                QsyState::Probing {
                    role,
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    old_narrow,
                    target_narrow,
                    is_cross_band,
                    fallback_sec,
                    reason,
                    advisory,
                    next_probe_at,
                    probes_sent,
                    deadline,
                } => {
                    if now >= deadline {
                        TimerAction::Rollback("no contact on target frequency within fallback_sec")
                    } else if role == QsyRole::Initiator
                        && probes_sent < 2
                        && next_probe_at.is_some_and(|t| now >= t)
                    {
                        if let Some(peer_addr) = st.peer_addr.clone() {
                            let seq = st.alloc_seq();
                            let mut frame =
                                L2Frame::new(FrameType::QsyAck, st.session_local_addr(), peer_addr);
                            frame.seq = seq;
                            frame.session_id = st.session_id;
                            frame.meta = pack_qsy_ack_meta(&QsyAckPayload {
                                qid,
                                ok: true,
                                stage: QsyAckStage::Confirm,
                                freq_hz: target_freq_hz as u64,
                                reason: String::new(),
                            });
                            let ctrl_g = st.control_gear;
                            let c_hz = st.session_carrier_hz;
                            // LBT-gated (`session_bound = false`) so we never key on top of a busy target slot.
                            st.queue_control_tx_with_reply_locked(
                                frame,
                                ctrl_g,
                                c_hz,
                                false,
                                false,
                                Some(target_freq_hz),
                            );
                        }
                        let new_sent = probes_sent + 1;
                        let next_t = if new_sent < 2 {
                            let retry_gap = (fallback_sec as f64 * 0.45).max(2.0);
                            Some(now + Duration::from_secs_f64(retry_gap))
                        } else {
                            None
                        };
                        st.qsy_state = QsyState::Probing {
                            role,
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                            next_probe_at: next_t,
                            probes_sent: new_sent,
                            deadline,
                        };
                        TimerAction::None
                    } else {
                        TimerAction::None
                    }
                }
            }
        };

        match action {
            TimerAction::None => {}
            TimerAction::Emit(ev, msg) => {
                self.trace(&msg);
                self.emit_qsy(ev);
                self.emit_status();
            }
            TimerAction::Rollback(reason) => {
                self.rollback_qsy_to_old_freq(now, reason);
            }
        }
    }

    fn maybe_commit_qsy_from_peer_frame(&self) {
        let now = self.clock.now();
        let mut cleared_guard: Option<QsyCommitGuard> = None;
        let ev = {
            let mut st = self.state.lock().unwrap();
            match st.qsy_state.clone() {
                QsyState::Probing {
                    role,
                    qid,
                    peer,
                    old_freq_hz,
                    target_freq_hz,
                    target_narrow,
                    fallback_sec,
                    advisory,
                    ..
                } => {
                    st.last_committed_qsy = Some((role, qid));
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    st.last_peer_rx_mono = Some(now);
                    st.qsy_state = QsyState::Idle;
                    if role == QsyRole::Initiator {
                        // Let the responder end its post-commit guard.
                        st.queue_qsy_ack_locked(
                            qid,
                            QsyAckStage::Commit,
                            true,
                            target_freq_hz as u64,
                            "",
                            true,
                            Some(target_freq_hz),
                        );
                    }
                    Some(QsyPhaseEvent::new(
                        "committed",
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        None,
                    ))
                }
                _ => {
                    // Session traffic from the initiator on the target ends our guard.
                    cleared_guard = st.qsy_guard.take();
                    None
                }
            }
        };
        if let Some(g) = cleared_guard {
            self.trace(&format!(
                "[QSY] Guard cleared qid={}: peer traffic heard on {:.4} MHz",
                g.qid,
                g.target_freq_hz / 1e6
            ));
        }
        if let Some(ev) = ev {
            self.trace(&format!(
                "[QSY] COMMITTED qid={} on {:.4} MHz (peer session traffic verified)",
                ev.qid,
                ev.to_hz / 1e6
            ));
            self.emit_qsy(ev);
            self.emit_status();
        }
    }

    fn handle_qsy_req(&self, frame: &L2Frame) {
        let req = match unpack_qsy_req_meta(&frame.meta) {
            Ok(r) => r,
            Err(e) => {
                self.trace(&format!("[QSY] Ignoring malformed QSY_REQ: {e}"));
                return;
            }
        };
        let has_live_cat = self.backend.has_live_cat_freq();
        let old_freq_opt = self.backend.get_dial_freq_hz();
        let now = self.clock.now();

        let (ev_opt, trace_msg) = 'decide: {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected
                || st.session_id == 0
                || frame.session_id != st.session_id
                || st.peer_addr.as_ref() != Some(&frame.src)
            {
                return;
            }
            let peer_str = frame.src.format_call();
            let target_hz = req.freq_hz as f64;

            // Duplicate QSY_REQ for a peer-originated transaction that is active or already
            // committed. Our own qids are a separate namespace and never match here.
            if st.qsy_state.responder_qid() == Some(req.qid) {
                return;
            }
            if st.last_committed_qsy == Some((QsyRole::Responder, req.qid)) {
                return;
            }

            let send_reject = |st: &mut EngineState, code: &str, dial_ctx: Option<f64>| {
                let seq = st.alloc_seq();
                let mut f = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), frame.src.clone());
                f.seq = seq;
                f.session_id = st.session_id;
                f.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid: req.qid,
                    ok: false,
                    stage: QsyAckStage::Reject,
                    freq_hz: req.freq_hz,
                    reason: code.to_owned(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                st.queue_control_tx_with_reply_locked(f, ctrl_g, c_hz, true, false, dial_ctx);
            };

            if !st.qsy_state.is_idle() {
                send_reject(&mut st, "qsy_busy", old_freq_opt);
                return;
            }
            // Receiving a fresh QSY_REQ from the peer proves it already committed any prior
            // QSY on this frequency, so clear an armed post-commit guard before starting anew.
            st.qsy_guard = None;
            if !has_live_cat || old_freq_opt.is_none() {
                send_reject(&mut st, "no_cat", old_freq_opt);
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_freq_opt.unwrap_or(0.0),
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    Some("no_cat".into()),
                );
                break 'decide (
                    Some(ev),
                    format!("[QSY] Rejected QSY_REQ from {peer_str} (qid={}): no live CAT", req.qid),
                );
            }
            let old_hz = old_freq_opt.unwrap();
            if st.narrow_locked && !req.narrow {
                st.regulatory_blocks += 1;
                send_reject(&mut st, "narrow_locked", Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    Some("narrow_locked".into()),
                );
                break 'decide (
                    Some(ev),
                    format!("[QSY] Rejected wide QSY_REQ from {peer_str}: --narrow-only locked"),
                );
            }

            let probe_gear = if req.narrow { GearId::N1 } else { GearId::G1 };
            let probe_carrier_hz = if req.narrow {
                st.session_carrier_hz
            } else {
                USB_CARRIER_HZ as f64
            };
            let dec = evaluate_tx_policy_with_profile(
                &st.profile,
                st.enforce_bandplan,
                TxPolicyInput {
                    unattended: st.unattended,
                    narrow_locked: st.narrow_locked,
                    dial_hz: Some(target_hz),
                    has_live_cat: true,
                    gear: probe_gear,
                    carrier_hz: probe_carrier_hz,
                    tx_kind: "data",
                    stream_id: Some(StreamId::Chat as u8),
                    is_interrogation_reply: st.connect_originator == "remote",
                },
            );
            if !dec.allowed {
                st.regulatory_blocks += 1;
                send_reject(&mut st, "bandplan_blocked", Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    Some(dec.reason.clone()),
                    Some("bandplan_blocked".into()),
                );
                break 'decide (
                    Some(ev),
                    format!(
                        "[QSY] Rejected QSY_REQ from {peer_str} to {:.4} MHz: {}",
                        target_hz / 1e6,
                        dec.reason
                    ),
                );
            }

            let advisory = evaluate_bandplan_advisory(
                &st.profile,
                Some(target_hz),
                probe_carrier_hz,
                req.narrow,
            )
            .map(|a| a.message);
            let old_band = freq_to_band_name(old_hz);
            let new_band = freq_to_band_name(target_hz);
            let is_cross_band = old_band != new_band || old_band.is_none();
            let delta_hz = (target_hz - old_hz).abs();
            let same_band_auto =
                !is_cross_band && delta_hz <= QSY_SAME_BAND_AUTO_MAX_DELTA_HZ && st.qsy_config.auto_accept_same_band;
            let cross_band_auto = is_cross_band && st.qsy_config.band_is_whitelisted(new_band);

            if advisory.is_none() && (same_band_auto || cross_band_auto) {
                let seq = st.alloc_seq();
                let mut f = L2Frame::new(FrameType::QsyAck, st.session_local_addr(), frame.src.clone());
                f.seq = seq;
                f.session_id = st.session_id;
                f.meta = pack_qsy_ack_meta(&QsyAckPayload {
                    qid: req.qid,
                    ok: true,
                    stage: QsyAckStage::Accept,
                    freq_hz: req.freq_hz,
                    reason: String::new(),
                });
                let ctrl_g = st.control_gear;
                let c_hz = st.session_carrier_hz;
                let accept_ctrl_id =
                    st.queue_control_tx_with_reply_locked(f, ctrl_g, c_hz, true, false, Some(old_hz));
                let old_narrow = st.narrow_only;
                st.qsy_state = QsyState::TuningAfterAccept {
                    qid: req.qid,
                    peer: peer_str.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow: req.narrow,
                    is_cross_band,
                    fallback_sec: req.fallback_sec,
                    reason: req.reason.clone(),
                    advisory: None,
                    accept_ctrl_id,
                    deadline: now + Duration::from_secs_f64(QSY_ACCEPT_TX_TIMEOUT_SEC),
                };
                let ev = QsyPhaseEvent::new(
                    "accepted",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    None,
                    if req.reason.is_empty() { None } else { Some(req.reason) },
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Auto-accepted QSY_REQ from {peer_str} qid={}: {:.4} -> {:.4} MHz",
                        req.qid,
                        old_hz / 1e6,
                        target_hz / 1e6
                    ),
                )
            } else if st.unattended {
                let code = if advisory.is_some() {
                    "bandplan_advisory"
                } else if is_cross_band {
                    "cross_band_denied"
                } else {
                    "manual_confirm_required"
                };
                send_reject(&mut st, code, Some(old_hz));
                let ev = QsyPhaseEvent::new(
                    "rejected",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    false,
                    advisory,
                    Some(code.into()),
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Unattended rejected QSY_REQ from {peer_str} qid={} ({:.4} MHz): {code}",
                        req.qid,
                        target_hz / 1e6
                    ),
                )
            } else {
                let old_narrow = st.narrow_only;
                st.qsy_state = QsyState::AwaitingApproval {
                    qid: req.qid,
                    peer: peer_str.clone(),
                    old_freq_hz: old_hz,
                    target_freq_hz: target_hz,
                    old_narrow,
                    target_narrow: req.narrow,
                    is_cross_band,
                    fallback_sec: req.fallback_sec,
                    reason: req.reason.clone(),
                    advisory: advisory.clone(),
                    deadline: now + Duration::from_secs_f64(QSY_APPROVAL_TIMEOUT_SEC),
                };
                let ev = QsyPhaseEvent::new(
                    "incoming_request",
                    req.qid,
                    peer_str.clone(),
                    old_hz,
                    target_hz,
                    req.narrow,
                    req.fallback_sec,
                    true,
                    advisory,
                    if req.reason.is_empty() { None } else { Some(req.reason) },
                );
                (
                    Some(ev),
                    format!(
                        "[QSY] Incoming QSY_REQ from {peer_str} qid={}: {:.4} -> {:.4} MHz (awaiting operator approval)",
                        req.qid,
                        old_hz / 1e6,
                        target_hz / 1e6
                    ),
                )
            }
        };

        if !trace_msg.is_empty() {
            self.trace(&trace_msg);
        }
        if let Some(ev) = ev_opt {
            self.emit_qsy(ev);
        }
        self.emit_status();
    }

    fn handle_qsy_ack(&self, frame: &L2Frame) {
        let ack = match unpack_qsy_ack_meta(&frame.meta) {
            Ok(a) => a,
            Err(e) => {
                self.trace(&format!("[QSY] Ignoring malformed QSY_ACK: {e}"));
                return;
            }
        };
        let now = self.clock.now();

        enum AckOutcome {
            None,
            TuneInitiator {
                qid: u16,
                peer: String,
                old_hz: f64,
                target_hz: f64,
                old_narrow: bool,
                target_narrow: bool,
                is_cross_band: bool,
                fallback_sec: u16,
                reason: String,
                advisory: Option<String>,
            },
            Emit(QsyPhaseEvent, String),
            Trace(String),
            Rollback,
        }

        let outcome = {
            let mut st = self.state.lock().unwrap();
            if st.link_state != LinkState::Connected
                || st.session_id == 0
                || frame.session_id != st.session_id
                || st.peer_addr.as_ref() != Some(&frame.src)
            {
                return;
            }

            match ack.stage {
                QsyAckStage::Accept if ack.ok => match st.qsy_state.clone() {
                    QsyState::Proposing {
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        old_narrow,
                        target_narrow,
                        is_cross_band,
                        fallback_sec,
                        reason,
                        advisory,
                        ..
                    } if qid == ack.qid => {
                        st.pending_control_tx
                            .retain(|c| c.frame.ftype != FrameType::QsyReq);
                        AckOutcome::TuneInitiator {
                            qid,
                            peer,
                            old_hz: old_freq_hz,
                            target_hz: target_freq_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason,
                            advisory,
                        }
                    }
                    _ => AckOutcome::None,
                },
                QsyAckStage::Confirm if ack.ok => match st.qsy_state.clone() {
                    QsyState::Probing {
                        role,
                        qid,
                        peer,
                        old_freq_hz,
                        target_freq_hz,
                        old_narrow,
                        target_narrow,
                        fallback_sec,
                        advisory,
                        ..
                    } if qid == ack.qid => {
                        if role == QsyRole::Responder {
                            // Heard the initiator on the target: reply, commit, and guard
                            // until the initiator shows it committed too.
                            st.queue_qsy_ack_locked(
                                qid,
                                QsyAckStage::Confirm,
                                true,
                                target_freq_hz as u64,
                                "",
                                true,
                                Some(target_freq_hz),
                            );
                            let gap = (fallback_sec as f64 * 0.3).max(2.0);
                            st.qsy_guard = Some(QsyCommitGuard {
                                qid,
                                peer: peer.clone(),
                                old_freq_hz,
                                target_freq_hz,
                                old_narrow,
                                target_narrow,
                                fallback_sec,
                                advisory: advisory.clone(),
                                next_probe_at: Some(now + Duration::from_secs_f64(gap)),
                                probes_sent: 0,
                                deadline: now + Duration::from_secs(fallback_sec as u64),
                            });
                        } else {
                            // Heard the responder's reply: it has committed. Tell it we did too.
                            st.queue_qsy_ack_locked(
                                qid,
                                QsyAckStage::Commit,
                                true,
                                target_freq_hz as u64,
                                "",
                                true,
                                Some(target_freq_hz),
                            );
                        }
                        st.last_committed_qsy = Some((role, qid));
                        st.rx_channel_tracker.reset();
                        st.last_ml_decision = None;
                        st.last_peer_rx_mono = Some(now);
                        st.qsy_state = QsyState::Idle;
                        AckOutcome::Emit(
                            QsyPhaseEvent::new(
                                "committed",
                                qid,
                                peer,
                                old_freq_hz,
                                target_freq_hz,
                                target_narrow,
                                fallback_sec,
                                false,
                                advisory,
                                None,
                            ),
                            format!(
                                "[QSY] COMMITTED qid={qid}: {:.4} -> {:.4} MHz",
                                old_freq_hz / 1e6,
                                target_freq_hz / 1e6
                            ),
                        )
                    }
                    QsyState::Idle => {
                        // A repeat probe for a transaction we already committed: the peer missed
                        // our reply. The responder answers `confirm`, the initiator `commit`.
                        let dial_ctx = self.backend.cached_dial_freq_hz();
                        match st.last_committed_qsy {
                            Some((QsyRole::Responder, q)) if q == ack.qid => {
                                st.queue_qsy_ack_locked(
                                    q,
                                    QsyAckStage::Confirm,
                                    true,
                                    ack.freq_hz,
                                    "",
                                    true,
                                    dial_ctx,
                                );
                            }
                            Some((QsyRole::Initiator, q)) if q == ack.qid => {
                                st.queue_qsy_ack_locked(
                                    q,
                                    QsyAckStage::Commit,
                                    true,
                                    ack.freq_hz,
                                    "",
                                    true,
                                    dial_ctx,
                                );
                            }
                            _ => {}
                        }
                        AckOutcome::None
                    }
                    _ => AckOutcome::None,
                },
                QsyAckStage::Commit if ack.ok => {
                    if st.qsy_guard.as_ref().is_some_and(|g| g.qid == ack.qid)
                        && st.last_committed_qsy == Some((QsyRole::Responder, ack.qid))
                    {
                        st.qsy_guard = None;
                        AckOutcome::Trace(format!(
                            "[QSY] Peer confirmed commit qid={} — guard cleared",
                            ack.qid
                        ))
                    } else {
                        AckOutcome::None
                    }
                }
                QsyAckStage::Reject if st.qsy_state.responder_qid() == Some(ack.qid) => {
                    // The initiator cancelled a transaction we are responding to.
                    match st.qsy_state.clone() {
                        QsyState::Probing { .. } => AckOutcome::Rollback,
                        QsyState::AwaitingApproval {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        }
                        | QsyState::TuningAfterAccept {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        } => {
                            st.pending_control_tx
                                .retain(|c| c.frame.ftype != FrameType::QsyAck);
                            st.qsy_state = QsyState::Idle;
                            AckOutcome::Emit(
                                QsyPhaseEvent::new(
                                    "cancelled",
                                    qid,
                                    peer.clone(),
                                    old_freq_hz,
                                    target_freq_hz,
                                    target_narrow,
                                    fallback_sec,
                                    false,
                                    advisory,
                                    Some("peer_cancelled".into()),
                                ),
                                format!("[QSY] Peer {peer} cancelled QSY qid={qid}"),
                            )
                        }
                        _ => AckOutcome::None,
                    }
                }
                QsyAckStage::Reject
                | QsyAckStage::Accept
                | QsyAckStage::Confirm
                | QsyAckStage::Commit => {
                    match st.qsy_state.clone() {
                        QsyState::Proposing {
                            qid,
                            peer,
                            old_freq_hz,
                            target_freq_hz,
                            target_narrow,
                            fallback_sec,
                            advisory,
                            ..
                        } if qid == ack.qid => {
                            st.pending_control_tx
                                .retain(|c| c.frame.ftype != FrameType::QsyReq);
                            st.qsy_state = QsyState::Idle;
                            let why = if ack.reason.is_empty() {
                                "peer_rejected".to_owned()
                            } else {
                                ack.reason.clone()
                            };
                            AckOutcome::Emit(
                                QsyPhaseEvent::new(
                                    "rejected",
                                    qid,
                                    peer.clone(),
                                    old_freq_hz,
                                    target_freq_hz,
                                    target_narrow,
                                    fallback_sec,
                                    false,
                                    advisory,
                                    Some(why.clone()),
                                ),
                                format!("[QSY] Peer {peer} rejected QSY qid={qid}: {why}"),
                            )
                        }
                        _ => AckOutcome::None,
                    }
                }
            }
        };

        match outcome {
            AckOutcome::None => {}
            AckOutcome::Trace(msg) => self.trace(&msg),
            AckOutcome::Rollback => self.rollback_qsy_to_old_freq(now, "peer_cancelled"),
            AckOutcome::Emit(ev, msg) => {
                self.trace(&msg);
                self.emit_qsy(ev);
                self.emit_status();
            }
            AckOutcome::TuneInitiator {
                qid,
                peer,
                old_hz,
                target_hz,
                old_narrow,
                target_narrow,
                is_cross_band,
                fallback_sec,
                reason,
                advisory,
            } => {
                let (ok, detail) = self.backend.set_dial_freq_hz(target_hz);
                if !ok {
                    {
                        let mut st = self.state.lock().unwrap();
                        if matches!(&st.qsy_state, QsyState::Proposing { qid: q, .. } if *q == qid) {
                            st.qsy_state = QsyState::Idle;
                        }
                    }
                    self.trace(&format!(
                        "[QSY] Initiator CAT tune failed qid={qid} ({:.4} MHz): {detail}",
                        target_hz / 1e6
                    ));
                    self.emit_qsy(QsyPhaseEvent::new(
                        "failed",
                        qid,
                        peer,
                        old_hz,
                        target_hz,
                        target_narrow,
                        fallback_sec,
                        false,
                        advisory,
                        Some(format!("CAT tune failed: {detail}")),
                    ));
                    self.emit_status();
                    return;
                }
                let still_active = {
                    let mut st = self.state.lock().unwrap();
                    let valid = st.link_state == LinkState::Connected
                        && matches!(&st.qsy_state, QsyState::Proposing { qid: q, .. } if *q == qid);
                    if valid {
                        st.apply_qsy_narrow_locked(target_narrow);
                        st.qsy_state = QsyState::Probing {
                            role: QsyRole::Initiator,
                            qid,
                            peer: peer.clone(),
                            old_freq_hz: old_hz,
                            target_freq_hz: target_hz,
                            old_narrow,
                            target_narrow,
                            is_cross_band,
                            fallback_sec,
                            reason: reason.clone(),
                            advisory: advisory.clone(),
                            next_probe_at: Some(now + Duration::from_secs_f64(QSY_SETTLE_DELAY_SEC)),
                            probes_sent: 0,
                            deadline: now + Duration::from_secs(fallback_sec as u64),
                        };
                    }
                    valid
                };
                if !still_active {
                    let _ = self.backend.set_dial_freq_hz(old_hz);
                    self.check_busy_context();
                    self.trace(&format!(
                        "[QSY] Initiator QSY qid={qid} was cancelled/ended during CAT tune — restored {:.4} MHz",
                        old_hz / 1e6
                    ));
                    return;
                }
                self.check_busy_context();
                self.trace(&format!(
                    "[QSY] Initiator tuned to {:.4} MHz (qid={qid}), probing peer within {}s",
                    target_hz / 1e6,
                    fallback_sec
                ));
                self.emit_qsy(QsyPhaseEvent::new(
                    "probing",
                    qid,
                    peer,
                    old_hz,
                    target_hz,
                    target_narrow,
                    fallback_sec,
                    false,
                    advisory,
                    if reason.is_empty() { None } else { Some(reason) },
                ));
                self.emit_status();
            }
        }
    }

    fn handle_connect(
        &self,
        frame: &L2Frame,
        hdr: &ohf_phy::BurstHeader,
        rx: &HarqRxResult,
        pkt: &RxBurstPacket,
    ) {
        let dial_hz = self.backend.get_dial_freq_hz();
        let cached_dial = self.backend.cached_dial_freq_hz();
        let has_live_cat = self.backend.has_live_cat_freq();
        let rx_slot_hz = if hdr.narrow_mode {
            pkt.carrier_hz
        } else {
            USB_CARRIER_HZ as f64
        };

        let mut traces: Vec<String> = Vec::new();
        let mut notify_peer = false;
        let mut emit_s = false;
        let mut old_peer: Vec<String> = Vec::new();

        {
            let mut st = self.state.lock().unwrap();
            if !st.accept_inbound_connects {
                return;
            }
            if st.tx_hold {
                traces.push(format!(
                    "[TX-HOLD] Ignored inbound CONNECT from {} while TX Hold is ON",
                    frame.src.format_call()
                ));
            } else if matches!(st.link_state, LinkState::Connected | LinkState::Connecting)
                && st.peer_addr.as_ref().is_some_and(|p| p != &frame.src)
            {
                let (probing, probe_msg) = st.probe_silent_peer_locked(self.clock.now());
                if let Some(m) = probe_msg {
                    traces.push(m);
                }
                if probing {
                    traces.push(format!(
                        "[L2] Deferred CONNECT from {}: probing silent peer {}",
                        frame.src.format_call(),
                        st.peer_addr.as_ref().unwrap().format_call()
                    ));
                } else {
                    let active_peer = st.peer_addr.as_ref().unwrap().format_call();
                    traces.push(format!(
                        "[L2] Busy ({} with {active_peer}) — rejecting CONNECT from {} with CONN_BUSY",
                        st.link_state.as_str(),
                        frame.src.format_call()
                    ));
                    let caller_key = frame.src.format_call();
                    let now_b = self.clock.now();
                    let cooled = st
                        .busy_reply_sent
                        .get(&caller_key)
                        .is_none_or(|t| now_b.saturating_duration_since(*t).as_secs_f64() >= CONN_BUSY_COOLDOWN_SEC);
                    if cooled {
                        st.busy_reply_sent.insert(caller_key, now_b);
                        if st.busy_reply_sent.len() > 64 {
                            st.busy_reply_sent
                                .retain(|_, ts| now_b.saturating_duration_since(*ts).as_secs_f64() <= 60.0);
                        }
                        let mut force_n_busy = hdr.narrow_mode || st.narrow_only || st.narrow_locked;
                        let mut allow_busy_tx = true;
                        if st.unattended {
                            if (!has_live_cat && st.profile.rules.unattended_requires_cat)
                                || dial_hz.is_none_or(|d| d <= 0.0)
                            {
                                allow_busy_tx = false;
                            } else if let Some(d) = dial_hz {
                                if !in_profile_acds_wide(&st.profile, d, rx_slot_hz, GearId::G1) {
                                    force_n_busy = true;
                                    if !in_profile_acds_narrow(&st.profile, d, rx_slot_hz, GearId::N1) {
                                        allow_busy_tx = false;
                                    }
                                }
                            }
                        }
                        if allow_busy_tx {
                            st.last_interrogation_mono = Some(now_b);
                            let (busy_gear, _) =
                                st.reply_and_rec_gear_ext_locked(rx, force_n_busy, st.control_gear, false);
                            let seq = st.alloc_seq();
                            let mut busy_frame =
                                L2Frame::new(FrameType::ConnBusy, frame.dst.clone(), frame.src.clone());
                            busy_frame.seq = seq;
                            busy_frame.session_id = frame.session_id;
                            busy_frame.flags = FrameFlags {
                                eot_id: true,
                                narrow: force_n_busy,
                                ..Default::default()
                            }
                            .to_u8();
                            busy_frame.meta = vec![
                                cbor_kv("ack_seq", CborValue::Integer((frame.seq as i64).into())),
                                cbor_kv("reason", CborValue::Text("busy".to_owned())),
                                cbor_kv("peer", CborValue::Text(active_peer)),
                            ];
                            st.queue_control_tx_locked(busy_frame, busy_gear, rx_slot_hz, false, cached_dial);
                        }
                    }
                }
            } else {
                let is_dup_connect = st.link_state == LinkState::Connected
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && ((frame.session_id != 0 && frame.session_id == st.session_id)
                        || (frame.session_id == 0 && st.last_connect_seq == Some(frame.seq)));

                let mut reg_blocked = false;
                let mut force_session_narrow = false;
                if st.unattended {
                    if (!has_live_cat && st.profile.rules.unattended_requires_cat)
                        || dial_hz.is_none_or(|d| d <= 0.0)
                    {
                        st.regulatory_blocks += 1;
                        traces.push(
                            "[REGULATORY] Inbound CONNECT ignored in --unattended mode: live CAT dial frequency is unknown or stale.".to_owned(),
                        );
                        reg_blocked = true;
                    } else if let Some(d) = dial_hz {
                        let allow_wide = !st.narrow_locked
                            && !st.base_narrow_only
                            && !hdr.narrow_mode
                            && in_profile_acds_wide(&st.profile, d, rx_slot_hz, GearId::G1);
                        if !allow_wide {
                            if !in_profile_acds_narrow(&st.profile, d, rx_slot_hz, GearId::N1) {
                                st.regulatory_blocks += 1;
                                traces.push(format!(
                                    "[REGULATORY] Inbound CONNECT ignored at {:.4} MHz in --unattended mode under {}: outside authorized unattended data subbands.",
                                    d / 1e6,
                                    st.profile.name
                                ));
                                reg_blocked = true;
                            } else {
                                force_session_narrow = true;
                            }
                        }
                    }
                } else {
                    let effective_base_narrow = if is_dup_connect {
                        st.narrow_only
                    } else {
                        st.base_narrow_only
                    };
                    if (st.narrow_locked
                        || frame.is_narrow()
                        || (hdr.narrow_mode && (rx_slot_hz - USB_CARRIER_HZ as f64).abs() > 50.0))
                        && !effective_base_narrow
                    {
                        force_session_narrow = true;
                    }
                }

                if !reg_blocked {
                    if !is_dup_connect {
                        if let Some(cw) = &st.pending_cw_id {
                            if cw.ends_disconnect {
                                st.pending_cw_id = None;
                            }
                        }
                        st.pending_control_tx.retain(|c| !c.ends_disconnect);
                        st.restore_base_narrow_mode_locked();
                    }
                    if force_session_narrow && !st.narrow_only {
                        st.session_forced_narrow = true;
                        st.narrow_only = true;
                        st.acm = st.new_narrow_acm_locked(false);
                        st.control_gear = GearId::N1;
                    }
                    if !is_dup_connect {
                        let crossed_id = if st.link_state == LinkState::Connecting
                            && st.peer_addr.as_ref() == Some(&frame.src)
                        {
                            st.session_id
                        } else {
                            0
                        };
                        old_peer = st.reset_session_state_locked(false);
                        let mut sid = if frame.session_id != 0 {
                            frame.session_id
                        } else {
                            st.alloc_session_id()
                        };
                        if crossed_id != 0 {
                            sid = sid.min(crossed_id);
                        }
                        st.session_id = sid;
                        st.last_disconnect_reason.clear();
                    }
                    notify_peer = true;
                    let now_i = self.clock.now();
                    st.last_interrogation_mono = Some(now_i);
                    st.last_peer_rx_mono = Some(now_i);
                    st.peer_addr = Some(frame.src.clone());
                    st.peer_l1_callsign = if !hdr.callsign.is_empty()
                        && !hdr.callsign.eq_ignore_ascii_case(&frame.src.format_call())
                    {
                        Some(hdr.callsign.clone())
                    } else {
                        None
                    };
                    st.active_called_addr = Some(frame.dst.clone());
                    st.connect_originator = "remote".to_owned();
                    st.session_carrier_hz = rx_slot_hz;
                    st.last_connect_seq = Some(frame.seq);
                    st.link_state = LinkState::Connected;

                    st.peer_supports_zstd = meta_string_list(frame, "comp")
                        .iter()
                        .any(|s| s == "zstd");
                    st.peer_capabilities = peer_caps_with_flags(frame);
                    st.peer_wide_n1_bridge = frame.flags & FLAG_WIDE_N1_BRIDGE != 0;
                    let nv2 = frame.flags & FLAG_NARROW_V2 != 0;
                    let wg1h = frame.flags & FLAG_WIDE_G1H != 0
                        || st.peer_capabilities.iter().any(|c| c == CAP_WIDE_G1H);
                    st.peer_narrow_v2 = nv2;
                    st.peer_wide_g1h = wg1h;
                    if st.narrow_only {
                        st.acm.set_extended_narrow(nv2);
                    } else {
                        st.acm.set_extended_wide(wg1h);
                    }

                    let (narrow_c, ctrl_c) = (st.narrow_only, st.control_gear);
                    let (mut reply_gear, rec_gear) = if is_dup_connect {
                        // Duplicate CONNECT retry: do not push a second short BPSK observation
                        // into `rx_channel_tracker` (prevents prematurely priming `n_obs >= 2`).
                        st.reply_and_rec_gear_ext_locked(
                            rx,
                            narrow_c,
                            ctrl_c,
                            narrow_c && st.peer_narrow_v2,
                        )
                    } else {
                        st.reply_and_rec_gear_for_session_locked(
                            now_i.as_secs_f64(),
                            rx,
                            narrow_c,
                            ctrl_c,
                            false,
                            true, // Initial CONNECT handshake: use Classic's calibrated cold-start rec
                        )
                    };
                    if is_dup_connect {
                        reply_gear = st.step_down_dup_conn_ack_gear_locked(reply_gear);
                        let sid_dup = st.session_id;
                        st.pending_control_tx.retain(|c| {
                            !(c.frame.ftype == FrameType::ConnAck && c.frame.session_id == sid_dup)
                        });
                    }
                    st.last_conn_ack_gear = Some(reply_gear);
                    let peer_rec = st.rec_gear_for_peer_locked(
                        rec_gear,
                        st.narrow_only,
                        st.narrow_only && st.peer_narrow_v2,
                        !st.narrow_only && st.peer_wide_g1h,
                    );
                    let prev_gear = st.acm.current_gear().gear_id;
                    let next_gear = st
                        .acm
                        .update_from_feedback(None, None, Some(rec_gear), true, 0);
                    let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                    log_acm_step_with_ml_locked(
                        self.logger.as_deref(),
                        &st.acm,
                        "connect",
                        prev_gear,
                        next_gear,
                        Some(peer_rec),
                        None,
                        peer_cs.as_deref(),
                        true,
                        0,
                        Some(rx.est_snr_db),
                        Some(rx.evm_db),
                        Some(frame.seq),
                        self.backend.cached_dial_freq_hz(),
                        st.last_ml_decision,
                    );

                    let comp_vals: Vec<CborValue> = supported_comp_names()
                        .into_iter()
                        .map(|s| CborValue::Text(s.to_owned()))
                        .collect();
                    let cap_vals: Vec<CborValue> = st
                        .capabilities
                        .iter()
                        .map(|s| CborValue::Text(s.clone()))
                        .collect();
                    let seq = st.alloc_seq();
                    let mut reply =
                        L2Frame::new(FrameType::ConnAck, st.session_local_addr(), frame.src.clone());
                    reply.seq = seq;
                    reply.session_id = st.session_id;
                    reply.flags = FrameFlags {
                        eot_id: true,
                        narrow: st.narrow_only,
                        ..Default::default()
                    }
                    .to_u8();
                    reply.meta = vec![
                        cbor_kv("ack_seq", CborValue::Integer((frame.seq as i64).into())),
                        cbor_kv("snr", CborValue::Integer((rx.est_snr_db.round() as i64).into())),
                        cbor_kv("evm", CborValue::Integer((rx.evm_db.round() as i64).into())),
                        cbor_kv("rec_gear", CborValue::Text(peer_rec.as_str().to_owned())),
                        cbor_kv("comp", CborValue::Array(comp_vals)),
                        cbor_kv("caps", CborValue::Array(cap_vals)),
                    ];
                    reply.flags |= FLAG_WIDE_N1_BRIDGE
                        | FLAG_STREAM_ABORT_CAP
                        | FLAG_NARROW_V2
                        | FLAG_WIDE_G1H;
                    if self.backend.supports_fast_turn() {
                        reply.flags |= FLAG_FAST_TURN;
                    }
                    let sess_c = st.session_carrier_hz;
                    st.queue_control_tx_locked(reply, reply_gear, sess_c, true, cached_dial);
                    emit_s = true;
                }
            }
        }

        self.clear_phy_peers(&old_peer);
        if notify_peer {
            self.backend.notify_peer_frame_decoded();
        }
        for m in traces {
            self.trace(&m);
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_conn_busy(&self, frame: &L2Frame) {
        let mut trace_msg = None;
        let mut log_info = None;
        let mut old_peer: Vec<String> = Vec::new();
        let mut emit_s = false;
        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64);
            let seq_ok = st.in_flight.as_ref().is_none_or(|inf| {
                ack_seq == Some(inf.seq as i64)
                    || (st.session_id != 0 && frame.session_id == st.session_id)
            });
            if st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && sess_ok
                && seq_ok
            {
                let reason = frame
                    .meta_get("reason")
                    .and_then(cbor_as_str)
                    .unwrap_or("busy")
                    .to_owned();
                let busy_peer = frame
                    .meta_get("peer")
                    .and_then(cbor_as_str)
                    .unwrap_or("")
                    .to_owned();
                let with_s = if busy_peer.is_empty() {
                    String::new()
                } else {
                    format!(" with {busy_peer}")
                };
                trace_msg = Some(format!(
                    "[L2] {} rejected CONNECT ({reason}{with_s}) — returning to IDLE",
                    frame.src.format_call()
                ));
                log_info = Some((frame.src.format_call(), reason.clone(), busy_peer));
                old_peer = st.reset_session_state_locked(false);
                st.last_disconnect_reason = reason;
                st.link_state = LinkState::Idle;
                st.peer_addr = None;
                st.connect_originator.clear();
                st.session_carrier_hz = USB_CARRIER_HZ as f64;
                st.restore_base_narrow_mode_locked();
                emit_s = true;
            }
        }
        self.clear_phy_peers(&old_peer);
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
        if let Some((dst, reason, busy_peer)) = log_info {
            if let Some(logger) = &self.logger {
                let mut m = JsonMap::new();
                m.insert("dst".to_owned(), json!(dst));
                m.insert("reason".to_owned(), json!(reason));
                m.insert("busy_peer".to_owned(), json!(busy_peer));
                logger.log_event("conn_busy", m);
            }
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_conn_ack(&self, frame: &L2Frame) {
        let mut emit_s = false;
        let mut emit_status_only = false;
        {
            let mut st = self.state.lock().unwrap();
            let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64);
            let initial_connect = st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && st.in_flight.as_ref().is_some_and(|inf| {
                    ack_seq == Some(inf.seq as i64)
                        || (st.session_id != 0 && frame.session_id == st.session_id)
                });
            // Issue #110: if we already promoted CONNECTING -> CONNECTED implicitly on a matching
            // peer DATA / DATA_BURST before a delayed or retransmitted CONN_ACK arrived, still
            // hydrate peer capabilities/zstd/bridge/narrow/ACM once without re-emitting CONNECTED.
            let late_conn_ack = !initial_connect
                && st.link_state == LinkState::Connected
                && !st.conn_ack_received
                && st.connect_originator == "local"
                && st.peer_addr.as_ref() == Some(&frame.src)
                && st.session_id != 0
                && frame.session_id == st.session_id;
            if initial_connect || late_conn_ack {
                st.conn_ack_received = true;
                if initial_connect {
                    if frame.session_id != 0 {
                        st.session_id = frame.session_id;
                    }
                    st.in_flight = None;
                    st.link_state = LinkState::Connected;
                }
                if frame.is_narrow() && !st.narrow_only {
                    st.session_forced_narrow = true;
                    st.narrow_only = true;
                    st.acm = st.new_narrow_acm_locked(false);
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    st.control_gear = GearId::N1;
                    st.requeue_wide_in_flight_for_narrow_locked();
                }
                st.peer_supports_zstd = meta_string_list(frame, "comp")
                    .iter()
                    .any(|s| s == "zstd");
                st.peer_capabilities = peer_caps_with_flags(frame);
                st.peer_wide_n1_bridge = frame.flags & FLAG_WIDE_N1_BRIDGE != 0;
                let prev_nv2 = st.peer_narrow_v2;
                let nv2 = frame.flags & FLAG_NARROW_V2 != 0;
                let wg1h = frame.flags & FLAG_WIDE_G1H != 0
                    || st.peer_capabilities.iter().any(|c| c == CAP_WIDE_G1H);
                st.peer_narrow_v2 = nv2;
                st.peer_wide_g1h = wg1h;
                if st.narrow_only {
                    st.acm.set_extended_narrow(nv2);
                    if nv2 != prev_nv2 {
                        st.last_ml_decision = None;
                    }
                } else {
                    st.acm.set_extended_wide(wg1h);
                }
                let snr = frame.meta_get("snr").and_then(cbor_as_f64);
                let evm = frame.meta_get("evm").and_then(cbor_as_f64);
                let rec = frame
                    .meta_get("rec_gear")
                    .and_then(cbor_as_str)
                    .and_then(GearId::from_str_id);
                let prev_gear = st.acm.current_gear().gear_id;
                if snr.is_some() {
                    st.outbound_report_at = Some(self.clock.now());
                }
                let next_gear = st.acm.apply_conn_ack_feedback(snr, evm, rec);
                let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                log_acm_step_locked(
                    self.logger.as_deref(),
                    &st.acm,
                    "conn_ack",
                    prev_gear,
                    next_gear,
                    rec,
                    None,
                    peer_cs.as_deref(),
                    true,
                    0,
                    snr,
                    evm,
                    Some(frame.seq),
                    self.backend.cached_dial_freq_hz(),
                );
                if initial_connect {
                    emit_s = true;
                } else {
                    emit_status_only = true;
                }
            }
        }
        if emit_s {
            self.emit_state();
        } else if emit_status_only {
            self.emit_status();
        }
    }

    fn service_graceful_disconnect(&self, now: MonoTime) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let (trace_msg, emit_s, old_peer) = {
            let mut st = self.state.lock().unwrap();
            let Some(deadline) = st.pending_graceful_disconnect else {
                return;
            };
            if st.link_state != LinkState::Connected {
                st.pending_graceful_disconnect = None;
                return;
            }
            let pending_bytes = st.pending_data_tx_bytes_locked();
            let drained = pending_bytes == 0;
            let timed_out = now >= deadline;
            let hold_or_bulk = st.tx_hold
                || st.calibrating_tx
                || pending_bytes > GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES;
            if !drained && !timed_out && !hold_or_bulk {
                return;
            }
            let msg = if timed_out && !drained {
                Some("[L2] Graceful DISCONNECT flush timed out — sending DISCONNECT now".to_owned())
            } else if hold_or_bulk && !drained {
                Some(
                    "[L2] Graceful DISCONNECT flush canceled (TX hold/cal or bulk TX queued) — sending DISCONNECT now"
                        .to_owned(),
                )
            } else {
                None
            };
            let (e, op) = st.begin_disconnect_tx_locked(now, dial_hz);
            (msg, e, op)
        };
        self.clear_phy_peers(&old_peer);
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
        if emit_s {
            self.emit_state();
        }
    }

    fn handle_disconnect(&self, frame: &L2Frame) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut ignored_trace = None;
        let mut old_peer: Vec<String> = Vec::new();
        let mut emit_s = false;
        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state == LinkState::Idle
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                ignored_trace = Some(format!(
                    "[L2] Ignored DISCONNECT from {} (sid=0x{:04x}, active=0x{:04x})",
                    frame.src.format_call(),
                    frame.session_id,
                    st.session_id
                ));
            } else {
                // Holds Disconnecting until the final EOT ID goes out (see end_session_after_eot_locked).
                old_peer = st.end_session_after_eot_locked(self.clock.now(), 0.15, dial_hz);
                st.last_disconnect_reason = "peer_disconnect".to_owned();
                emit_s = true;
            }
        }
        self.clear_phy_peers(&old_peer);
        if let Some(m) = ignored_trace {
            self.trace(&m);
        }
        if emit_s {
            self.emit_state();
        }
    }

    /// Re-send a STREAM_RESUME abort the peer has not SACKed within `2 x ack_timeout_sec` of it
    /// leaving the control queue, up to [`MAX_ABORT_RETRIES`] times. The peer handles repeats
    /// idempotently (see `handle_stream_resume`).
    fn service_abort_retries(&self, now: MonoTime) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let mut st = self.state.lock().unwrap();
        if st.unacked_aborts.is_empty() {
            return;
        }
        if st.link_state != LinkState::Connected {
            st.unacked_aborts.clear();
            return;
        }
        // Do not re-queue a STREAM_RESUME abort while a data/control frame is in flight:
        // retransmitting it mid-exchange collides with the peer's returning SACK in half-duplex
        // (seen in the 2026-12-19 K5PO<->NT7S 15m log, 8-13 ms behind NT7S's SACKs).
        // This cannot starve retries during continuous traffic: `run_tick` handles the SACK
        // (clearing `in_flight`) before calling this, and only arms the next data frame later in
        // the same tick. Python `_service_abort_retries` mirrors this deferral.
        if st.in_flight.is_some() {
            return;
        }
        let timeout = Duration::from_secs_f64((st.ack_timeout_sec * 2.0).max(1.0));
        let mut resend = Vec::new();
        let queued: Vec<u16> = st
            .pending_control_tx
            .iter()
            .filter(|p| p.frame.ftype == FrameType::StreamResume)
            .map(|p| p.frame.seq)
            .collect();
        st.unacked_aborts.retain_mut(|u| {
            if queued.contains(&u.seq) {
                u.sent_at = None;
                return true;
            }
            let Some(sent) = u.sent_at else {
                u.sent_at = Some(now);
                return true;
            };
            if now.saturating_duration_since(sent) < timeout {
                return true;
            }
            if u.retries >= MAX_ABORT_RETRIES {
                return false;
            }
            u.retries += 1;
            u.sent_at = None;
            resend.push(u.frame.clone());
            true
        });
        for frame in resend {
            let ctrl_g = st.control_gear;
            let c_hz = st.session_carrier_hz;
            st.queue_control_tx_locked(frame, ctrl_g, c_hz, true, dial_hz);
        }
    }

    fn handle_stream_resume(&self, frame: &L2Frame, rx: &HarqRxResult) {
        let dial_hz = self.backend.cached_dial_freq_hz();
        let rx_off = frame
            .meta_get("rx_offset")
            .and_then(cbor_as_i64)
            .unwrap_or(0)
            .max(0) as u64;
        let is_abort = frame
            .meta_get("abort")
            .and_then(cbor_as_bool)
            .unwrap_or(false);
        let peer_side = frame
            .meta_get("side")
            .and_then(cbor_as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let peer_epoch = frame
            .meta_get("epoch")
            .and_then(cbor_as_i64)
            .map(|e| (e & 1) as u8);
        let mut completed_tx_transfers: Vec<(u8, u64, u64)> = Vec::new();
        let mut handled_in_daemon = false;
        let mut invalid_resume_trace: Option<String> = None;
        let mut abort_by: &'static str = "peer";
        let (ok, reply_slot, sess_id, abort_local_side) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if st.link_state != LinkState::Connected
                || st.peer_addr.as_ref() != Some(&frame.src)
                || !sess_ok
            {
                (false, USB_CARRIER_HZ as f64, 0, None)
            } else if is_abort && st.peer_abort_seqs.contains(&(frame.stream_id, frame.seq)) {
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort
                && peer_side == "tx"
                && peer_epoch.is_some_and(|next| {
                    st.streams.get(&frame.stream_id).is_some_and(|s| {
                        !s.rx_closed
                            && s.rx_epoch == next
                            && (s.rx_offset > 0 || !s.rx_ooo.is_empty())
                    })
                })
            {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort
                && peer_side == "tx"
                && peer_epoch.is_some_and(|next| {
                    st.streams.get(&frame.stream_id).is_some_and(|s| {
                        (s.rx_closed && s.rx_epoch == next ^ 1) || (!s.rx_closed && s.rx_epoch == next)
                    })
                })
            {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some("rx"))
            } else if is_abort
                && peer_side != "tx"
                && st.unacked_aborts.iter().any(|u| {
                    u.frame.stream_id == frame.stream_id
                        && u.frame.meta_get("side").and_then(cbor_as_str) == Some("tx")
                })
            {
                let pending = st
                    .unacked_aborts
                    .iter()
                    .find(|u| {
                        u.frame.stream_id == frame.stream_id
                            && u.frame.meta_get("side").and_then(cbor_as_str) == Some("tx")
                    })
                    .map(|u| u.frame.clone());
                if let Some(abort_frame) = pending {
                    let already_queued =
                        st.pending_control_tx.iter().any(|p| p.frame.seq == abort_frame.seq);
                    if !already_queued {
                        let ctrl_g = st.control_gear;
                        let c_hz = st.session_carrier_hz;
                        st.queue_control_tx_locked(abort_frame, ctrl_g, c_hz, true, dial_hz);
                    }
                }
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                (true, st.session_carrier_hz, st.session_id, Some(DUPLICATE_ABORT))
            } else if is_abort && peer_side == "tx" {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                let s = st.get_or_create_stream_locked(frame.stream_id);
                s.rx_offset = 0;
                s.rx_fin_offset = None;
                s.rx_ooo.clear();
                s.rx_closed = true;
                s.rx_aborted = true;
                s.rx_epoch = match peer_epoch {
                    Some(next) => next ^ 1,
                    None => s.rx_epoch,
                };
                (true, st.session_carrier_hz, st.session_id, Some("rx"))
            } else if is_abort {
                st.remember_peer_abort_locked(frame.stream_id, frame.seq);
                let s = st.get_or_create_stream_locked(frame.stream_id);
                s.tx_offset = rx_off;
                s.tx_acked_offset = rx_off;
                s.tx_buf.clear();
                s.tx_active_history.clear();
                s.tx_history_base = 0;
                s.tx_active_transfer_id = None;
                s.tx_closed = false;
                s.pending_transfers.clear();
                s.pending_open_opts = None;
                s.tx_epoch = match peer_epoch {
                    Some(next) => next,
                    None => (s.tx_epoch & 1) ^ 1,
                };
                st.purge_stream_tx_locked(frame.stream_id);
                (true, st.session_carrier_hz, st.session_id, Some("tx"))
            } else {
                // Non-abort STREAM_RESUME:
                // 1) If an active transfer is buffered in `tx_active_history`, rewind atomically
                //    inside the daemon so multiple attached clients never collide (#136).
                // 2) If `rx_off` is out of range for the active transfer (or pending transfers
                //    would be stranded), abort the out-of-sync TX queue explicitly (#136).
                // 3) Otherwise (no active transfer / cross-session disk resume), fire
                //    `on_stream_resume_req` for upper-layer callers.
                let has_active_hist = st
                    .streams
                    .get(&frame.stream_id)
                    .is_some_and(|s| !s.tx_active_history.is_empty());
                let has_pending_only = !has_active_hist
                    && st
                        .streams
                        .get(&frame.stream_id)
                        .is_some_and(|s| !s.pending_transfers.is_empty());
                if has_active_hist {
                    let (base, hist_len) = {
                        let s = &st.streams[&frame.stream_id];
                        (s.tx_history_base, s.tx_active_history.len() as u64)
                    };
                    if rx_off >= base && rx_off <= base.saturating_add(hist_len) {
                        let rel = (rx_off - base) as usize;
                        st.purge_stream_tx_locked(frame.stream_id);
                        {
                            let s = st.streams.get_mut(&frame.stream_id).unwrap();
                            s.tx_offset = rx_off;
                            s.tx_acked_offset = rx_off;
                            s.tx_buf = s.tx_active_history[rel..].to_vec();
                        }
                        completed_tx_transfers = st.collect_completed_tx_transfers_locked();
                        handled_in_daemon = true;
                        (true, st.session_carrier_hz, st.session_id, None)
                    } else {
                        invalid_resume_trace = Some(format!(
                            "[L2] Out-of-range STREAM_RESUME rx_offset={rx_off} on stream #{} (active range {base}..={}); aborting TX queue to avoid stranding queued transfers",
                            frame.stream_id,
                            base.saturating_add(hist_len)
                        ));
                        let next_epoch = {
                            let s = st.streams.get_mut(&frame.stream_id).unwrap();
                            s.tx_buf.clear();
                            s.tx_active_history.clear();
                            s.tx_history_base = 0;
                            s.tx_active_transfer_id = None;
                            s.pending_transfers.clear();
                            s.pending_open_opts = None;
                            s.tx_offset = 0;
                            s.tx_acked_offset = 0;
                            s.tx_closed = false;
                            s.tx_epoch = (s.tx_epoch & 1) ^ 1;
                            s.tx_epoch & 1
                        };
                        st.purge_stream_tx_locked(frame.stream_id);
                        if st
                            .peer_capabilities
                            .iter()
                            .any(|c| c == CAP_STREAM_ABORT)
                        {
                            if let Some(peer) = st.peer_addr.clone() {
                                let seq = st.alloc_seq();
                                let mut abort_f = L2Frame::new(
                                    FrameType::StreamResume,
                                    st.session_local_addr(),
                                    peer,
                                );
                                abort_f.seq = seq;
                                abort_f.stream_id = frame.stream_id;
                                abort_f.session_id = st.session_id;
                                abort_f.meta = vec![
                                    cbor_kv("rx_offset", CborValue::Integer(0.into())),
                                    cbor_kv("abort", CborValue::Bool(true)),
                                    cbor_kv("side", CborValue::Text("tx".to_owned())),
                                    cbor_kv("epoch", CborValue::Integer((next_epoch as i64).into())),
                                ];
                                let g = st.control_gear;
                                let slot = st.session_carrier_hz;
                                st.queue_control_tx_locked(
                                    abort_f.clone(),
                                    g,
                                    slot,
                                    true,
                                    dial_hz,
                                );
                                st.unacked_aborts.retain(|u| {
                                    !(u.frame.stream_id == frame.stream_id
                                        && u.frame.meta_get("side").and_then(cbor_as_str)
                                            == Some("tx"))
                                });
                                st.unacked_aborts.push(UnackedAbort {
                                    seq,
                                    frame: abort_f,
                                    sent_at: None,
                                    retries: 0,
                                });
                            }
                        }
                        abort_by = "local";
                        (true, st.session_carrier_hz, st.session_id, Some("tx"))
                    }
                } else if has_pending_only {
                    let s = st.streams.get_mut(&frame.stream_id).unwrap();
                    s.tx_buf.clear();
                    s.pending_transfers.clear();
                    s.pending_open_opts = None;
                    s.tx_offset = 0;
                    s.tx_acked_offset = 0;
                    s.tx_closed = false;
                    s.tx_epoch = (s.tx_epoch & 1) ^ 1;
                    st.purge_stream_tx_locked(frame.stream_id);
                    abort_by = "local";
                    (true, st.session_carrier_hz, st.session_id, Some("tx"))
                } else {
                    let s = st.get_or_create_stream_locked(frame.stream_id);
                    s.tx_offset = rx_off;
                    s.tx_acked_offset = rx_off;
                    s.tx_buf.clear();
                    s.tx_active_history.clear();
                    s.tx_history_base = rx_off;
                    s.tx_closed = false;
                    st.retry_subframes
                        .retain(|sf| sf.stream_id != frame.stream_id);
                    (true, st.session_carrier_hz, st.session_id, None)
                }
            }
        };
        if !ok {
            return;
        }
        if let Some(msg) = invalid_resume_trace {
            self.trace(&msg);
        }
        if abort_local_side == Some(DUPLICATE_ABORT) {
            self.trace(&format!(
                "[L2] Ignored duplicate stream #{} abort from {} (already applied)",
                frame.stream_id,
                frame.src.format_call()
            ));
        } else if let Some(local_side) = abort_local_side {
            let dir_lbl = if local_side == "tx" { "outgoing" } else { "incoming" };
            self.trace(&format!(
                "[L2] Aborted {dir_lbl} stream #{} ({}, by={abort_by})",
                frame.stream_id,
                port_name(frame.stream_id)
            ));
            let cb = self.callbacks.lock().unwrap().on_stream_abort.clone();
            if let Some(f) = cb {
                f(frame.stream_id, local_side.to_owned(), abort_by.to_owned());
            }
            self.emit_status();
        } else if handled_in_daemon {
            if !completed_tx_transfers.is_empty() {
                let cb = self.callbacks.lock().unwrap().on_stream_tx_done.clone();
                if let Some(f) = cb {
                    for (sid, tid, bytes) in completed_tx_transfers {
                        f(sid, tid, bytes);
                    }
                }
            }
            self.emit_status();
        } else {
            let cb = self.callbacks.lock().unwrap().on_stream_resume_req.clone();
            if let Some(f) = cb {
                f(frame.stream_id, rx_off);
            }
        }
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            None,
            0,
            false,
            false,
        );
    }

    fn handle_sack(&self, frame: &L2Frame) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let ack_seq = frame.meta_get("ack_seq").and_then(cbor_as_i64).unwrap_or(-1);
        let ok = frame.meta_get("ok").and_then(cbor_as_bool).unwrap_or(false);
        let next_rv = frame
            .meta_get("next_rv")
            .and_then(cbor_as_i64)
            .unwrap_or(0)
            .clamp(0, 3) as u8;
        let ack_bitmap = frame
            .meta_get("ack_bitmap")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as u16;
        let sub_count = frame
            .meta_get("sub_count")
            .and_then(cbor_as_i64)
            .unwrap_or(0) as usize;
        let peer_snr = frame.meta_get("snr").and_then(cbor_as_f64);
        let peer_evm = frame.meta_get("evm").and_then(cbor_as_f64);
        let rec_gear_str = frame.meta_get("rec_gear").and_then(cbor_as_str).map(ToOwned::to_owned);
        let rec_gear = rec_gear_str.as_deref().and_then(GearId::from_str_id);
        if let Some(raw_rg) = rec_gear_str.as_deref() {
            if !raw_rg.is_empty() && rec_gear.is_none() {
                self.trace(&format!(
                    "[L2] Ignoring unparseable SACK rec_gear={raw_rg:?} from {}",
                    frame.src.format_call()
                ));
            }
        }

        let mut dgram_ack_evt: Option<DgramAckInfo> = None;
        let mut tx_check_gear: Option<GearId> = None;
        let mut partial_trace: Option<String> = None;
        let mut narrow_switch_trace: Option<String> = None;
        let completed_tx_transfers: Vec<(u8, u64, u64)>;

        {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            if sess_ok && st.peer_addr.as_ref() == Some(&frame.src) {
                st.unacked_aborts.retain(|u| i64::from(u.seq) != ack_seq);
                // Compact binary SACK forces FLAG_NARROW=1 whenever rec_gear starts with 'N'
                // (including "N1" on a wide session's FLAG_WIDE_N1_BRIDGE dip!). Only treat a
                // SACK as proof of a 500 Hz narrow session when rec_gear is narrow-only
                // (N0, N1H, N2..N5) or when FLAG_NARROW=1 with rec_gear == G0 (#134).
                let sack_proves_narrow = rec_gear.is_some_and(is_narrow_only_gear)
                    || (frame.is_narrow() && rec_gear == Some(GearId::G0));
                let sack_proves_nv2 = rec_gear.is_some_and(is_narrow_v2_only_gear);
                if st.link_state == LinkState::Connected
                    && st.session_id != 0
                    && frame.session_id == st.session_id
                    && sack_proves_narrow
                    && !st.narrow_only
                {
                    st.session_forced_narrow = true;
                    st.narrow_only = true;
                    if sack_proves_nv2 {
                        st.peer_narrow_v2 = true;
                    }
                    let nv2 = st.peer_narrow_v2;
                    st.acm = st.new_narrow_acm_locked(nv2);
                    st.control_gear = GearId::N1;
                    narrow_switch_trace = Some(format!(
                        "[L2] Switched session to 500 Hz narrow on matching-session SACK (sid=0x{:04x})",
                        st.session_id
                    ));
                } else if st.link_state == LinkState::Connected
                    && st.session_id != 0
                    && frame.session_id == st.session_id
                    && st.narrow_only
                    && sack_proves_nv2
                    && !st.peer_narrow_v2
                {
                    st.peer_narrow_v2 = true;
                    st.acm.set_extended_narrow(true);
                } else if st.link_state == LinkState::Connected
                    && st.session_id != 0
                    && frame.session_id == st.session_id
                    && !st.narrow_only
                    && rec_gear == Some(GearId::G1H)
                    && !st.peer_wide_g1h
                {
                    st.peer_wide_g1h = true;
                    st.acm.set_extended_wide(true);
                }
            }
            let matches_inf = st.in_flight.as_ref().is_some_and(|inf| {
                inf.seq as i64 == ack_seq
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && sess_ok
            });
            if matches_inf {
                let inf = st.in_flight.clone().unwrap();
                // Normalize peer SNR/EVM across 400 Hz <-> 2500 Hz noise bandwidths whenever the
                // transmitted burst's bandwidth differs from the active ACM ladder (e.g. G0/N1
                // bridge inside a wide session, or a wide burst ACKed by a SHORT_SACK that just
                // switched this session into 500 Hz narrow mode, #134).
                let (acm_snr, acm_evm) = if !st.narrow_only && inf.gear_id.is_narrow() {
                    (
                        peer_snr.map(|s| s - NARROW_SNR_OFFSET_DB),
                        peer_evm.map(|e| e + NARROW_SNR_OFFSET_DB),
                    )
                } else if st.narrow_only && inf.gear_id.is_wide() {
                    (
                        peer_snr.map(|s| s + NARROW_SNR_OFFSET_DB),
                        peer_evm.map(|e| e - NARROW_SNR_OFFSET_DB),
                    )
                } else {
                    (peer_snr, peer_evm)
                };
                if acm_snr.is_some() {
                    st.outbound_report_at = Some(self.clock.now());
                }
                if ok {
                    let rv_used = if inf.attempts > 1 && !inf.had_harq_nack && inf.rv == 3 {
                        1
                    } else {
                        inf.rv
                    };
                    if !inf.subframes.is_empty() {
                        for sf in &inf.subframes {
                            if let Some(s) = st.streams.get_mut(&sf.stream_id) {
                                s.tx_acked_offset =
                                    s.tx_acked_offset.max(sf.stream_offset + sf.raw_data.len() as u64);
                            }
                        }
                    } else if inf.frame.ftype == FrameType::Data {
                        if let Some(s) = st.streams.get_mut(&inf.frame.stream_id) {
                            s.tx_acked_offset = s.tx_acked_offset.max(
                                inf.frame.stream_offset as u64 + inf.raw_payload_len as u64,
                            );
                        }
                    }
                    st.in_flight = None;
                    tx_check_gear = Some(inf.gear_id);
                    let prev_gear = st.acm.current_gear().gear_id;
                    let next_gear = st
                        .acm
                        .update_from_feedback(acm_snr, acm_evm, rec_gear, true, rv_used);
                    let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                    log_acm_step_locked(
                        self.logger.as_deref(),
                        &st.acm,
                        "sack_ack",
                        prev_gear,
                        next_gear,
                        rec_gear,
                        Some(inf.gear_id),
                        peer_cs.as_deref(),
                        true,
                        rv_used,
                        acm_snr,
                        acm_evm,
                        Some(inf.seq),
                        self.backend.cached_dial_freq_hz(),
                    );
                } else if inf.frame.ftype == FrameType::DataBurst
                    && sub_count == inf.subframes.len()
                    && ack_bitmap != 0
                {
                    let mut missing = Vec::new();
                    let mut acked_n = 0usize;
                    for (idx_sf, sf) in inf.subframes.into_iter().enumerate() {
                        if (ack_bitmap & (1u16 << idx_sf)) != 0 {
                            acked_n += 1;
                            if let Some(s) = st.streams.get_mut(&sf.stream_id) {
                                s.tx_acked_offset =
                                    s.tx_acked_offset.max(sf.stream_offset + sf.raw_data.len() as u64);
                            }
                        } else {
                            missing.push(sf);
                        }
                    }
                    let n_miss = missing.len();
                    if !missing.is_empty() {
                        missing.append(&mut st.retry_subframes);
                        st.retry_subframes = missing;
                    }
                    st.in_flight = None;
                    tx_check_gear = Some(inf.gear_id);
                    partial_trace = Some(format!(
                        "[L2] Partial SACK seq={ack_seq}: {acked_n}/{sub_count} subframes ACKed, retrying {n_miss} selectively"
                    ));
                    let prev_gear = st.acm.current_gear().gear_id;
                    let next_gear = st
                        .acm
                        .update_from_feedback(acm_snr, acm_evm, rec_gear, true, 1);
                    let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                    log_acm_step_locked(
                        self.logger.as_deref(),
                        &st.acm,
                        "sack_partial",
                        prev_gear,
                        next_gear,
                        rec_gear,
                        Some(inf.gear_id),
                        peer_cs.as_deref(),
                        true,
                        1,
                        acm_snr,
                        acm_evm,
                        Some(inf.seq),
                        self.backend.cached_dial_freq_hz(),
                    );
                } else if let Some(inf_mut) = st.in_flight.as_mut() {
                    let prev_rv = inf_mut.rv;
                    let inf_seq = inf_mut.seq;
                    let inf_gear = inf_mut.gear_id;
                    inf_mut.rv = next_rv;
                    inf_mut.peer_has_rv0 = inf_mut.rv >= 1;
                    inf_mut.had_harq_nack = true;
                    inf_mut.nack_ready = true;
                    // Intermediate HARQ NACK: update SNR/EVM EWMA and hold gear (rv_used=1) so the
                    // final ACK/failure applies the single intended downshift rather than downshifting
                    // repeatedly on every RV step of the same frame.
                    let prev_gear = st.acm.current_gear().gear_id;
                    let next_gear = if acm_snr.is_some() {
                        st.acm
                            .update_from_feedback(acm_snr, acm_evm, None, true, 1)
                    } else {
                        prev_gear
                    };
                    let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                    log_acm_step_locked(
                        self.logger.as_deref(),
                        &st.acm,
                        "sack_nack",
                        prev_gear,
                        next_gear,
                        rec_gear,
                        Some(inf_gear),
                        peer_cs.as_deref(),
                        false,
                        prev_rv,
                        acm_snr,
                        acm_evm,
                        Some(inf_seq),
                        self.backend.cached_dial_freq_hz(),
                    );
                }
            } else if ack_seq >= 0 {
                let seq_u16 = ack_seq as u16;
                if ok
                    && st.link_state == LinkState::Connected
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && sess_ok
                    && st.recent_rechunked_seqs.iter().any(|(s, _, _)| *s == seq_u16)
                {
                    if let Some(old_gear) = st.apply_late_rechunk_sack_locked(seq_u16) {
                        let (acm_snr, acm_evm) = if !st.narrow_only && old_gear.is_narrow() {
                            (
                                peer_snr.map(|s| s - NARROW_SNR_OFFSET_DB),
                                peer_evm.map(|e| e + NARROW_SNR_OFFSET_DB),
                            )
                        } else {
                            (peer_snr, peer_evm)
                        };
                        if acm_snr.is_some() {
                            st.outbound_report_at = Some(self.clock.now());
                        }
                        tx_check_gear = Some(old_gear);
                        let prev_gear = st.acm.current_gear().gear_id;
                        let next_gear =
                            st.acm.update_from_feedback(acm_snr, acm_evm, rec_gear, true, 1);
                        let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                        log_acm_step_locked(
                            self.logger.as_deref(),
                            &st.acm,
                            "sack_late_rechunk",
                            prev_gear,
                            next_gear,
                            rec_gear,
                            Some(old_gear),
                            peer_cs.as_deref(),
                            true,
                            1,
                            acm_snr,
                            acm_evm,
                            Some(seq_u16),
                            self.backend.cached_dial_freq_hz(),
                        );
                    }
                } else if frame.session_id == 0
                    && st
                        .recent_ack_req_dgrams
                        .get(&seq_u16)
                        .is_some_and(|(_, _, expected_dst)| {
                            expected_dst.broadcast || expected_dst.callsign == frame.src.callsign
                        })
                {
                    let (_, dgram_gear, _) = st.recent_ack_req_dgrams.remove(&seq_u16).unwrap();
                    st.pending_ack_dgrams.remove(&seq_u16);
                    st.pending_dgrams_tx
                        .retain(|d| !(d.frame.seq == seq_u16 && d.frame.is_ack_req()));
                    if ok {
                        tx_check_gear = Some(dgram_gear);
                    }
                    dgram_ack_evt = Some(DgramAckInfo {
                        src: frame.src.format_call(),
                        ack_seq: seq_u16,
                        ok,
                        snr_db: peer_snr,
                        evm_db: peer_evm,
                        rec_gear: rec_gear_str,
                    });
                } else if st.link_state == LinkState::Connected
                    && st.peer_addr.as_ref() == Some(&frame.src)
                    && sess_ok
                    && (peer_snr.is_some() || rec_gear.is_some())
                {
                    // The report is on our last SACK burst: put a narrow (G0/N1) SACK's SNR/EVM on
                    // the wide 2500-Hz ACM scale like the in-flight path does.
                    let sack_gear = st
                        .last_sent_sack
                        .as_ref()
                        .filter(|ls| ls.sack_seq == seq_u16)
                        .map(|ls| ls.gear_id);
                    let (fb_snr, fb_evm) =
                        if !st.narrow_only && sack_gear.is_some_and(GearId::is_narrow) {
                            (
                                peer_snr.map(|s| s - NARROW_SNR_OFFSET_DB),
                                peer_evm.map(|e| e + NARROW_SNR_OFFSET_DB),
                            )
                        } else {
                            (peer_snr, peer_evm)
                        };
                    if sack_gear.is_some() && fb_snr.is_some() && ok {
                        st.outbound_report_at = Some(self.clock.now());
                    }
                    let prev_gear = st.acm.current_gear().gear_id;
                    let rv_u = if ok { 0 } else { 3 };
                    let next_gear = if ok {
                        st.acm.update_from_feedback(
                            fb_snr,
                            fb_evm,
                            rec_gear,
                            true,
                            0,
                        )
                    } else {
                        // A failed control SACK (`!ok`, e.g. an optimistic G2 SACK in a QSB trough)
                        // must block further SACK upgrades and immediately retry at a robust control
                        // gear, without penalizing `consecutive_failures` or slamming outbound DATA
                        // straight down to G0.
                        st.sack_upgrade_blocked_at = Some(self.clock.now());
                        st.acm.observe_reverse_channel(fb_snr, fb_evm);
                        st.acm.current_gear().gear_id
                    };
                    let peer_cs = st.peer_addr.as_ref().map(|p| p.format_call());
                    log_acm_step_locked(
                        self.logger.as_deref(),
                        &st.acm,
                        "sack_reverse",
                        prev_gear,
                        next_gear,
                        rec_gear,
                        sack_gear,
                        peer_cs.as_deref(),
                        ok,
                        rv_u,
                        fb_snr,
                        fb_evm,
                        Some(seq_u16),
                        self.backend.cached_dial_freq_hz(),
                    );
                    // Asymmetric HF path (#39): if the peer NACKed our last SACK (e.g., we sent a
                    // G2 fast SACK over a QRP reverse path), immediately re-send that SACK at our
                    // robust control gear (G1/G0) instead of making the peer wait out ack_timeout.
                    if !ok {
                        let retry_info = st.last_sent_sack.as_mut().and_then(|ls| {
                            if ls.sack_seq == seq_u16 && !ls.retried {
                                ls.retried = true;
                                Some((ls.frame.clone(), ls.carrier_hz, ls.sess_bound))
                            } else {
                                None
                            }
                        });
                        if let Some((mut retry_frame, c_hz, s_bound)) = retry_info {
                            let fallback_gear = if rec_gear == Some(GearId::G0) {
                                GearId::G0
                            } else if rec_gear == Some(GearId::N0)
                                && st.peer_narrow_v2
                                && st.narrow_only
                            {
                                GearId::N0
                            } else {
                                st.control_gear
                            };
                            retry_frame.seq = st.alloc_seq();
                            st.queue_control_tx_locked(
                                retry_frame,
                                fallback_gear,
                                c_hz,
                                s_bound,
                                cached_dial,
                            );
                        }
                    }
                }
            }
            // After applying ACK / partial-ACK / NACK accounting above, never leave a wide
            // frame scheduled for HARQ retry once the session has switched to 500 Hz narrow.
            st.requeue_wide_in_flight_for_narrow_locked();
            completed_tx_transfers = st.collect_completed_tx_transfers_locked();
        }

        if !completed_tx_transfers.is_empty() {
            let cb = self.callbacks.lock().unwrap().on_stream_tx_done.clone();
            if let Some(f) = cb {
                for (sid, tid, bytes) in completed_tx_transfers {
                    f(sid, tid, bytes);
                }
            }
        }
        if let Some(m) = narrow_switch_trace {
            self.trace(&m);
        }
        if let Some(m) = partial_trace {
            self.trace(&m);
        }
        if let Some(g) = tx_check_gear {
            if peer_snr.is_some() || peer_evm.is_some() {
                let mut st = self.state.lock().unwrap();
                st.peer_report_seq = st.peer_report_seq.wrapping_add(1);
                st.last_peer_rx_snr_db = peer_snr;
                st.last_peer_rx_evm_db = peer_evm;
                st.last_peer_tx_gear = Some(g);
            }
            self.record_tx_quality(peer_evm, peer_snr, g, &frame.src.format_call());
        }
        if let Some(evt) = dgram_ack_evt {
            let cb = self.callbacks.lock().unwrap().on_dgram_ack.clone();
            if let Some(f) = cb {
                f(evt);
            }
        }
        self.emit_status();
    }

    /// If a 500 Hz narrow responder receives a wide-only (`G1`–`G7`) frame from its connected
    /// caller, the caller missed our `CONN_ACK` and promoted implicitly on an ambiguous `N1` frame
    /// (#134). Re-emit `CONN_ACK` (rate-limited) so the caller hydrates narrow mode + capabilities.
    fn maybe_reemit_narrow_conn_ack_on_wide_rx(&self, frame: &L2Frame, rx: &HarqRxResult) {
        let Some(rx_gear) = rx.header.as_ref().map(|h| h.gear_id) else {
            return;
        };
        if !rx_gear.is_wide() {
            return;
        }
        let cached_dial = self.backend.cached_dial_freq_hz();
        let now = self.clock.now();
        let trace_msg: Option<String> = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id != 0 && frame.session_id == st.session_id;
            let cooled_down = st
                .last_conn_ack_reemit_at
                .is_none_or(|t| now.saturating_duration_since(t).as_secs_f64() >= 10.0);
            let already_queued = st
                .pending_control_tx
                .iter()
                .any(|c| c.frame.ftype == FrameType::ConnAck);
            if st.link_state == LinkState::Connected
                && st.narrow_only
                && st.connect_originator == "remote"
                && st.peer_addr.as_ref() == Some(&frame.src)
                && sess_ok
                && cooled_down
                && !already_queued
            {
                st.last_conn_ack_reemit_at = Some(now);
                let (reply_gear, rec_gear) =
                    st.reply_and_rec_gear_ext_locked(rx, true, GearId::N1, st.peer_narrow_v2);
                let peer_rec = st.rec_gear_for_peer_locked(rec_gear, true, st.peer_narrow_v2, false);
                let comp_vals: Vec<CborValue> = supported_comp_names()
                    .into_iter()
                    .map(|s| CborValue::Text(s.to_owned()))
                    .collect();
                let cap_vals: Vec<CborValue> = st
                    .capabilities
                    .iter()
                    .map(|s| CborValue::Text(s.clone()))
                    .collect();
                let seq = st.alloc_seq();
                let ack_seq = st.last_connect_seq.unwrap_or(0);
                let mut reply =
                    L2Frame::new(FrameType::ConnAck, st.session_local_addr(), frame.src.clone());
                reply.seq = seq;
                reply.session_id = st.session_id;
                reply.flags = FrameFlags {
                    eot_id: true,
                    narrow: true,
                    ..Default::default()
                }
                .to_u8()
                    | FLAG_WIDE_N1_BRIDGE
                    | FLAG_STREAM_ABORT_CAP
                    | FLAG_NARROW_V2
                    | FLAG_WIDE_G1H
                    | if self.backend.supports_fast_turn() {
                        FLAG_FAST_TURN
                    } else {
                        0
                    };
                reply.meta = vec![
                    cbor_kv("ack_seq", CborValue::Integer((ack_seq as i64).into())),
                    cbor_kv("snr", CborValue::Integer((rx.est_snr_db.round() as i64).into())),
                    cbor_kv("evm", CborValue::Integer((rx.evm_db.round() as i64).into())),
                    cbor_kv("rec_gear", CborValue::Text(peer_rec.as_str().to_owned())),
                    cbor_kv("comp", CborValue::Array(comp_vals)),
                    cbor_kv("caps", CborValue::Array(cap_vals)),
                ];
                let sess_c = st.session_carrier_hz;
                st.queue_control_tx_locked(reply, reply_gear, sess_c, true, cached_dial);
                Some(format!(
                    "[L2] Heard wide {} from {} in 500 Hz session — re-sending CONN_ACK (sid=0x{:04x})",
                    rx_gear.as_str(),
                    frame.src.format_call(),
                    st.session_id
                ))
            } else {
                None
            }
        };
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
    }

    fn handle_data(&self, frame: &L2Frame, rx: &HarqRxResult, pkt: &RxBurstPacket) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let (ok, reply_slot, sess_id, trace_msg, force_robust, promoted, aborted_early) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            // Issue #110: if CONN_ACK was lost (QSB, collision, or slow peer T/R unkey), a valid
            // DATA frame from our target peer carrying our exact non-zero session_id proves the
            // peer accepted CONNECT (e.g., Winlink RMS immediately sending its B2F banner).
            let can_promote = st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && st.session_id != 0
                && frame.session_id == st.session_id;
            if !can_promote
                && (st.link_state != LinkState::Connected
                    || st.peer_addr.as_ref() != Some(&frame.src)
                    || !sess_ok)
            {
                let tr = Self::maybe_reply_stale_disconnect_locked(&mut st, self.clock.now(), frame, rx, pkt, cached_dial);
                (false, USB_CARRIER_HZ as f64, 0, tr, false, false, false)
            } else {
                let mut promo_trace = None;
                // On DATA, flag bit 0x80 is FLAG_TX_EPOCH, NOT FLAG_NARROW (#134). Infer
                // 500 Hz mode strictly from narrow-only L1 header gears (N0, N1H, N2..N5)
                // both on implicit promotion and if already CONNECTED after an ambiguous N1 DATA.
                let rx_gear = rx.header.as_ref().map(|h| h.gear_id);
                let narrow_from_gear = rx_gear.is_some_and(is_narrow_only_gear);
                let nv2_from_gear = rx_gear.is_some_and(is_narrow_v2_only_gear);
                if can_promote {
                    st.in_flight = None;
                    st.link_state = LinkState::Connected;
                    promo_trace = Some(format!(
                        "[L2] Implicitly completed CONNECT with {} on matching-session DATA (sid=0x{:04x}); CONN_ACK was missed",
                        frame.src.format_call(),
                        st.session_id
                    ));
                }
                if narrow_from_gear && !st.narrow_only {
                    st.session_forced_narrow = true;
                    st.narrow_only = true;
                    if nv2_from_gear {
                        st.peer_narrow_v2 = true;
                    }
                    let nv2 = st.peer_narrow_v2;
                    st.acm = st.new_narrow_acm_locked(nv2);
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    st.control_gear = GearId::N1;
                    st.requeue_wide_in_flight_for_narrow_locked();
                } else if st.narrow_only && nv2_from_gear && !st.peer_narrow_v2 {
                    st.peer_narrow_v2 = true;
                    st.acm.set_extended_narrow(true);
                    st.last_ml_decision = None;
                } else if !st.narrow_only && rx_gear == Some(GearId::G1H) && !st.peer_wide_g1h {
                    st.peer_wide_g1h = true;
                    st.acm.set_extended_wide(true);
                } else if can_promote && st.narrow_only && !st.peer_narrow_v2 {
                    st.acm.set_extended_narrow(false);
                }
                let is_dup = st.last_data_ack_seq == Some(frame.seq);
                if is_dup
                    && st
                        .last_sent_sack
                        .as_ref()
                        .is_some_and(|ls| matches!(ls.gear_id, GearId::G2 | GearId::N2 | GearId::N3))
                    && st.acm.snr_ewma_db.is_none()
                {
                    let cg = st.control_gear;
                    st.acm.set_gear(cg);
                }
                // If this DATA belongs to an aborted RX epoch (our initial abort frame was lost or
                // collided), re-emit STREAM_RESUME(abort) instead of SACKing ok=true into /dev/null.
                let aborted_next = st.streams.get(&frame.stream_id).and_then(|s| {
                    (s.rx_closed
                        && s.rx_aborted
                        && (frame.tx_epoch() & 1) == (s.rx_epoch & 1))
                        .then_some((s.rx_epoch & 1) ^ 1)
                });
                if let Some(next_ep) = aborted_next {
                    st.sack_yield_until = None;
                    st.queue_rx_abort_reply_locked(frame.stream_id, next_ep, cached_dial);
                    (true, st.session_carrier_hz, st.session_id, promo_trace, false, can_promote, true)
                } else {
                    st.last_data_ack_seq = Some(frame.seq);
                    // Ignore/clear reverse-SACK hint on HARQ retries (`rx.rv > 0`): frozen wire_bytes
                    // may carry a stale pre-fade hint from RV0.
                    st.peer_sack_hint = if rx.rv == 0 { frame.rv() } else { 0 };
                    (true, st.session_carrier_hz, st.session_id, promo_trace, is_dup, can_promote, false)
                }
            }
        };
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
        if !ok {
            return;
        }
        // Emit CONNECTED state before delivering stream bytes (or returning on an aborted stream)
        // so Winlink / Pat / UI clients always observe CONNECTED cleanly.
        if promoted {
            self.emit_state();
        }
        if aborted_early {
            return;
        }
        let session_narrow = self.state.lock().unwrap().narrow_only;
        let rx_gear_max_subs = rx
            .header
            .as_ref()
            .map(|h| crate::acm::gear_profile_for_mode(h.gear_id, session_narrow).max_subframes)
            .unwrap_or(1);
        // On multi-subframe gears (G1..G7, N0..N5), a sender with more queued bulk data packs a
        // DATA_BURST rather than a single DATA frame — so a single DATA frame (e.g. Winlink B2F
        // Banner, FS Y, FF, FQ) is end-of-turn and must not stall the responder for post_sack_yield.
        let expect_followup = !frame.is_urgent() && !frame.is_fin() && rx_gear_max_subs <= 1;
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            None,
            0,
            force_robust,
            expect_followup,
        );
        self.maybe_reemit_narrow_conn_ack_on_wide_rx(frame, rx);
        let delivered = {
            let mut st = self.state.lock().unwrap();
            st.deliver_stream_subframe_locked(
                frame.seq,
                -1,
                frame.stream_id,
                frame.stream_offset as u64,
                &frame.payload,
                frame.comp_alg(),
                frame.is_fin(),
                frame.is_urgent(),
                frame.tx_epoch(),
            )
        };
        self.flush_deferred_traces();
        let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
        if let Some(f) = cb {
            for (sid, off, chunk, fin) in delivered {
                f(sid, off, chunk, fin);
            }
        }
        self.emit_status();
    }

    fn handle_data_burst(&self, frame: &L2Frame, rx: &HarqRxResult, pkt: &RxBurstPacket) {
        let cached_dial = self.backend.cached_dial_freq_hz();
        let (ok, reply_slot, sess_id, trace_msg, force_robust, has_aborted_sub, promoted, aborted_early) = {
            let mut st = self.state.lock().unwrap();
            let sess_ok = st.session_id == 0 || frame.session_id == st.session_id;
            let can_promote = st.link_state == LinkState::Connecting
                && st.peer_addr.as_ref() == Some(&frame.src)
                && st.session_id != 0
                && frame.session_id == st.session_id;
            if !can_promote
                && (st.link_state != LinkState::Connected
                    || st.peer_addr.as_ref() != Some(&frame.src)
                    || !sess_ok)
            {
                let tr = Self::maybe_reply_stale_disconnect_locked(&mut st, self.clock.now(), frame, rx, pkt, cached_dial);
                (false, USB_CARRIER_HZ as f64, 0, tr, false, false, false, false)
            } else {
                let mut promo_trace = None;
                // On DATA_BURST, top-level flags carry FLAG_NARROW (tx_epoch lives per
                // subframe), and narrow-only L1 gears (N0, N1H, N2..N5) also prove 500 Hz mode (#134).
                let rx_gear = rx.header.as_ref().map(|h| h.gear_id);
                let narrow_from_gear = rx_gear.is_some_and(is_narrow_only_gear);
                let nv2_from_gear = rx_gear.is_some_and(is_narrow_v2_only_gear);
                if can_promote {
                    st.in_flight = None;
                    st.link_state = LinkState::Connected;
                    promo_trace = Some(format!(
                        "[L2] Implicitly completed CONNECT with {} on matching-session DATA_BURST (sid=0x{:04x}); CONN_ACK was missed",
                        frame.src.format_call(),
                        st.session_id
                    ));
                }
                if (frame.is_narrow() || narrow_from_gear) && !st.narrow_only {
                    st.session_forced_narrow = true;
                    st.narrow_only = true;
                    if nv2_from_gear {
                        st.peer_narrow_v2 = true;
                    }
                    let nv2 = st.peer_narrow_v2;
                    st.acm = st.new_narrow_acm_locked(nv2);
                    st.rx_channel_tracker.reset();
                    st.last_ml_decision = None;
                    st.control_gear = GearId::N1;
                    st.requeue_wide_in_flight_for_narrow_locked();
                } else if st.narrow_only && nv2_from_gear && !st.peer_narrow_v2 {
                    st.peer_narrow_v2 = true;
                    st.acm.set_extended_narrow(true);
                    st.last_ml_decision = None;
                } else if !st.narrow_only && rx_gear == Some(GearId::G1H) && !st.peer_wide_g1h {
                    st.peer_wide_g1h = true;
                    st.acm.set_extended_wide(true);
                } else if can_promote && st.narrow_only && !st.peer_narrow_v2 {
                    st.acm.set_extended_narrow(false);
                }
                let mut aborted_streams: Vec<(u8, u8)> = Vec::new();
                let mut non_aborted_count = 0usize;
                for sf in &frame.subframes {
                    let ab = st.streams.get(&sf.stream_id).and_then(|s| {
                        (s.rx_closed
                            && s.rx_aborted
                            && (sf.tx_epoch() & 1) == (s.rx_epoch & 1))
                            .then_some((s.rx_epoch & 1) ^ 1)
                    });
                    if let Some(next_ep) = ab {
                        if !aborted_streams.iter().any(|(sid, _)| *sid == sf.stream_id) {
                            aborted_streams.push((sf.stream_id, next_ep));
                        }
                    } else {
                        non_aborted_count += 1;
                    }
                }
                if !aborted_streams.is_empty() && non_aborted_count == 0 {
                    // Pure aborted-stream burst: re-emit STREAM_RESUME(abort) instead of SACKing
                    // ok=true so the sender halts within one burst even after fade/collision.
                    st.sack_yield_until = None;
                    for (sid, next_ep) in aborted_streams {
                        st.queue_rx_abort_reply_locked(sid, next_ep, cached_dial);
                    }
                    (true, st.session_carrier_hz, st.session_id, promo_trace, false, true, can_promote, true)
                } else {
                    let had_aborted = !aborted_streams.is_empty();
                    for (sid, next_ep) in aborted_streams {
                        st.queue_rx_abort_reply_locked(sid, next_ep, cached_dial);
                    }
                    let is_dup = st.last_data_ack_seq == Some(frame.seq);
                    if is_dup
                        && st.last_sent_sack.as_ref().is_some_and(|ls| {
                            matches!(ls.gear_id, GearId::G2 | GearId::N2 | GearId::N3)
                        })
                        && st.acm.snr_ewma_db.is_none()
                    {
                        let cg = st.control_gear;
                        st.acm.set_gear(cg);
                    }
                    st.last_data_ack_seq = Some(frame.seq);
                    // Ignore/clear reverse-SACK hint on HARQ retries (`rx.rv > 0`): frozen wire_bytes
                    // may carry a stale pre-fade hint from RV0.
                    st.peer_sack_hint = if rx.rv == 0 { frame.rv() } else { 0 };
                    (true, st.session_carrier_hz, st.session_id, promo_trace, is_dup, had_aborted, can_promote, false)
                }
            }
        };
        if let Some(m) = trace_msg {
            self.trace(&m);
        }
        if !ok {
            return;
        }
        if promoted {
            self.emit_state();
        }
        if aborted_early {
            return;
        }
        let n_subs = frame.subframes.len();
        let full_bm = if n_subs > 0 {
            ((1u32 << n_subs) - 1) as u16
        } else {
            0
        };
        let any_fin = frame.subframes.iter().any(SubFrame::is_fin);
        let session_narrow = self.state.lock().unwrap().narrow_only;
        let rx_base_max_subs = rx
            .header
            .as_ref()
            .map(|h| crate::acm::gear_profile_for_mode(h.gear_id, session_narrow).max_subframes)
            .unwrap_or(1);
        // Only arm post_sack_yield when the peer sent a full burst (`n_subs >= base max_subframes`),
        // indicating more bulk chunks remain queued; a partial tail burst (such as the final B2F
        // upload burst where Winlink never sets FIN) lets the responder reply immediately.
        let expect_followup = !any_fin && !has_aborted_sub && n_subs >= rx_base_max_subs;
        self.send_sack(
            frame.src.clone(),
            frame.seq,
            true,
            0,
            rx,
            None,
            reply_slot,
            sess_id,
            Some(full_bm),
            n_subs as u8,
            force_robust,
            expect_followup,
        );
        self.maybe_reemit_narrow_conn_ack_on_wide_rx(frame, rx);
        if !expect_followup {
            self.state.lock().unwrap().sack_yield_until = None;
        }
        let mut delivered_b = Vec::new();
        {
            let mut st = self.state.lock().unwrap();
            for (sub_i, sf) in frame.subframes.iter().enumerate() {
                delivered_b.extend(st.deliver_stream_subframe_locked(
                    frame.seq,
                    sub_i as i16,
                    sf.stream_id,
                    sf.stream_offset as u64,
                    &sf.payload,
                    sf.comp_alg(),
                    sf.is_fin(),
                    sf.is_urgent(),
                    sf.tx_epoch(),
                ));
            }
        }
        self.flush_deferred_traces();
        let cb = self.callbacks.lock().unwrap().on_stream_data.clone();
        if let Some(f) = cb {
            for (sid, off, chunk, fin) in delivered_b {
                f(sid, off, chunk, fin);
            }
        }
        self.emit_status();
    }
}

// ---------------------------------------------------------------------------
// Small pure helpers
// ---------------------------------------------------------------------------

fn insert_rx_channel_fields(m: &mut JsonMap<String, JsonValue>, rx: &HarqRxResult) {
    if !rx.ch_h_profile_db.is_empty() {
        // Widen through f64 rounding: serde_json stores f32 as `f as f64`, which would log
        // `-1.2000000476837158` instead of Python's `-1.2`.
        let prof: Vec<f64> = rx
            .ch_h_profile_db
            .iter()
            .map(|&v| (f64::from(v) * 10.0).round() / 10.0)
            .collect();
        m.insert("h_profile_db".to_owned(), json!(prof));
    }
    m.insert("doppler_hz".to_owned(), json!(round2(rx.est_doppler_hz)));
    m.insert("blanked_frac".to_owned(), json!(round4(rx.blanked_fraction)));
    m.insert("cw_notched_bins".to_owned(), json!(rx.cw_notched_bins));
    m.insert("cw_notched".to_owned(), json!(rx.cw_notched_bins > 0));
    if rx.est_noise_var.is_finite() && rx.est_noise_var > 0.0 {
        m.insert("noise_var".to_owned(), json!(rx.est_noise_var));
    }
}

#[allow(clippy::too_many_arguments)]
fn log_acm_step_locked(
    logger: Option<&FieldTrialLogger>,
    acm: &AcmController,
    trigger: &str,
    prev_gear: GearId,
    next_gear: GearId,
    peer_rec_gear: Option<GearId>,
    tx_gear: Option<GearId>,
    peer: Option<&str>,
    acked: bool,
    rv_used: u8,
    rx_snr_db: Option<f64>,
    rx_evm_db: Option<f64>,
    seq: Option<u16>,
    dial_freq_hz: Option<f64>,
) {
    log_acm_step_with_ml_locked(
        logger,
        acm,
        trigger,
        prev_gear,
        next_gear,
        peer_rec_gear,
        tx_gear,
        peer,
        acked,
        rv_used,
        rx_snr_db,
        rx_evm_db,
        seq,
        dial_freq_hz,
        None,
    );
}

#[allow(clippy::too_many_arguments)]
fn log_acm_step_with_ml_locked(
    logger: Option<&FieldTrialLogger>,
    acm: &AcmController,
    trigger: &str,
    prev_gear: GearId,
    next_gear: GearId,
    peer_rec_gear: Option<GearId>,
    tx_gear: Option<GearId>,
    peer: Option<&str>,
    acked: bool,
    rv_used: u8,
    rx_snr_db: Option<f64>,
    rx_evm_db: Option<f64>,
    seq: Option<u16>,
    dial_freq_hz: Option<f64>,
    ml_decision: Option<MlAcmDecision>,
) {
    let Some(l) = logger else {
        return;
    };
    let ladder = acm.ladder();
    let min_gear = ladder[acm.min_idx].gear_id;
    let max_gear = ladder[acm.max_idx].gear_id;
    let mut m = JsonMap::new();
    m.insert("trigger".to_owned(), json!(trigger));
    m.insert("prev_gear".to_owned(), json!(prev_gear.as_str()));
    m.insert("next_gear".to_owned(), json!(next_gear.as_str()));
    if let Some(r) = peer_rec_gear {
        m.insert("peer_rec_gear".to_owned(), json!(r.as_str()));
    }
    if let Some(tg) = tx_gear {
        m.insert("tx_gear".to_owned(), json!(tg.as_str()));
    }
    m.insert("min_gear".to_owned(), json!(min_gear.as_str()));
    m.insert("max_gear".to_owned(), json!(max_gear.as_str()));
    if let Some(p) = peer.filter(|s| !s.is_empty()) {
        m.insert("peer".to_owned(), json!(p));
    }
    m.insert("acked".to_owned(), json!(acked));
    m.insert("rv_used".to_owned(), json!(rv_used));
    if let Some(s) = rx_snr_db.filter(|v| v.is_finite()) {
        m.insert("rx_snr_db".to_owned(), json!(round2(s)));
    }
    if let Some(e) = rx_evm_db.filter(|v| v.is_finite()) {
        m.insert("rx_evm_db".to_owned(), json!(round2(e)));
    }
    if let Some(s) = acm.snr_ewma_db.filter(|v| v.is_finite()) {
        m.insert("snr_ewma_db".to_owned(), json!(round2(s)));
    }
    if let Some(e) = acm.evm_ewma_db.filter(|v| v.is_finite()) {
        m.insert("evm_ewma_db".to_owned(), json!(round2(e)));
    }
    m.insert("consecutive_rv0".to_owned(), json!(acm.consecutive_rv0_acks));
    m.insert("consecutive_fail".to_owned(), json!(acm.consecutive_failures));
    m.insert("narrow_only".to_owned(), json!(acm.narrow_only));
    m.insert("acm_mode".to_owned(), json!(acm.mode.as_str()));
    if acm.mode != AcmMode::Classic {
        m.insert("ml_model_ver".to_owned(), json!(ML_ACM_MODEL_VERSION));
        if let Some(ml_dec) = ml_decision {
            m.insert("ml_rec_gear".to_owned(), json!(ml_dec.rec_gear.as_str()));
            m.insert("ml_p_rv0".to_owned(), json!(round3(f64::from(ml_dec.p_rv0))));
            m.insert("ml_p_rv01".to_owned(), json!(round3(f64::from(ml_dec.p_rv01))));
        }
    }
    if let Some(q) = seq {
        m.insert("seq".to_owned(), json!(q));
    }
    if let Some(d) = dial_hz_opt(dial_freq_hz) {
        m.insert("dial_freq_hz".to_owned(), json!(d));
    }
    l.log_event("acm_step", m);
}

fn dial_hz_opt(dial_freq_hz: Option<f64>) -> Option<i64> {
    dial_freq_hz
        .filter(|&f| f.is_finite() && f > 0.0)
        .map(|f| f.round() as i64)
}

#[allow(clippy::too_many_arguments)]
fn check_drop_condition(
    now: MonoTime,
    held_since: Option<MonoTime>,
    ctx_dial_hz: Option<f64>,
    dial: Option<f64>,
    ctx_narrow: bool,
    cur_narrow: bool,
    ctx_ignore_busy: bool,
    cur_ignore: bool,
    timeout: f64,
    tx_hold: bool,
    max_hold_sec: Option<f64>,
) -> Option<(&'static str, String)> {
    if let Some(since) = held_since {
        let held = now.saturating_duration_since(since).as_secs_f64();
        if timeout > 0.0 && held >= timeout {
            let reason = if !tx_hold {
                format!("channel stayed busy {timeout:.0} s")
            } else {
                format!("TX Hold / busy for {timeout:.0} s")
            };
            return Some(("expired", reason));
        }
        if let Some(cap) = max_hold_sec {
            if held >= cap {
                return Some((
                    "expired",
                    format!("DISCONNECT held {cap:.0} s; session closed locally"),
                ));
            }
        }
    }
    if let (Some(c_dial), Some(cur_dial)) = (ctx_dial_hz, dial) {
        if (cur_dial - c_dial).abs() >= 100.0 {
            return Some((
                "canceled",
                format!(
                    "frequency changed ({:.4} -> {:.4} MHz)",
                    c_dial / 1e6,
                    cur_dial / 1e6
                ),
            ));
        }
    }
    if ctx_narrow != cur_narrow {
        return Some(("canceled", "mode changed (wide/narrow)".to_owned()));
    }
    if ctx_ignore_busy && !cur_ignore {
        return Some(("canceled", "BUSY override turned off".to_owned()));
    }
    None
}

fn normalize_tx_expire(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        0.0
    } else {
        value.max(1.0)
    }
}

fn port_name(stream_id: u8) -> String {
    match StreamId::from_u8(stream_id) {
        Some(StreamId::RawCq) => "RAW_CQ".to_owned(),
        Some(StreamId::Chat) => "CHAT".to_owned(),
        Some(StreamId::File) => "FILE".to_owned(),
        Some(StreamId::Bbs) => "BBS".to_owned(),
        Some(StreamId::Image) => "IMAGE".to_owned(),
        Some(StreamId::Winlink) => "WINLINK".to_owned(),
        Some(StreamId::Voice) => "VOICE".to_owned(),
        Some(StreamId::Telemetry) => "TELEMETRY".to_owned(),
        Some(StreamId::IpGateway) => "IP_GATEWAY".to_owned(),
        Some(StreamId::Dtn) => "DTN".to_owned(),
        Some(StreamId::Qso) => "QSO".to_owned(),
        Some(StreamId::Aprs) => "APRS".to_owned(),
        Some(StreamId::Kiss) => "KISS".to_owned(),
        Some(StreamId::Bulletin) => "BULLETIN".to_owned(),
        Some(StreamId::Relay) => "RELAY".to_owned(),
        Some(StreamId::Extended) => "EXTENDED".to_owned(),
        None => format!("port {stream_id}"),
    }
}

/// Error from [`OpenHFLinkEngine::propose_qsy_detailed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsyProposeError {
    pub message: String,
    /// Resending with `confirmed = true` would pass (cross-band or bandplan advisory).
    pub needs_confirm: bool,
}

/// Peer frames that prove the peer is on the target frequency *and* has finished its own QSY
/// handshake. QSY control frames are handled by the handshake itself; ID/connect-setup frames
/// can be sent regardless of QSY state (periodic § 97.119 ID, a peer re-dialing after a reset),
/// so they are not evidence.
fn is_qsy_commit_evidence(ft: FrameType) -> bool {
    !matches!(
        ft,
        FrameType::QsyReq
            | FrameType::QsyAck
            | FrameType::Disconnect
            | FrameType::IdFrame
            | FrameType::Connect
            | FrameType::ConnAck
            | FrameType::ConnBusy
    )
}

fn ftype_name(ft: FrameType) -> &'static str {
    match ft {
        FrameType::Connect => "CONNECT",
        FrameType::ConnAck => "CONN_ACK",
        FrameType::Data => "DATA",
        FrameType::Sack => "SACK",
        FrameType::StreamResume => "STREAM_RESUME",
        FrameType::Dgram => "DGRAM",
        FrameType::IdFrame => "ID_FRAME",
        FrameType::Disconnect => "DISCONNECT",
        FrameType::ConnBusy => "CONN_BUSY",
        FrameType::DataBurst => "DATA_BURST",
        FrameType::QsyReq => "QSY_REQ",
        FrameType::QsyAck => "QSY_ACK",
    }
}

fn control_kind(frame: &L2Frame) -> String {
    format!("CTRL/{}", ftype_name(frame.ftype))
}

/// The peer's CONNECT / CONN_ACK `caps` list, plus [`CAP_STREAM_ABORT`] when the header carries
/// [`FLAG_STREAM_ABORT_CAP`].
fn peer_caps_with_flags(frame: &L2Frame) -> Vec<String> {
    let mut caps = meta_string_list(frame, "caps");
    if frame.flags & FLAG_STREAM_ABORT_CAP != 0 && !caps.iter().any(|c| c == CAP_STREAM_ABORT) {
        caps.push(CAP_STREAM_ABORT.to_owned());
    }
    if frame.flags & FLAG_NARROW_V2 != 0 && !caps.iter().any(|c| c == CAP_NARROW_V2) {
        caps.push(CAP_NARROW_V2.to_owned());
    }
    if frame.flags & FLAG_FAST_TURN != 0 && !caps.iter().any(|c| c == CAP_FAST_TURN) {
        caps.push(CAP_FAST_TURN.to_owned());
    }
    if frame.flags & FLAG_WIDE_G1H != 0 && !caps.iter().any(|c| c == CAP_WIDE_G1H) {
        caps.push(CAP_WIDE_G1H.to_owned());
    }
    caps
}

fn meta_string_list(frame: &L2Frame, key: &str) -> Vec<String> {
    match frame.meta_get(key) {
        Some(CborValue::Array(arr)) => arr
            .iter()
            .filter_map(|v| cbor_as_str(v).map(ToOwned::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn beacon_caps_names(caps: u8) -> Vec<String> {
    use ohf_proto::beacon_caps;
    const TABLE: &[(u8, &str)] = &[
        (beacon_caps::QRP, "QRP"),
        (beacon_caps::POTA, "POTA"),
        (beacon_caps::SOTA, "SOTA"),
        (beacon_caps::IGATE, "IGATE"),
        (beacon_caps::BBS, "BBS"),
        (beacon_caps::WINLINK, "WINLINK"),
        (beacon_caps::WIDE, "WIDE"),
        (beacon_caps::SPOTTER, "SPOTTER"),
    ];
    TABLE
        .iter()
        .filter(|&&(mask, _)| (caps & mask) != 0)
        .map(|&(_, name)| name.to_owned())
        .collect()
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::SimChannelHub;
    use ohf_phy::BurstHeader;

    #[test]
    fn rx_channel_fields_log_h_profile_without_f32_noise() {
        let rx = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 15.0,
            evm_db: -20.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.5,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.3,
            ch_h_profile_db: vec![-1.2, 0.1, 0.0, 2.7],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let mut m = JsonMap::new();
        insert_rx_channel_fields(&mut m, &rx);
        let text = serde_json::to_string(&m["h_profile_db"]).unwrap();
        assert_eq!(text, "[-1.2,0.1,0.0,2.7]");
    }

    fn make_engine(callsign: &str, unattended: bool) -> (OpenHFLinkEngine, Arc<crate::backend::SimRigBackend>) {
        let hub = SimChannelHub::new();
        let rig = hub.attach(callsign);
        rig.set_cat_freq(Some(14_105_000.0), true);
        let mut cfg = EngineConfig::new(callsign);
        cfg.unattended = unattended;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new(cfg, rig.clone(), None, None).unwrap();
        (eng, rig)
    }

    #[test]
    fn stream_abort_gates_on_peer_cap_carries_epoch_and_strips_mixed_burst_pr81() {
        let (eng, _rig) = make_engine("NT7S", false);
        // The capability rides on a CONNECT / CONN_ACK header bit (no extra handshake bytes).
        let mut hello = L2Frame::new(
            FrameType::Connect,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        assert!(!peer_caps_with_flags(&hello).iter().any(|c| c == CAP_STREAM_ABORT));
        hello.flags |= FLAG_STREAM_ABORT_CAP;
        assert!(peer_caps_with_flags(&hello).iter().any(|c| c == CAP_STREAM_ABORT));
        assert!(
            !eng.get_status().capabilities.iter().any(|c| c == CAP_STREAM_ABORT),
            "the string capability must not grow the CONNECT meta"
        );
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x1234;
            st.peer_capabilities = vec!["chat".into(), "file".into(), "qso".into()];
        }
        // An older peer reads the abort as a resume request: refuse instead of desyncing it.
        let err = eng.abort_stream(2, "tx").unwrap_err();
        assert!(err.contains("older version"), "{err}");
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        {
            let mut st = eng.core.state.lock().unwrap();
            st.peer_capabilities.push(CAP_STREAM_ABORT.to_owned());
            // A mixed chat + file DATA_BURST is in flight when the file is aborted.
            let sub = |sid: u8, off: u64| SubframeState {
                stream_id: sid,
                stream_offset: off,
                raw_data: vec![sid; 8],
                was_fin: false,
                urgent: sid == 1,
                epoch: 0,
            };
            let local = st.session_local_addr();
            let peer = st.peer_addr.clone().unwrap();
            let mut frame = L2Frame::new(FrameType::DataBurst, local, peer);
            frame.stream_id = 1;
            st.set_in_flight_locked(frame, GearId::G4, 0, Vec::new(), false, Some(vec![sub(1, 0), sub(2, 4096)]));
            st.retry_subframes = vec![sub(2, 8192), sub(1, 8)];
        }
        assert!(eng.abort_stream(2, "tx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_none(), "the burst carrying aborted file data must not be retransmitted");
            let left: Vec<(u8, u64)> = st.retry_subframes.iter().map(|sf| (sf.stream_id, sf.stream_offset)).collect();
            assert_eq!(left, vec![(1, 0), (1, 8)], "chat subframes survive, file subframes are gone");
            let ctl = st.pending_control_tx.last().expect("abort frame queued");
            assert_eq!(ctl.frame.ftype, FrameType::StreamResume);
            let ep = ctl.frame.meta_get("epoch").and_then(cbor_as_i64);
            assert_eq!(ep, Some(i64::from(st.streams[&2].tx_epoch)), "abort carries the next TX epoch");
        }

        // Local RX abort: close on the aborted epoch and tell the peer to restart on the other one.
        {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.open_stream_locked(2, "", true, false, 0);
            s.rx_epoch = 1;
            s.rx_closed = false;
            s.rx_offset = 4096;
        }
        assert!(eng.abort_stream(2, "rx").unwrap());
        let st = eng.core.state.lock().unwrap();
        assert!(st.streams[&2].rx_closed, "late bursts of the aborted file must be dropped");
        assert_eq!(st.streams[&2].rx_epoch, 1);
        let ep = st.pending_control_tx.last().unwrap().frame.meta_get("epoch").and_then(cbor_as_i64);
        assert_eq!(ep, Some(0));
    }

    #[test]
    fn stream_abort_no_double_flip_preserves_flags_and_reemits_on_lost_rx_abort_pr81() {
        let (eng, _rig) = make_engine("NT7S", false);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x5678;
            st.peer_capabilities = vec!["chat".into(), "file".into(), CAP_STREAM_ABORT.into()];

            // 1. Final-burst / 1-burst file already drained from tx_buf into in_flight:
            //    `tx_closed == true && tx_buf.is_empty()` with `tx_epoch == 0`.
            let s2 = st.open_stream_locked(2, "file", false, false, 0);
            s2.tx_offset = 512;
            s2.tx_acked_offset = 0;
            s2.tx_closed = true;
            s2.tx_epoch = 0;
            assert!(s2.tx_buf.is_empty());
            let mut f = L2Frame::new(FrameType::Data, st.session_local_addr(), st.peer_addr.clone().unwrap());
            f.stream_id = 2;
            f.flags = 0; // tx_epoch = 0
            st.set_in_flight_locked(f, GearId::G4, 512, vec![0xAA; 512], true, None);

            // Stream #1 (Chat) has urgent=true
            st.open_stream_locked(1, "chat", true, true, 0);
        }

        // Finding #1a: TX abort must flip tx_epoch ONCE (0 -> 1), NOT double-flip back to 0,
        // and preserve `compressible = false` on Stream #2.
        assert!(eng.abort_stream(2, "tx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            let s2 = &st.streams[&2];
            assert_eq!(s2.tx_epoch, 1, "single epoch flip 0->1, never double-flipped back to 0");
            assert!(!s2.compressible, "abort must not overwrite stream compressible flag");
            let ctl = st.pending_control_tx.last().expect("TX abort queued");
            assert_eq!(ctl.frame.meta_get("epoch").and_then(cbor_as_i64), Some(1));
        }

        // Finding #1b: RX abort on Stream #2 while a new local TX burst is finishing must NOT touch
        // local TX state, and aborting Stream #1 must preserve `urgent = true`.
        {
            let mut st = eng.core.state.lock().unwrap();
            let s2 = st.streams.get_mut(&2).unwrap();
            s2.tx_offset = 256;
            s2.tx_acked_offset = 0;
            s2.tx_closed = true;
            s2.tx_epoch = 1;
            s2.rx_epoch = 0;
            s2.rx_offset = 1024;
            s2.rx_closed = false;
            st.pending_control_tx.clear();
        }
        assert!(eng.abort_stream(2, "rx").unwrap());
        {
            let st = eng.core.state.lock().unwrap();
            let s2 = &st.streams[&2];
            assert_eq!(s2.tx_offset, 256, "RX abort must not wipe local TX offset");
            assert!(s2.tx_closed, "RX abort must not clear local tx_closed");
            assert_eq!(s2.tx_epoch, 1, "RX abort must not flip local tx_epoch");
            assert!(s2.rx_closed && s2.rx_aborted && s2.rx_epoch == 0);
        }
        eng.abort_stream(1, "tx").unwrap();
        assert!(
            eng.core.state.lock().unwrap().streams[&1].urgent,
            "aborting Stream #1 must preserve urgent=true"
        );

        // Finding #2: Simulate lost initial RX abort frame; when peer keeps transmitting DATA on
        // the aborted epoch (0), engine re-emits STREAM_RESUME(abort) instead of SACKing ok=true!
        {
            let mut st = eng.core.state.lock().unwrap();
            st.pending_control_tx.clear();
        }
        let mut stale_data = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        stale_data.seq = 42;
        stale_data.session_id = 0x5678;
        stale_data.stream_id = 2;
        stale_data.stream_offset = 1024;
        stale_data.flags = 0; // tx_epoch = 0 (aborted epoch!)
        stale_data.payload = vec![0xBB; 64];
        let tx_phy = HarqPhyModem::new(8);
        let wire = pack_l2_frame(&stale_data).unwrap();
        let tx = tx_phy
            .encode_harq_burst(&wire, GearId::G4, "K5PO", 42, 0, 1500.0, DEFAULT_PEAK_DBFS)
            .unwrap();
        let pkt = RxBurstPacket::from_baseband(tx.baseband_iq, 1500.0, ohf_phy::DecodeMode::Wide);
        eng.core.handle_rx_packet(pkt);
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            let f = &st.pending_control_tx[0].frame;
            assert_eq!(f.ftype, FrameType::StreamResume, "must re-emit STREAM_RESUME, not SACK ok=true");
            assert_eq!(f.meta_get("abort").and_then(cbor_as_bool), Some(true));
            assert_eq!(f.meta_get("side").and_then(cbor_as_str), Some("rx"));
            assert_eq!(f.meta_get("epoch").and_then(cbor_as_i64), Some(1));
        }
    }

    /// Encode `frame` as a real G4 burst from K5PO and feed it through the RX path.
    fn inject_from_k5po(eng: &OpenHFLinkEngine, frame: &L2Frame) {
        let wire = pack_l2_frame(frame).unwrap();
        let tx = HarqPhyModem::new(8)
            .encode_harq_burst(&wire, GearId::G4, "K5PO", frame.seq, 0, 1500.0, DEFAULT_PEAK_DBFS)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
    }

    fn k5po_frame(ftype: FrameType, seq: u16, stream_id: u8) -> L2Frame {
        let mut f = L2Frame::new(
            ftype,
            CallsignAddress::parse("K5PO").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        f.seq = seq;
        f.session_id = 0x4242;
        f.stream_id = stream_id;
        f
    }

    fn abort_frame(seq: u16, side: &str, epoch: i64) -> L2Frame {
        let mut f = k5po_frame(FrameType::StreamResume, seq, 2);
        f.meta = vec![
            cbor_kv("rx_offset", CborValue::Integer(0.into())),
            cbor_kv("abort", CborValue::Bool(true)),
            cbor_kv("side", CborValue::Text(side.to_owned())),
            cbor_kv("epoch", CborValue::Integer(epoch.into())),
        ];
        f
    }

    /// Review of 4c5287a: stale `rx_aborted`, duplicate / stale aborts wiping the next file, and
    /// lost abort frames.
    #[test]
    fn abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let mut cfg = EngineConfig::new("NT7S");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        let aborts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let ab = Arc::clone(&aborts);
        eng.set_callbacks(EngineCallbacks {
            on_stream_abort: Some(Arc::new(move |_sid, side, by| ab.lock().unwrap().push((side, by)))),
            ..Default::default()
        });
        let connect = |eng: &OpenHFLinkEngine| {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5PO").unwrap());
            st.session_id = 0x4242;
            st.peer_capabilities = vec![CAP_STREAM_ABORT.into()];
        };
        connect(&eng);

        // 1. A local RX abort, then the link drops and comes back: the reset clears `rx_aborted`.
        eng.core.state.lock().unwrap().open_stream_locked(2, "", true, false, 0).rx_offset = 512;
        eng.abort_stream(2, "rx").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].rx_aborted);
            st.reset_session_state_locked(false);
            assert!(!st.streams[&2].rx_aborted, "session reset must clear rx_aborted");
            assert!(st.unacked_aborts.is_empty(), "session reset must drop pending abort retries");
            // Even if a stale flag survived, completing a transfer (FIN) must clear it.
            st.streams.get_mut(&2).unwrap().rx_aborted = true;
            st.pending_control_tx.clear();
        }
        connect(&eng);
        let mut fin = k5po_frame(FrameType::Data, 300, 2);
        fin.flags = FrameFlags { fin: true, ..Default::default() }.to_u8();
        fin.payload = b"whole file".to_vec();
        inject_from_k5po(&eng, &fin);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].rx_closed && !st.streams[&2].rx_aborted, "FIN must clear rx_aborted");
            st.pending_control_tx.clear();
        }
        // Our FIN SACK was lost: the retransmitted final burst gets a SACK, never an abort.
        let mut fin_again = fin.clone();
        fin_again.seq = 301;
        inject_from_k5po(&eng, &fin_again);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(
                !st.pending_control_tx.iter().any(|p| p.frame.ftype == FrameType::StreamResume),
                "a completed file must never be answered with an abort"
            );
        }

        // 2. The peer's RX abort is applied once; a re-send of it (same seq, our SACK lost) must not
        //    wipe the next file we queued in between.
        eng.core.state.lock().unwrap().streams.get_mut(&2).unwrap().tx_buf = b"aborted".to_vec();
        aborts.lock().unwrap().clear();
        inject_from_k5po(&eng, &abort_frame(310, "rx", 1));
        assert_eq!(aborts.lock().unwrap().len(), 1, "the first copy is applied");
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].tx_buf.is_empty());
            let s = st.streams.get_mut(&2).unwrap();
            s.tx_closed = true;
            s.tx_buf = b"next file".to_vec();
            st.pending_control_tx.clear();
        }
        inject_from_k5po(&eng, &abort_frame(310, "rx", 1));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].tx_buf.len(), 9, "re-sent RX abort must not wipe the next file");
            assert_eq!(aborts.lock().unwrap().len(), 1, "re-sent abort must not reach the UI again");
            assert!(
                st.pending_control_tx.iter().any(|p| p.frame.ftype == FrameType::Sack),
                "the re-send is still SACKed so the peer stops retrying"
            );
        }

        // 3. A TX abort whose "next" epoch we are already receiving on resets nothing AND must not
        //    fire `on_stream_abort` (which would make `AutoFileReceiver` wipe the active next file).
        aborts.lock().unwrap().clear();
        {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.streams.get_mut(&2).unwrap();
            s.rx_closed = false;
            s.rx_aborted = false;
            s.rx_epoch = 1;
            s.rx_offset = 2048;
        }
        inject_from_k5po(&eng, &abort_frame(311, "tx", 1));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].rx_offset, 2048, "TX abort must not reset the peer's next file");
            assert!(!st.streams[&2].rx_closed);
            assert!(
                aborts.lock().unwrap().is_empty(),
                "stale TX abort must not fire on_stream_abort while already receiving the next file"
            );
        }

        // 3b. Re-emitting an RX abort on late data reuses the tracked `unacked_aborts` seq (so a
        //     SACK stops retries instead of leaving a different-seq retry dangling), and receiving
        //     data on the new epoch also clears the pending RX abort retry.
        eng.abort_stream(2, "rx").unwrap();
        let rx_abort_seq = {
            let mut st = eng.core.state.lock().unwrap();
            let seq = st
                .unacked_aborts
                .iter()
                .find(|u| u.frame.stream_id == 2 && u.frame.meta_get("side").and_then(cbor_as_str) == Some("rx"))
                .expect("RX abort tracked")
                .seq;
            st.pending_control_tx.clear(); // simulate lost initial abort
            seq
        };
        let mut late_data = k5po_frame(FrameType::Data, 314, 2);
        late_data.flags = FrameFlags { tx_epoch: 1, ..Default::default() }.to_u8();
        late_data.payload = b"late burst".to_vec();
        inject_from_k5po(&eng, &late_data);
        {
            let st = eng.core.state.lock().unwrap();
            let reply = st
                .pending_control_tx
                .iter()
                .find(|p| p.frame.ftype == FrameType::StreamResume)
                .expect("RX abort re-emitted on late data");
            assert_eq!(
                reply.frame.seq, rx_abort_seq,
                "re-emitted RX abort must reuse tracked seq so peer SACK clears unacked_aborts"
            );
        }
        let mut next_ep_data = k5po_frame(FrameType::Data, 315, 2);
        next_ep_data.flags = FrameFlags { tx_epoch: 0, ..Default::default() }.to_u8();
        next_ep_data.payload = b"next epoch".to_vec();
        inject_from_k5po(&eng, &next_ep_data);
        assert!(
            eng.core.state.lock().unwrap().unacked_aborts.is_empty(),
            "receiving data on the new epoch proves peer moved on and clears RX abort retries"
        );

        // 4. Our TX abort is re-sent until SACKed; a stale RX abort arriving meanwhile re-sends ours
        //    instead of wiping what we queued since.
        let seq = {
            eng.abort_stream(2, "tx").unwrap();
            let mut st = eng.core.state.lock().unwrap();
            let seq = st.unacked_aborts.last().expect("abort tracked").seq;
            st.pending_control_tx.clear(); // "transmitted"
            st.streams.get_mut(&2).unwrap().tx_buf = b"queued after abort".to_vec();
            seq
        };
        eng.core.service_abort_retries(clock.now()); // notes the send time
        clock.advance(Duration::from_secs(9));
        eng.core.service_abort_retries(clock.now());
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.pending_control_tx.iter().any(|p| p.frame.seq == seq), "lost abort is re-sent");
            st.pending_control_tx.clear();
        }
        let next_tx = eng.core.state.lock().unwrap().streams[&2].tx_epoch & 1;
        inject_from_k5po(&eng, &abort_frame(312, "rx", i64::from(next_tx ^ 1)));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.streams[&2].tx_buf.len(), 18, "stale RX abort must not wipe the queued file");
            assert!(st.pending_control_tx.iter().any(|p| p.frame.seq == seq), "our abort is re-sent at once");
        }
        let mut sack = k5po_frame(FrameType::Sack, 313, 0);
        sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(i64::from(seq).into())),
            cbor_kv("ok", CborValue::Bool(true)),
        ];
        inject_from_k5po(&eng, &sack);
        assert!(eng.core.state.lock().unwrap().unacked_aborts.is_empty(), "SACK stops the retries");

        // 5. A repeat abort with nothing sent since keeps the epoch, so it duplicates the first one
        //    (a lost first copy must not make the second look like the peer's "next" epoch).
        let epoch_before = {
            let mut st = eng.core.state.lock().unwrap();
            let s = st.streams.get_mut(&2).unwrap();
            s.tx_buf.clear();
            s.tx_closed = false;
            s.tx_epoch & 1
        };
        eng.abort_stream(2, "tx").unwrap();
        let st = eng.core.state.lock().unwrap();
        assert_eq!(st.streams[&2].tx_epoch & 1, epoch_before, "idle repeat abort must not flip the epoch");
        let sent = st.unacked_aborts.last().unwrap();
        assert_eq!(
            sent.frame.meta_get("epoch").and_then(cbor_as_i64),
            Some(i64::from(epoch_before))
        );
    }

    #[test]
    fn set_narrow_slots_refuses_to_drop_live_session_slot_issue_69() {
        let (eng, rig) = make_engine("NT7S", false);
        let slots: Vec<f64> = ohf_proto::DEFAULT_NARROW_SLOTS_HZ.iter().map(|&f| f as f64).collect();
        assert_eq!(eng.set_narrow_slots_hz(&slots).unwrap().len(), 4);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.session_carrier_hz = 600.0;
        }
        // Disabling, or a list without 600 Hz, would deafen the session: refused, slots unchanged.
        assert!(eng.set_narrow_slots_hz(&[]).is_err());
        assert!(eng.set_narrow_slots_hz(&[1150.0, 1700.0]).is_err());
        assert_eq!(rig.get_narrow_slots_hz().len(), 4);
        // Keeping the session's slot is fine.
        assert_eq!(eng.set_narrow_slots_hz(&[600.0, 1700.0]).unwrap(), vec![600.0, 1700.0]);
        // A 1500 Hz session is always covered by the single-carrier detector.
        eng.core.state.lock().unwrap().session_carrier_hz = 1500.0;
        assert!(eng.set_narrow_slots_hz(&[]).unwrap().is_empty());
        // Once idle, anything goes.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Idle;
            st.session_carrier_hz = 600.0;
        }
        assert!(eng.set_narrow_slots_hz(&[]).is_ok());
    }

    #[test]
    fn normalize_tx_expire_treats_zero_negative_nan_inf_as_never_and_clamps_subsecond() {
        assert_eq!(normalize_tx_expire(0.0), 0.0);
        assert_eq!(normalize_tx_expire(-5.0), 0.0);
        assert_eq!(normalize_tx_expire(f64::NAN), 0.0);
        assert_eq!(normalize_tx_expire(f64::INFINITY), 0.0);
        assert_eq!(normalize_tx_expire(f64::NEG_INFINITY), 0.0);
        assert_eq!(normalize_tx_expire(0.2), 1.0);
        assert_eq!(normalize_tx_expire(30.0), 30.0);
    }

    #[test]
    fn unattended_stale_disconnect_survives_busy_hold_longer_than_10s() {
        let (gw, rig) = make_engine("W7AW-10", true);
        // 14.070 MHz is outside § 97.221(b) wide ACDS; only <=500 Hz interrogation replies are legal.
        rig.set_cat_freq(Some(14_070_000.0), true);

        let mut stale_data = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("NT7S").unwrap(),
            CallsignAddress::parse("W7AW-10").unwrap(),
        );
        stale_data.seq = 55;
        stale_data.stream_id = 1;
        stale_data.session_id = 0x3344;
        stale_data.payload = b"stale".to_vec();
        let wire = pack_l2_frame(&stale_data).unwrap();
        let rx = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: 1,
                payload_len: wire.len() as u16,
                callsign: "NT7S".to_owned(),
                seq_num: 55,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: wire,
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 15.0,
            evm_db: -20.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pkt = RxBurstPacket::from_baseband(Vec::new(), 1500.0, ohf_phy::DecodeMode::Auto);

        rig.set_busy(true);
        {
            let now_test = gw.core.clock.now();
            let mut st = gw.core.state.lock().unwrap();
            st.last_disconnected_session = Some(("NT7S".to_owned(), 0x3344, now_test));
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                now_test,
                &stale_data,
                &rx,
                &pkt,
                Some(14_070_000.0),
            );
            assert!(msg.is_some());
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(st.pending_control_tx[0].is_interrogation_reply);
            // Backdate both stale_disc_reply_mono and held_since by 15 s (> old 10 s timer, < 30 s max hold)
            let past = now_test - Duration::from_secs(15);
            st.stale_disc_reply_mono = Some(past);
            st.pending_control_tx[0].held_since = Some(past);
        }

        // Channel clears -> flag-based stale DISCONNECT must transmit cleanly with 0 regulatory blocks
        rig.set_busy(false);
        gw.run_tick(Duration::from_millis(5));
        assert_eq!(gw.get_status().regulatory_blocks, 0);
        assert_eq!(rig.tx_burst_count(), 1);
        assert!(gw.core.state.lock().unwrap().pending_control_tx.is_empty());
    }

    #[test]
    fn disconnect_held_by_busy_expires_at_max_hold_even_when_auto_expire_disabled() {
        let (eng, rig) = make_engine("NT7S", false);
        // 1. Connecting disconnect stays LBT-gated and expires at DISCONNECT_MAX_HOLD_SEC (5 s)
        //    even when tx_expire_sec = 0.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connecting;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 0x1234;
            st.tx_expire_sec = 0.0; // auto-expire OFF
        }
        rig.set_busy(true);
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);

        // First service stamps held_since; backdate it past DISCONNECT_MAX_HOLD_SEC (5 s)
        let now_test = eng.core.clock.now();
        eng.core.service_tx_queue(now_test, true);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(!st.pending_control_tx[0].session_bound);
            st.pending_control_tx[0].held_since =
                Some(now_test - Duration::from_secs_f64(DISCONNECT_MAX_HOLD_SEC + 1.0));
        }
        eng.core.service_tx_queue(now_test, true);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        // 2. Connected disconnect is session-bound (bypasses passive passband BUSY) but if held
        //    by an active incoming OHF burst, it still expires at DISCONNECT_MAX_HOLD_SEC.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 0x5678;
            st.tx_expire_sec = 0.0;
        }
        rig.set_burst_active(true);
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.service_tx_queue(now_test, true);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(st.pending_control_tx[0].session_bound);
            st.pending_control_tx[0].held_since =
                Some(now_test - Duration::from_secs_f64(DISCONNECT_MAX_HOLD_SEC + 1.0));
        }
        eng.core.service_tx_queue(now_test, true);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());
    }

    #[test]
    fn dropped_id_frame_keeps_id_timer_armed_and_schedules_retry() {
        let (eng, rig) = make_engine("NT7S", false);
        eng.force_periodic_id_due();
        rig.set_busy(true);
        eng.send_station_id("DE NT7S");
        eng.core.service_tx_queue(eng.core.clock.now(), true);
        // Cancel the queued ID_FRAME via QSY
        rig.set_cat_freq(Some(7_102_000.0), true);
        eng.core.service_tx_queue(eng.core.clock.now(), true);

        let st = eng.core.state.lock().unwrap();
        assert!(st.pending_control_tx.is_empty());
        assert!(st.id_tracker.id_due_eot(), "dropped ID_FRAME must not clear tx_since_last_id");
        assert!(st.id_retry_after.is_some(), "dropped ID_FRAME must arm retry backoff");
    }

    #[test]
    fn solo_streams_never_share_data_burst_and_urgent_preempts_bulk() {
        let (eng, _rig) = make_engine("NT7S", false);
        let mut st = eng.core.state.lock().unwrap();
        st.link_state = LinkState::Connected;
        st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
        st.session_id = 0x2222;
        st.acm = AcmController::new(GearId::G4, GearId::G0, GearId::G7, true, false, 0.35);

        // Queue bulk File (Stream #2) + Voice solo stream (Stream #6) + Urgent Chat (Stream #1)
        st.open_stream_locked(StreamId::File as u8, "file", false, false, 0)
            .tx_buf
            .extend_from_slice(&[b'F'; 200]);
        st.open_stream_locked(StreamId::Voice as u8, "voice", false, false, 0)
            .tx_buf
            .extend_from_slice(&[b'V'; 200]);
        st.open_stream_locked(StreamId::Chat as u8, "chat", false, true, 0)
            .tx_buf
            .extend_from_slice(b"URGENT");

        // 1. URGENT Chat goes out first as a single DATA frame
        let (f1, _, subs1) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(f1.ftype, FrameType::Data);
        assert_eq!(f1.stream_id, StreamId::Chat as u8);
        assert_eq!(subs1.len(), 1);

        // 2. Bulk File goes out alone without mixing Voice (solo stream) into the same burst
        let (f2, _, subs2) = st.pick_next_data_frame_locked().unwrap();
        assert!(subs2.iter().all(|s| s.stream_id == StreamId::File as u8));
        assert_eq!(f2.stream_id, StreamId::File as u8);

        // 3. Voice goes out in its own burst
        let (f3, _, subs3) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(f3.stream_id, StreamId::Voice as u8);
        assert_eq!(subs3.len(), 1);
    }

    #[test]
    fn rechunk_splits_oversized_in_flight_data_for_lower_gear() {
        let (eng, _rig) = make_engine("NT7S", false);
        let mut st = eng.core.state.lock().unwrap();
        st.link_state = LinkState::Connected;
        st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
        st.session_id = 0x3333;
        st.acm = AcmController::new(GearId::G4, GearId::G0, GearId::G7, true, false, 0.35);

        let data: Vec<u8> = (0..300).map(|i| (i & 0xFF) as u8).collect();
        st.open_stream_locked(StreamId::File as u8, "file", false, false, 0)
            .tx_buf
            .extend_from_slice(&data);
        let (f, g, subs) = st.pick_next_data_frame_locked().unwrap();
        assert_eq!(g, GearId::G4);
        assert_eq!(subs[0].raw_data.len(), 300);
        st.set_in_flight_locked(f, g, 0, Vec::new(), false, Some(subs));

        // Step down to G0 and re-chunk
        let g0_chunk = crate::acm::gear_profile(GearId::G0).max_chunk_bytes;
        st.acm.set_gear(GearId::G0);
        assert!(st.rechunk_in_flight_for_current_gear_locked());
        let inf = st.in_flight.as_ref().unwrap();
        assert_eq!(inf.gear_id, GearId::G0);
        assert_eq!(inf.subframes.len(), 1);
        assert_eq!(inf.subframes[0].raw_data.len(), g0_chunk);
        assert_eq!(inf.subframes[0].stream_offset, 0);
        // Remaining bytes stay queued at exact offset `g0_chunk`
        assert_eq!(st.retry_subframes.len(), 1);
        assert_eq!(st.retry_subframes[0].stream_offset, g0_chunk as u64);
        assert_eq!(st.retry_subframes[0].raw_data.len(), 300 - g0_chunk);
    }

    #[test]
    fn rx_ooo_and_heard_maps_enforce_memory_caps_and_bad_sack_rec_gear_is_logged() {
        let (eng, _rig) = make_engine("W7AW", false);
        let traces = Arc::new(Mutex::new(Vec::<String>::new()));
        let tr_c = Arc::clone(&traces);
        eng.set_callbacks(EngineCallbacks {
            on_trace: Some(Arc::new(move |s| tr_c.lock().unwrap().push(s))),
            ..Default::default()
        });

        // 1. rx_ooo per-stream cap
        let chunk = vec![0x5Au8; 8192];
        let n_chunks = (MAX_RX_OOO_BYTES_PER_STREAM / chunk.len()) + 12;
        {
            let mut st = eng.core.state.lock().unwrap();
            for i in 0..n_chunks {
                st.deliver_stream_subframe_locked(
                    (i + 1) as u16,
                    -1,
                    2,
                    1000 + (i * chunk.len()) as u64,
                    &chunk,
                    COMP_NONE,
                    false,
                    false,
                    0,
                );
            }
            let total: usize = st.streams[&2].rx_ooo.values().map(Vec::len).sum();
            assert!(total <= MAX_RX_OOO_BYTES_PER_STREAM);
        }
        // Chunks dropped by the cap were already SACKed: each drop must reach the trace callback
        eng.core.flush_deferred_traces();
        let n_dropped = traces
            .lock()
            .unwrap()
            .iter()
            .filter(|t| t.contains("Stream #2 out-of-order buffer full"))
            .count();
        assert_eq!(n_dropped, n_chunks - MAX_RX_OOO_BYTES_PER_STREAM / chunk.len());
        assert!(eng.core.state.lock().unwrap().deferred_traces.is_empty());

        // 2. heard map cap
        let rx_dummy = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 12.0,
            evm_db: -18.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 1.0,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pkt_dummy = RxBurstPacket::from_baseband(Vec::new(), 1500.0, ohf_phy::DecodeMode::Auto);
        for i in 0..(MAX_HEARD_STATIONS + 25) {
            eng.core.record_heard_and_spot(
                &format!("W1A{i:03}"),
                &rx_dummy,
                &pkt_dummy,
                "BEACON",
                "",
                "",
                None,
                0,
                None,
                false,
            );
        }
        assert!(eng.core.state.lock().unwrap().heard.len() <= MAX_HEARD_STATIONS);

        // 3. Unparseable SACK rec_gear ("N7") is logged safely
        let mut bad_sack = L2Frame::new(
            FrameType::Sack,
            CallsignAddress::parse("NT7S").unwrap(),
            CallsignAddress::parse("W7AW").unwrap(),
        );
        bad_sack.seq = 12;
        bad_sack.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        bad_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("rec_gear", CborValue::Text("N7".to_owned())),
        ];
        eng.core.handle_sack(&bad_sack);
        assert!(traces
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.contains("unparseable SACK rec_gear=\"N7\"")));
    }

    #[test]
    fn beacon_caps_names_matches_python_bitmask() {
        assert_eq!(beacon_caps_names(0x00), Vec::<String>::new());
        assert_eq!(beacon_caps_names(ohf_proto::beacon_caps::WIDE), vec!["WIDE"]);
        assert_eq!(
            beacon_caps_names(0xFF),
            vec!["QRP", "POTA", "SOTA", "IGATE", "BBS", "WINLINK", "WIDE", "SPOTTER"]
        );
    }

    #[test]
    fn ssid_peer_receives_harq_nack_on_crc_fail_and_clears_entries() {
        let (eng, _rig) = make_engine("NT7S-2", false);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-1").unwrap());
            st.session_id = 0x1234;
            st.session_carrier_hz = 1500.0;
        }
        // Encode a real G5 burst from NT7S-1 (with SSID) and corrupt its payload symbols so
        // the header decodes cleanly (`hdr.callsign == "NT7S-1"`) while payload CRC fails.
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let mut frame = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("NT7S-1").unwrap(),
            CallsignAddress::parse("NT7S-2").unwrap(),
        );
        frame.seq = 47482;
        frame.session_id = 0x1234;
        frame.payload = vec![0x5Au8; 600];
        let wire = pack_l2_frame(&frame).unwrap();
        let tx_burst = tx_phy
            .encode_harq_burst(&wire, GearId::G5, "NT7S-1", 47482, 0, 1500.0, 0.0)
            .unwrap();
        let mut tx_bb = tx_burst.baseband_iq;
        // Zero out the last 40% of the burst (payload region) while leaving preamble/header intact
        // so the header decodes cleanly while payload CRC fails.
        let cut = (tx_bb.len() * 6) / 10;
        for s in &mut tx_bb[cut..] {
            *s = num_complex::Complex64::new(0.0, 0.0);
        }
        let pkt = RxBurstPacket::from_baseband(tx_bb, 1500.0, ohf_phy::DecodeMode::Wide);
        eng.core.handle_rx_packet(pkt);

        // NT7S-2 MUST have queued a NACK SACK (ok=false, next_rv=1) to NT7S-1!
        let sack = {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.pending_control_tx.len(),
                1,
                "expected HARQ NACK SACK to be queued for SSID peer NT7S-1"
            );
            st.pending_control_tx[0].frame.clone()
        };
        assert_eq!(sack.ftype, FrameType::Sack);
        assert_eq!(sack.dst.format_call(), "NT7S-1");
        assert_eq!(sack.meta_get("ack_seq").and_then(cbor_as_i64), Some(47482));
        assert_eq!(sack.meta_get("ok").and_then(cbor_as_bool), Some(false));
        assert_eq!(sack.meta_get("next_rv").and_then(cbor_as_i64), Some(1));

        // Resetting session state must return the full SSID callsign ("NT7S-1") so PHY HARQ entries clear.
        let old_peer = eng.core.state.lock().unwrap().reset_session_state_locked(false);
        assert_eq!(old_peer, vec!["NT7S-1"]);
    }

    #[test]
    fn rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear() {
        use crate::clock::SimClock;

        struct GuardedRig {
            clock: Arc<SimClock>,
            guard: Duration,
            yield_dur: Duration,
            tx_times: Arc<Mutex<Vec<MonoTime>>>,
            busy_cleared_before_tx: Arc<Mutex<Vec<bool>>>,
            busy_core: Arc<Mutex<Option<Arc<EngineCore>>>>,
        }

        impl L2RigBackend for GuardedRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_times.lock().unwrap().push(self.clock.now());
                if let Some(core) = self.busy_core.lock().unwrap().as_ref() {
                    let cleared = core.state.lock().unwrap().busy_hold_started.is_none();
                    self.busy_cleared_before_tx.lock().unwrap().push(cleared);
                }
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn rx_turnaround_guard(&self) -> Duration {
                self.guard
            }
            fn post_sack_yield(&self) -> Duration {
                self.yield_dur
            }
        }

        let clock = Arc::new(SimClock::new());
        let tx_times = Arc::new(Mutex::new(Vec::new()));
        let busy_cleared = Arc::new(Mutex::new(Vec::new()));
        let busy_core: Arc<Mutex<Option<Arc<EngineCore>>>> = Arc::new(Mutex::new(None));
        let rig = Arc::new(GuardedRig {
            clock: Arc::clone(&clock),
            guard: Duration::from_millis(380),
            yield_dur: Duration::from_millis(1800),
            tx_times: Arc::clone(&tx_times),
            busy_cleared_before_tx: Arc::clone(&busy_cleared),
            busy_core: Arc::clone(&busy_core),
        });
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("NT7S-1"),
            rig,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        *busy_core.lock().unwrap() = Some(Arc::clone(&eng.core));

        // 1. Connected session with NT7S-2 + queued outbound chat DATA
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-2").unwrap());
            st.session_id = 0x4242;
            st.session_carrier_hz = 1500.0;
        }
        eng.send_stream_data(1, b"hello mid-file", false, Some(true), Some(false))
            .unwrap();

        // 2. Receive a non-FIN DATA_BURST from NT7S-2 at t0
        let t0 = clock.now();
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let mut burst = L2Frame::new(
            FrameType::DataBurst,
            CallsignAddress::parse("NT7S-2").unwrap(),
            CallsignAddress::parse("NT7S-1").unwrap(),
        );
        burst.seq = 100;
        burst.session_id = 0x4242;
        for idx in 0..4usize {
            burst.subframes.push(SubFrame {
                stream_id: 2,
                flags: 0, // non-FIN full G3 burst (4 subs) -> peer has more chunks coming!
                stream_offset: (idx * 6) as u32,
                payload: format!("chunk{}", idx + 1).into_bytes(),
            });
        }
        let bb = tx_phy
            .encode_harq_burst(&pack_l2_frame(&burst).unwrap(), GearId::G3, "NT7S-2", 100, 0, 1500.0, 0.0)
            .unwrap()
            .baseband_iq;
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(bb, 1500.0, ohf_phy::DecodeMode::Wide));

        // Tick 1: SACK transmits ONLY after the 380 ms RX->TX turnaround guard!
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(tx_times.lock().unwrap().len(), 1);
        let sack_tx_t = tx_times.lock().unwrap()[0];
        assert!(
            sack_tx_t.saturating_duration_since(t0) >= Duration::from_millis(380),
            "SACK transmitted too early: {:?}",
            sack_tx_t.saturating_duration_since(t0)
        );
        assert!(
            eng.core.state.lock().unwrap().sack_yield_until.is_some(),
            "non-FIN DATA_BURST SACK must arm post-SACK half-duplex yield"
        );

        // Tick 2 (during 1.8 s yield): outbound chat DATA must NOT transmit yet!
        clock.advance(Duration::from_millis(500));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            tx_times.lock().unwrap().len(),
            1,
            "outbound DATA collided during post-SACK yield window"
        );

        // 3. Simulate an active BUSY hold right before the yield ends, then clear BUSY:
        // when DATA transmits, busy_hold_started MUST be cleared BEFORE backend.transmit() runs!
        clock.advance(Duration::from_millis(1400));
        {
            let mut st = eng.core.state.lock().unwrap();
            st.busy_hold_started = Some(clock.now() - Duration::from_millis(200));
            st.busy_hold_items = vec!["DATA (link with NT7S-2)".to_owned()];
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(tx_times.lock().unwrap().len(), 2, "outbound DATA should transmit after yield");
        assert!(
            *busy_cleared.lock().unwrap().last().unwrap(),
            "busy_hold_started must be cleared before DATA transmit() blocks for air time"
        );
    }

    fn longpath_item_rec(
        eng: &OpenHFLinkEngine,
        peer: &CallsignAddress,
        rx: &HarqRxResult,
        ack_seq: u16,
    ) -> String {
        eng.core.send_sack(peer.clone(), ack_seq, true, 0, rx, None, 1500.0, 42, None, 0, false, false);
        let item = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(item.gear_id, GearId::N1);
        item.frame.meta_get("rec_gear").and_then(cbor_as_str).unwrap().to_owned()
    }

    #[test]
    fn skywave_n1_bridge_asymmetric_sack_data_yield_and_retry_separation() {
        use crate::clock::SimClock;

        let clock = Arc::new(SimClock::new());
        let hub = SimChannelHub::new();
        let backend = hub.attach("K5PO");
        let mut cfg = EngineConfig::new("K5PO");
        cfg.ack_timeout_sec = 6.0;
        let eng =
            OpenHFLinkEngine::new_with_clock(cfg, backend, None, None, Arc::clone(&clock) as _)
                .unwrap();

        // 1. N1 bridge in reply_and_rec_gear_locked for narrow G0 bursts in [6..10) dB
        let make_narrow_rx = |snr: f64, evm: f64, tau: f64| -> HarqRxResult {
            HarqRxResult {
                detected: true,
                header_ok: true,
                payload_ok: true,
                header: Some(BurstHeader {
                    gear_id: GearId::G0,
                    narrow_mode: true,
                    n_payload_blocks: 3,
                    payload_len: 48,
                    callsign: "NT7S-2".into(),
                    seq_num: 1,
                    version: 2,
                    rv: 0,
                    is_beacon: false,
                    beacon: None,
                }),
                payload: Vec::new(),
                rv: 0,
                harq_combined: false,
                harq_rv_count: 1,
                next_rv_needed: 0,
                total_cfo_hz: 0.0,
                sro_ppm: 0.0,
                est_snr_db: snr,
                evm_db: evm,
                hum_freq_hz: 0.0,
                hum_gain_db: 0.0,
                delay_spread_ms: tau,
                doppler_coherence: 0.94,
                est_doppler_hz: 0.5,
                ch_h_profile_db: Vec::new(),
                est_noise_var: 0.01,
                blanked_fraction: 0.0,
                cw_notched_bins: 0,
                carrier_hz: 1500.0,
                sync: None,
                tracking: None,
                raw_decoded_bytes: Vec::new(),
                eq_symbols: Vec::new(),
                short_sack: None,
            }
        };
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(4.5, 0.5, 0.0), false, GearId::G1),
                (GearId::G0, GearId::G0),
                "below +6 dB narrow SNR must stay at G0"
            );
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(7.5, -3.5, 0.0), false, GearId::G1),
                (GearId::N1, GearId::N1),
                "+7.5 dB narrow SNR must bridge to N1 instead of trapping sender at G0"
            );
            assert_eq!(
                st.reply_and_rec_gear_locked(&make_narrow_rx(12.0, -9.0, 3.5), false, GearId::G1),
                (GearId::N1, GearId::N1),
                "tau >= 3.25 ms with strong narrow SNR should use 400-Bd N1 instead of wide G1"
            );
            let (_, rec_wide) =
                st.reply_and_rec_gear_locked(&make_narrow_rx(11.0, -7.0, 0.2), false, GearId::G1);
            assert!(rec_wide.is_wide(), "+11 dB narrow SNR with low tau should upshift to wide");
        }

        // 2. Asymmetric SACK upgrade: weak incoming G0 (+4.5 dB) + proven strong outbound (G2 @ +8 dB)
        //    must send a G1 (1.09s) SACK instead of 7.94s G0, while still recommending G0 to the peer;
        //    on a duplicate (force_robust=true), it must immediately step down below G1.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S-2").unwrap());
            st.session_id = 42;
            st.acm.set_gear(GearId::G2);
            st.acm.snr_ewma_db = Some(8.0);
            st.outbound_report_at = Some(clock.now());
        }
        let weak_rx = make_narrow_rx(4.5, 0.5, 0.0);
        let peer_addr = CallsignAddress::parse("NT7S-2").unwrap();
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("SACK queued");
            assert_eq!(item.gear_id, GearId::G1, "proven strong outbound must send G1 SACK instead of 7.94s G0");
            assert_eq!(item.frame.meta_get("rec_gear").and_then(cbor_as_str), Some("G0"));
        }
        // Severe multipath (>= 3.25 ms) must NOT upgrade narrow SACK to wide G1
        let longpath_rx = make_narrow_rx(16.0, -9.0, 3.5);
        eng.core.send_sack(peer_addr.clone(), 11, true, 0, &longpath_rx, None, 1500.0, 42, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("longpath SACK queued");
            assert_eq!(item.gear_id, GearId::N1, "severe multipath (>= 3.25 ms) must keep SACK in N1 instead of wide G1");
        }
        // A peer that did not advertise the N1 bridge gets rec_gear G0 instead of N1; one that did gets N1.
        assert_eq!(longpath_item_rec(&eng, &peer_addr, &longpath_rx, 20), "G0");
        eng.core.state.lock().unwrap().peer_wide_n1_bridge = true;
        assert_eq!(longpath_item_rec(&eng, &peer_addr, &longpath_rx, 21), "N1");

        // Re-establish G1 last_sent_sack, then test duplicate DATA (force_robust=true) steps down to G0
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        eng.core.state.lock().unwrap().pending_control_tx.pop();
        eng.core.send_sack(peer_addr.clone(), 10, true, 0, &weak_rx, None, 1500.0, 42, None, 0, true, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("fallback SACK queued");
            assert_eq!(item.gear_id, GearId::G0, "duplicate-DATA force_robust must fall back to G0 SACK");
        }
        // The lost G1 SACK blocks further upgrades until the peer reports on our path again...
        clock.advance(Duration::from_secs(10));
        eng.core.send_sack(peer_addr.clone(), 12, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G0,
            "after a lost upgraded SACK, the next frame must not retry the G1 SACK on stale data"
        );
        eng.core.state.lock().unwrap().outbound_report_at = Some(clock.now());
        eng.core.send_sack(peer_addr.clone(), 13, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G1,
            "a newer outbound report re-enables the G1 SACK"
        );
        // ...and a report older than SACK_UPGRADE_MAX_REPORT_AGE_SEC is not trusted at all.
        clock.advance(Duration::from_secs_f64(SACK_UPGRADE_MAX_REPORT_AGE_SEC + 1.0));
        eng.core.send_sack(peer_addr.clone(), 14, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G0,
            "stale outbound SNR must not upgrade the SACK"
        );
        // Peer feedback on one of our narrow (G0) SACKs goes onto the wide ACM scale (-7.8 dB).
        eng.core.send_sack(peer_addr.clone(), 15, true, 0, &weak_rx, None, 1500.0, 42, None, 0, false, false);
        let g0_sack = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(g0_sack.gear_id, GearId::G0);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.snr_ewma_db = None;
            st.acm.evm_ewma_db = None;
        }
        let mut fb = L2Frame::new(FrameType::Sack, peer_addr.clone(), CallsignAddress::parse("K5PO").unwrap());
        fb.seq = 900;
        fb.session_id = 42;
        fb.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(i64::from(g0_sack.frame.seq).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(0.into())),
            cbor_kv("snr", CborValue::Float(10.0)),
            cbor_kv("evm", CborValue::Float(-10.0)),
        ];
        eng.core.handle_sack(&fb);
        let ewma = eng.core.state.lock().unwrap().acm.snr_ewma_db;
        assert!(
            ewma.is_some_and(|v| (v - 2.2).abs() < 0.05),
            "narrow SACK feedback must be scaled to the wide ACM scale, got {ewma:?}"
        );

        // 3. Non-FIN bulk DATA sets expect_peer_followup=true (arms 1.8s yield), while urgent chat does not
        let mut bulk_data = L2Frame::new(FrameType::Data, peer_addr.clone(), CallsignAddress::parse("K5PO").unwrap());
        bulk_data.seq = 50;
        bulk_data.session_id = 42;
        bulk_data.stream_id = StreamId::File as u8;
        bulk_data.flags = FrameFlags { fin: false, urgent: false, ..Default::default() }.to_u8();
        bulk_data.payload = b"bulk_chunk".to_vec();
        eng.core.handle_data(&bulk_data, &weak_rx, &RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow));
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("bulk DATA SACK queued");
            assert!(item.expect_peer_followup, "non-FIN bulk DATA SACK must arm post-SACK half-duplex yield");
        }
        let mut chat_data = L2Frame::new(FrameType::Data, peer_addr, CallsignAddress::parse("K5PO").unwrap());
        chat_data.seq = 51;
        chat_data.session_id = 42;
        chat_data.stream_id = StreamId::Chat as u8;
        chat_data.flags = FrameFlags { fin: false, urgent: true, ..Default::default() }.to_u8();
        chat_data.payload = b"hi".to_vec();
        eng.core.handle_data(&chat_data, &weak_rx, &RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow));
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("chat DATA SACK queued");
            assert!(!item.expect_peer_followup, "urgent interactive chat DATA SACK must not delay reply");
        }

        // 4. Caller vs responder retry timeout separation breaks lockstep collisions
        {
            let mut st = eng.core.state.lock().unwrap();
            st.connect_originator = "local".into();
            let caller_max = (0..16)
                .map(|_| st.compute_retry_timeout_locked(true, false, false, GearId::G2))
                .fold(0.0_f64, f64::max);
            assert!((caller_max - st.ack_timeout_sec).abs() < 1e-9);
            st.connect_originator = "remote".into();
            let resp_min = (0..16)
                .map(|_| st.compute_retry_timeout_locked(true, false, false, GearId::G2))
                .fold(f64::INFINITY, f64::min);
            assert!(
                resp_min - caller_max >= 1.0,
                "responder retry timeout ({resp_min:.2}s) must separate cleanly from caller ({caller_max:.2}s)"
            );
        }
    }

    #[test]
    fn narrow_500hz_adaptive_sack_upgrades_and_steps_down_on_force_robust() {
        use crate::clock::SimClock;

        let clock = Arc::new(SimClock::new());
        let hub = SimChannelHub::new();
        let backend = hub.attach("K5PO");
        let mut cfg = EngineConfig::new("K5PO");
        cfg.narrow_only = true;
        cfg.initial_gear = GearId::N1;
        cfg.ack_timeout_sec = 6.0;
        let eng =
            OpenHFLinkEngine::new_with_clock(cfg, backend, None, None, Arc::clone(&clock) as _)
                .unwrap();
        let peer = CallsignAddress::parse("NT7S-2").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 77;
            st.acm.set_gear(GearId::N3);
        }
        let make_rx = |snr: f64, evm: f64| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::N3,
                narrow_mode: true,
                n_payload_blocks: 60,
                payload_len: 448,
                callsign: "NT7S-2".into(),
                seq_num: 10,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pop_sack_for = |dst: &CallsignAddress, sid: u16, snr: f64, evm: f64, ok: bool, force_robust: bool| -> GearId {
            let rx = make_rx(snr, evm);
            eng.core.send_sack(dst.clone(), 10, ok, 0, &rx, Some(true), 1500.0, sid, None, 0, force_robust, false);
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id
        };
        // 1. Without a fresh outbound SNR report, narrow SACK must stay at robust N1.
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, false), GearId::N1);

        // 2. With fresh outbound report + strong outbound SNR, session SACK upgrades to N3/N2.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.snr_ewma_db = Some(19.0);
            st.outbound_report_at = Some(clock.now());
        }
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, false), GearId::N3);
        // Stateless DGRAM ACK (session_id == 0 to an unrelated peer) must stay at N1!
        let other = CallsignAddress::parse("W7AW").unwrap();
        assert_eq!(pop_sack_for(&other, 0, 19.0, -21.0, true, false), GearId::N1);
        assert_eq!(pop_sack_for(&peer, 77, 14.5, -16.0, true, false), GearId::N2);
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, false, false), GearId::N1);

        // 3. Asymmetric-path step-down: lost N3 SACK -> N1, AND next normal frame (force_robust=false)
        //    must stay at N1 (no ping-pong!) until a newer outbound report arrives.
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, false), GearId::N3);
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, true), GearId::N1);
        clock.advance(Duration::from_secs(5));
        assert_eq!(
            pop_sack_for(&peer, 77, 19.0, -21.0, true, false),
            GearId::N1,
            "next normal frame after lost N3 SACK must stay at N1 until fresh outbound report"
        );
        // Second duplicate drops N1 -> G0, and a 3rd duplicate must stay at G0 (no bounce to N1).
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, true), GearId::G0);
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, true), GearId::G0);
        // Fresh outbound report after the block re-enables N3 SACK.
        clock.advance(Duration::from_secs(1));
        eng.core.state.lock().unwrap().outbound_report_at = Some(clock.now());
        assert_eq!(pop_sack_for(&peer, 77, 19.0, -21.0, true, false), GearId::N3);
    }

    #[test]
    fn late_ok_sack_for_rechunked_seq_advances_sender_and_prevents_livelock() {
        let (eng, _rig) = make_engine("W1AAA", false);
        let peer = CallsignAddress::parse("W2BBB").unwrap();
        let old_seq = {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x414;
            // Verify wide fallback ladder uses G0=48x1, N1=128x2 while legacy narrow uses 96x1, 128x3
            // and Phase B narrow uses codeword-aligned 112x1, 136x3.
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::G0, false).max_chunk_bytes, 48);
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::N1, false).max_chunk_bytes, 128);
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::N1, false).max_subframes, 2);
            assert_eq!(crate::acm::NARROW_GEAR_LADDER_LEGACY[0].max_chunk_bytes, 96);
            assert_eq!(crate::acm::NARROW_GEAR_LADDER_LEGACY[1].max_chunk_bytes, 128);
            assert_eq!(crate::acm::NARROW_GEAR_LADDER_LEGACY[1].max_subframes, 3);
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::G0, true).max_chunk_bytes, 112);
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::N1, true).max_chunk_bytes, 136);
            assert_eq!(crate::acm::gear_profile_for_mode(GearId::N1, true).max_subframes, 3);

            st.acm = AcmController::new(GearId::G2, GearId::G0, GearId::G4, true, false, 0.35);
            let data: Vec<u8> = (0..1500).map(|i| (i & 0xFF) as u8).collect();
            st.open_stream_locked(StreamId::File as u8, "file", false, false, 0)
                .tx_buf
                .extend_from_slice(&data);
            // Pick a 4x256 = 1024 B G2 DATA_BURST (offset 0..1024), leaving 1024..1500 in tx_buf.
            let (f, g, subs) = st.pick_next_data_frame_locked().unwrap();
            let seq = f.seq;
            assert_eq!(g, GearId::G2);
            st.set_in_flight_locked(f, g, 0, Vec::new(), false, Some(subs));
            // Simulate timeout & downshift rechunk to G0 (48 B), allocating a new seq while
            // 48..1024 moves to retry_subframes.
            st.acm.set_gear(GearId::G0);
            assert!(st.rechunk_in_flight_for_current_gear_locked());
            assert_ne!(st.in_flight.as_ref().unwrap().seq, seq);
            assert_eq!(st.in_flight.as_ref().unwrap().subframes[0].raw_data.len(), 48);
            seq
        };

        // Late ok=true SACK arrives for the just-abandoned G2 sequence `old_seq`.
        let mut sack = L2Frame::new(FrameType::Sack, peer, CallsignAddress::parse("W1AAA").unwrap());
        sack.seq = 99;
        sack.session_id = 0x414;
        sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((old_seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("snr", CborValue::Float(10.0)),
            cbor_kv("evm", CborValue::Float(-12.0)),
            cbor_kv("rec_gear", CborValue::Text("G2".to_owned())),
        ];
        eng.core.handle_sack(&sack);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_none(), "late OK SACK must clear superseded rechunked in_flight");
            assert!(st.retry_subframes.is_empty(), "all 0..1024 retry bytes were covered by late SACK");
            assert_eq!(st.streams.get(&(StreamId::File as u8)).unwrap().tx_acked_offset, 1024);
            assert_eq!(st.streams.get(&(StreamId::File as u8)).unwrap().tx_buf.len(), 476);
        }
        // Duplicate of the same late SACK is a safe no-op.
        eng.core.handle_sack(&sack);
        assert_eq!(
            eng.core.state.lock().unwrap().streams.get(&(StreamId::File as u8)).unwrap().tx_acked_offset,
            1024
        );
    }

    /// PR #92 review: a `QSY_REQ` still waiting to go on air (BUSY hold) must not get a second
    /// REQ stacked behind it, and the retry/deadline count from the end of the REQ's TX.
    #[test]
    fn qsy_retry_waits_for_queued_req_and_rearms_from_req_tx_end() {
        use crate::clock::SimClock;
        let hub = SimChannelHub::new();
        let rig = hub.attach("M9IAN");
        let clock = Arc::new(SimClock::new());
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("M9IAN"),
            rig,
            None,
            None,
            clock.clone(),
        )
        .unwrap();
        let t0 = clock.now();
        let secs = |s: u64| t0 + Duration::from_secs(s);
        let req_count = |eng: &OpenHFLinkEngine| {
            eng.core
                .state
                .lock()
                .unwrap()
                .pending_control_tx
                .iter()
                .filter(|c| c.frame.ftype == FrameType::QsyReq)
                .count()
        };
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.session_id = 0x42;
            st.control_gear = GearId::N1;
            let peer = CallsignAddress::parse("GM0DYU").unwrap();
            st.peer_addr = Some(peer.clone());
            let mut frame = L2Frame::new(FrameType::QsyReq, st.local_addr.clone(), peer);
            frame.session_id = 0x42;
            st.queue_control_tx_with_reply_locked(frame, GearId::N1, 1500.0, true, false, None);
            st.qsy_state = QsyState::Proposing {
                qid: 2,
                peer: "GM0DYU".into(),
                old_freq_hz: 7_044_000.0,
                target_freq_hz: 7_057_000.0,
                old_narrow: true,
                target_narrow: true,
                is_cross_band: false,
                fallback_sec: 30,
                reason: String::new(),
                advisory: None,
                next_retry_at: secs(9),
                retries_sent: 0,
                deadline: secs(30),
            };
        }
        // Retry is due but REQ #1 is still queued: no second REQ is stacked behind it.
        eng.core.service_qsy_timers(secs(10));
        assert_eq!(req_count(&eng), 1);
        assert!(matches!(
            eng.core.state.lock().unwrap().qsy_state,
            QsyState::Proposing { retries_sent: 0, .. }
        ));
        // A stale QSY_REQ from another qid must not push back the active proposal's retry.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.pending_control_tx.clear();
            st.rearm_qsy_proposal_after_req_tx_locked(Some(99), secs(25));
            let QsyState::Proposing { next_retry_at, deadline, .. } = st.qsy_state.clone() else {
                panic!("expected Proposing");
            };
            assert_eq!(deadline, secs(30));
            assert!(next_retry_at < secs(34));
        }
        // REQ #1 finally finishes on air at 25 s: retry and deadline count from its end.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.rearm_qsy_proposal_after_req_tx_locked(Some(2), secs(25));
            let QsyState::Proposing { next_retry_at, deadline, .. } = st.qsy_state.clone() else {
                panic!("expected Proposing");
            };
            assert_eq!(next_retry_at, secs(34));
            assert_eq!(deadline, secs(34));
        }
        // Past the original 30 s deadline the peer still has its turnaround to answer.
        eng.core.service_qsy_timers(secs(31));
        assert_eq!(eng.core.state.lock().unwrap().qsy_state.label(), "proposing");
        // Retry due with less than one retry interval left before deadline is skipped (no doomed TX).
        {
            let mut st = eng.core.state.lock().unwrap();
            if let QsyState::Proposing { next_retry_at, deadline, .. } = &mut st.qsy_state {
                *next_retry_at = secs(29);
                *deadline = secs(30);
            }
        }
        eng.core.service_qsy_timers(secs(29));
        assert_eq!(req_count(&eng), 0);
    }

    #[test]
    fn qsy_commit_evidence_excludes_id_and_connect_setup_frames() {
        // Frames a peer may send regardless of its QSY state must not commit a probe.
        for ft in [
            FrameType::IdFrame,
            FrameType::Connect,
            FrameType::ConnAck,
            FrameType::ConnBusy,
            FrameType::Disconnect,
            FrameType::QsyReq,
            FrameType::QsyAck,
        ] {
            assert!(!is_qsy_commit_evidence(ft), "{ft:?} must not count as QSY evidence");
        }
        for ft in [FrameType::Data, FrameType::DataBurst, FrameType::Sack] {
            assert!(is_qsy_commit_evidence(ft), "{ft:?} is session traffic");
        }
    }

    #[test]
    fn periodic_id_does_not_fire_while_idle_or_after_abort_issue_62() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.id_interval_sec = 0.05;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        // 1. Even if id_tracker looks overdue while IDLE (e.g. after a stray TX or PING),
        // run_tick() must NEVER key the radio with an autonomous ID_FRAME.
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            0,
            "periodic ID_FRAME must never fire while IDLE"
        );
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "no ID_FRAME may be queued while IDLE"
        );

        // 2. Same with CW ID enabled while IDLE.
        eng.set_cw_id_enabled(true);
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().cw_id_tx_count,
            0,
            "periodic CW ID must never fire while IDLE"
        );

        // 3. During an active CONNECTED session, periodic ID DOES fire (both CW and digital ID_FRAME),
        // and calling abort() clears pending ID debt so it stays silent afterward.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1234;
        }
        eng.set_cw_id_enabled(false);
        eng.force_periodic_id_due();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            1,
            "periodic ID_FRAME must fire while CONNECTED"
        );

        // Record un-ID'd DATA TX during session, then abort -> tx_since_last_id must be cleared!
        eng.force_periodic_id_due();
        eng.abort();
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(
            !eng.core.state.lock().unwrap().id_tracker.id_due_eot(),
            "abort() must clear tx_since_last_id so no delayed ID fires after abort"
        );
        assert!(
            eng.core.state.lock().unwrap().last_disconnected_session.is_none(),
            "abort() must stay strictly silent and not arm stale-DATA DISCONNECT replies"
        );
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "no TX allowed after abort()");
    }

    #[test]
    fn disconnect_holds_idle_until_eot_id_finishes_issue_62() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let st_log = Arc::clone(&states);
        eng.set_callbacks(EngineCallbacks {
            on_state_change: Some(Arc::new(move |s, _| {
                st_log.lock().unwrap().push(s.to_owned());
            })),
            ..Default::default()
        });

        // 1. Peer DISCONNECT with cw_id_enabled=false and un-ID'd TX:
        // must hold Disconnecting until the EOT ID_FRAME finishes, THEN emit IDLE.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x4321;
            st.session_had_tx = true;
            st.id_tracker.record_tx(eng.core.clock.now(), false);
        }
        let mut disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        disc.session_id = 0x4321;
        eng.core.handle_disconnect(&disc);
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "peer DISCONNECT must hold Disconnecting until queued EOT ID_FRAME transmits"
        );
        assert_eq!(states.lock().unwrap().as_slice(), &["DISCONNECTING"]);
        assert_eq!(eng.get_status().frames_tx, 0);

        // Next run_tick() transmits the EOT ID_FRAME and THEN transitions to IDLE.
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "EOT ID_FRAME must transmit before IDLE");
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["DISCONNECTING", "IDLE"]);

        // 2. Local disconnect() with cw_id_enabled=true:
        // DISCONNECT burst keeps state in Disconnecting while EOT CW ID is queued;
        // IDLE is emitted only after CW ID finishes (or is disabled via set_cw_id_enabled(false)).
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x5678;
            st.session_had_tx = true;
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT burst, queues EOT CW ID
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "local disconnect() with CW ID enabled must stay Disconnecting until CW ID completes"
        );
        assert!(
            states.lock().unwrap().is_empty(),
            "IDLE must not be emitted before disconnect CW ID finishes"
        );
        eng.core.run_tick(Duration::ZERO); // sends EOT CW ID, then transitions to IDLE
        assert_eq!(eng.get_status().cw_id_tx_count, 1);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);

        // 3. Disabling CW ID while waiting in Disconnecting must not wedge the engine.
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x7777;
            st.session_had_tx = true;
        }
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT, queues CW ID, holds Disconnecting
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.set_cw_id_enabled(false);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);
    }

    #[test]
    fn dead_peer_timeout_caps_retries_and_jumps_to_g0_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5DAT-7");
        let mut cfg = EngineConfig::new("K5DAT-7");
        cfg.narrow_only = true;
        cfg.initial_gear = GearId::N3;
        cfg.min_gear = GearId::G0;
        cfg.max_gear = GearId::N3;
        cfg.control_gear = GearId::N1;
        cfg.ack_timeout_sec = 4.0;
        cfg.max_harq_attempts = 5;
        cfg.max_link_timeouts = 3;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Simulate a narrow N3 connected session whose peer has vanished (no SACK/NACK ever arrives).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("KG9NI-1").unwrap());
            st.session_id = 0x9999;
            st.connect_originator = "local".into();
            st.acm.reset_to(GearId::N3);
        }
        eng.open_stream(StreamId::Winlink as u8, "winlink-b2f", false, false, 0);
        eng.send_stream_data(
            StreamId::Winlink as u8,
            b"*** Disconnected from BBS\r\n",
            false,
            None,
            Some(false),
        )
        .unwrap();

        let mut gears_tried = Vec::new();
        let mut session_tx: Option<u64> = None;
        let mut states_seen = Vec::new();
        for _ in 0..40 {
            let ls = eng.link_state();
            if states_seen.last() != Some(&ls) {
                states_seen.push(ls);
            }
            if ls != LinkState::Connected && session_tx.is_none() {
                session_tx = Some(eng.get_status().frames_tx);
            }
            if ls == LinkState::Idle {
                break;
            }
            if let Some(inf) = eng.core.state.lock().unwrap().in_flight.as_ref() {
                gears_tried.push(inf.gear_id);
            }
            eng.core.run_tick(Duration::ZERO);
            clock.advance(Duration::from_secs(5));
        }

        assert_eq!(eng.link_state(), LinkState::Idle, "vanished peer must time out cleanly");
        assert_eq!(
            eng.get_status().last_disconnect_reason.as_deref(),
            Some("timeout")
        );
        // Cycle 1 (N3): 5 attempts + Cycle 2 (N1, zero-response): 2 attempts (RV0+RV3) + Cycle 3 (G0): 2 attempts = 9 TX max (~80-90s narrow)
        let total_tx = session_tx.expect("session ended");
        assert!(
            total_tx <= 9,
            "vanished narrow N3 peer must stop in <=9 TX bursts (not 20!), got {total_tx}"
        );
        // § 97.119(a): the un-ID'd session DATA is followed by exactly one EOT ID_FRAME, sent while
        // still Disconnecting (so a shared-radio host never sees IDLE before PTT is done).
        assert_eq!(
            eng.get_status().frames_tx,
            total_tx + 1,
            "a timed-out session must send its end-of-communication ID"
        );
        assert_eq!(eng.get_status().id_count, 1);
        assert!(
            states_seen.contains(&LinkState::Disconnecting),
            "timeout must hold Disconnecting until the EOT ID is sent: {states_seen:?}"
        );
        assert!(
            gears_tried.contains(&GearId::G0),
            "final cycle must probe survival floor G0 before dropping, tried {gears_tried:?}"
        );
        assert!(
            !eng.core.state.lock().unwrap().id_tracker.id_due_eot(),
            "dead-peer timeout must clear pending ID debt so no delayed idle ID fires"
        );
    }

    #[test]
    fn dead_peer_with_one_link_timeout_still_tries_the_survival_floor() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5DAT-7");
        let mut cfg = EngineConfig::new("K5DAT-7");
        cfg.narrow_only = true;
        cfg.initial_gear = GearId::N3;
        cfg.min_gear = GearId::G0;
        cfg.max_gear = GearId::N3;
        cfg.control_gear = GearId::N1;
        cfg.ack_timeout_sec = 4.0;
        cfg.max_harq_attempts = 3;
        cfg.max_link_timeouts = 1;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("KG9NI-1").unwrap());
            st.session_id = 0x9998;
            st.connect_originator = "local".into();
            st.acm.reset_to(GearId::N3);
        }
        eng.open_stream(StreamId::Winlink as u8, "winlink-b2f", false, false, 0);
        eng.send_stream_data(StreamId::Winlink as u8, b"*** Disconnected\r\n", false, None, Some(false))
            .unwrap();
        let mut gears_tried = Vec::new();
        for _ in 0..40 {
            if eng.link_state() != LinkState::Connected {
                break;
            }
            if let Some(inf) = eng.core.state.lock().unwrap().in_flight.as_ref() {
                gears_tried.push(inf.gear_id);
            }
            eng.core.run_tick(Duration::ZERO);
            clock.advance(Duration::from_secs(5));
        }
        assert_ne!(eng.link_state(), LinkState::Connected, "vanished peer must time out");
        assert!(
            gears_tried.contains(&GearId::G0),
            "--max-link-timeouts 1 must still try the survival floor before dropping: {gears_tried:?}"
        );
    }

    #[test]
    fn listen_off_suppresses_stale_disconnect_and_auto_beacons_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Arm a recently disconnected session (from graceful disconnect) + periodic auto-beacon.
        eng.configure_beacon("EN52jw", 40, 10.0, 0, true, 1500.0);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.last_disconnected_session = Some(("K5DAT-7".to_owned(), 0x2222, clock.now()));
        }

        // LISTEN OFF -> neither stale-DATA DISCONNECT reply nor periodic auto-beacon may transmit,
        // and changing accept_inbound_connects immediately pushes a status update so HUD badges flip.
        let status_flags: Arc<Mutex<Vec<bool>>> = Arc::new(Mutex::new(Vec::new()));
        let sf = Arc::clone(&status_flags);
        eng.set_callbacks(EngineCallbacks {
            on_status_update: Some(Arc::new(move |s| {
                sf.lock().unwrap().push(s.accept_inbound_connects);
            })),
            ..Default::default()
        });
        eng.set_accept_inbound_connects(false);
        assert_eq!(status_flags.lock().unwrap().as_slice(), &[false]);
        clock.advance(Duration::from_secs(20));
        let mut stale = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        stale.session_id = 0x2222;
        stale.seq = 4050;
        let rx_ok = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: 1,
                payload_len: 30,
                callsign: "K5DAT-7".into(),
                seq_num: 4050,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 20.0,
            evm_db: -18.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.0,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.001,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: 1500.0,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pkt = RxBurstPacket::from_baseband(vec![], 1500.0, ohf_phy::DecodeMode::Narrow);
        {
            let mut st = eng.core.state.lock().unwrap();
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                clock.now(),
                &stale,
                &rx_ok,
                &pkt,
                None,
            );
            assert!(msg.is_none(), "LISTEN OFF must suppress stale-DATA DISCONNECT reply");
            let mut stale_sack = stale.clone();
            stale_sack.ftype = FrameType::Sack;
            let msg_sack = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                clock.now(),
                &stale_sack,
                &rx_ok,
                &pkt,
                None,
            );
            assert!(msg_sack.is_none(), "LISTEN OFF must suppress stale-SACK DISCONNECT reply");
            assert!(st.pending_control_tx.is_empty());
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.get_status().frames_tx,
            0,
            "LISTEN OFF must suppress periodic auto-beacons"
        );

        // LISTEN OFF must also suppress stateless PING / ACK_REQ datagram SACK replies.
        let mut ping = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        ping.seq = 500;
        ping.stream_id = StreamId::RawCq as u8;
        ping.flags = FrameFlags {
            ack_req: true,
            ..Default::default()
        }
        .to_u8();
        ping.payload = b"PING".to_vec();
        let tx_ping = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&ping).unwrap(), GearId::G1, "K5DAT-7", 500, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_ping.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "LISTEN OFF must suppress ACK_REQ datagram / PING auto-replies"
        );

        // LISTEN OFF must also suppress attended 1-hop auto-relay enqueueing & clear pending relays.
        eng.join_talkgroup("#PNWNET").unwrap();
        eng.set_relay_enabled(true).unwrap();
        let mut tg_msg = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("#PNWNET").unwrap(),
        );
        tg_msg.seq = 501;
        tg_msg.stream_id = StreamId::Chat as u8;
        tg_msg.payload = b"hello net".to_vec();
        let tx_tg = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&tg_msg).unwrap(), GearId::G1, "K5DAT-7", 501, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_tg.baseband_iq.clone(),
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            eng.core.state.lock().unwrap().pending_auto_relays.is_empty(),
            "LISTEN OFF must suppress 1-hop auto-relay enqueue"
        );
        // If a relay was queued while LISTEN ON and then LISTEN OFF arrives, it is cleared immediately.
        eng.set_accept_inbound_connects(true);
        tg_msg.seq = 502;
        let tx_tg2 = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&tg_msg).unwrap(), GearId::G1, "K5DAT-7", 502, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_tg2.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(eng.core.state.lock().unwrap().pending_auto_relays.len(), 1);
        eng.set_accept_inbound_connects(false);
        assert!(
            eng.core.state.lock().unwrap().pending_auto_relays.is_empty(),
            "LISTEN OFF must immediately clear queued auto-relays"
        );

        // LISTEN ON restores stale-DATA DISCONNECT reply for graceful disconnects.
        eng.set_accept_inbound_connects(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            let msg = EngineCore::maybe_reply_stale_disconnect_locked(
                &mut st,
                clock.now(),
                &stale,
                &rx_ok,
                &pkt,
                None,
            );
            assert!(msg.is_some(), "LISTEN ON must allow stale-DATA DISCONNECT reply");
            assert_eq!(st.pending_control_tx.len(), 1);
            assert_eq!(st.pending_control_tx[0].frame.ftype, FrameType::Disconnect);
        }
    }

    #[test]
    fn simultaneous_and_duplicate_disconnect_never_leak_tx_or_wedge_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        let states: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let st_log = Arc::clone(&states);
        eng.set_callbacks(EngineCallbacks {
            on_state_change: Some(Arc::new(move |s, _| {
                st_log.lock().unwrap().push(s.to_owned());
            })),
            ..Default::default()
        });

        // 1. Simultaneous disconnect + leftover session_bound SACK:
        // local disconnect() queues DISCONNECT; peer DISCONNECT arrives before it transmits ->
        // must purge local DISCONNECT and leftover SACK, send at most 1 EOT ID_FRAME, and leave
        // pending_control_tx empty upon IDLE (zero post-IDLE PTT leaks).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1111;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
            let sack = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse("KG9NI-1").unwrap(),
                CallsignAddress::parse("K5DAT-7").unwrap(),
            );
            st.queue_control_tx_locked(sack, GearId::G1, 1500.0, true, None);
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Duplicate disconnect() while peer_addr is still Some must be a no-op (no second DISCONNECT).
        eng.disconnect();
        assert_eq!(eng.core.state.lock().unwrap().pending_control_tx.len(), 1);

        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x1111;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.len(),
            1,
            "simultaneous disconnect must replace local DISCONNECT with single EOT ID_FRAME"
        );
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx[0].frame.ftype,
            FrameType::IdFrame
        );

        // Duplicate disconnect() while holding Disconnecting with peer_addr==None must stay Disconnecting.
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);

        // One tick transmits the single EOT ID_FRAME and transitions to IDLE with empty control queue.
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert_eq!(eng.get_status().frames_tx, 1);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, 1, "no post-IDLE TX leak allowed");

        // 2. Manual send_cw_id_now() during Disconnecting CW hold must inherit ends_disconnect (no wedge),
        // and next_timer_deadline() must advance to cw.expires once now >= cw.not_before.
        states.lock().unwrap().clear();
        eng.set_cw_id_enabled(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x2222;
            st.session_had_tx = true;
        }
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO); // sends DISCONNECT, queues disconnect CW ID
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        let cw_expires = eng.core.state.lock().unwrap().pending_cw_id.as_ref().unwrap().expires;
        assert_eq!(
            eng.next_timer_deadline(),
            Some(cw_expires),
            "next_timer_deadline must report cw.expires once now >= cw.not_before"
        );
        eng.send_cw_id_now("DE KG9NI-1");
        assert!(
            eng.core.state.lock().unwrap().pending_cw_id.as_ref().unwrap().ends_disconnect,
            "manual CW ID overwriting disconnect CW ID must preserve ends_disconnect"
        );
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle, "manual CW ID during Disconnecting must not wedge");
        assert_eq!(states.lock().unwrap().as_slice(), &["IDLE"]);

        // 3. abort() after disconnect() must clear last_disconnected_session (no post-ABORT stale reply).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x3333;
        }
        eng.disconnect();
        assert!(eng.core.state.lock().unwrap().last_disconnected_session.is_some());
        eng.abort();
        assert!(
            eng.core.state.lock().unwrap().last_disconnected_session.is_none(),
            "abort() after disconnect() must clear last_disconnected_session"
        );
    }

    #[test]
    fn unattended_rejected_connect_during_disconnecting_and_eot_reply_flag_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.unattended = true;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        // Remote-originated session ends via peer DISCONNECT -> EOT ID_FRAME must be flagged
        // is_interrogation_reply=true so >10-min unattended sessions can still ID in § 97.221(c)(2).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x4444;
            st.connect_originator = "remote".to_owned();
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        disc.session_id = 0x4444;
        eng.core.handle_disconnect(&disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.pending_control_tx.len(), 1);
            assert!(
                st.pending_control_tx[0].is_interrogation_reply,
                "EOT ID_FRAME for remote-originated session must keep is_interrogation_reply=true"
            );
        }

        // Now an inbound CONNECT arrives while Disconnecting, with CAT offline (unattended rejects it).
        // The rejected CONNECT must NOT wipe the queued EOT ID_FRAME or wedge Disconnecting.
        let mut conn = L2Frame::new(
            FrameType::Connect,
            CallsignAddress::parse("W7AW").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        conn.seq = 77;
        conn.session_id = 0x5555;
        let tx_conn = eng
            .core
            .phy
            .lock()
            .unwrap()
            .encode_harq_burst(&pack_l2_frame(&conn).unwrap(), GearId::G1, "W7AW", 77, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_conn.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.len(),
            1,
            "rejected unattended inbound CONNECT must not destroy queued EOT ID_FRAME"
        );
    }

    #[test]
    fn connected_session_bypasses_passive_busy_and_dead_peer_busy_skips_delayed_eot_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        // KG9NI's #62 contacts were 500 Hz narrow sessions (N1 control gear).
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();

        // 1. VARA HF / PACTOR semantics: while Connected, passive passband BUSY (not an active
        //    incoming OHF burst) must NOT block outbound DATA or trigger dead_peer_busy_timeout.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_carrier_hz = 1_700.0;
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x1111;
            st.last_peer_rx_mono = Some(clock.now());
        }
        eng.open_stream(1, "winlink-b2f", false, false, 0);
        eng.send_stream_data(1, b"73 de KG9NI\r", false, None, Some(false)).unwrap();

        rig.set_busy(true);
        rig.set_burst_active(false);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connected DATA must transmit despite passive passband BUSY"
        );
        assert!(
            eng.core.state.lock().unwrap().busy_tx_wait_since.is_none(),
            "passive passband BUSY must not arm dead_peer_busy_timeout while Connected"
        );

        // 2. While Connected, an active incoming OHF burst MUST still defer outbound DATA.
        eng.send_stream_data(1, b"more", false, None, Some(false)).unwrap();
        rig.set_burst_active(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.in_flight = None;
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connected DATA must defer while an active incoming OHF burst is in progress"
        );

        // 3. When dead_peer_busy_timeout fires (e.g. burst_active stays jammed for busy_dead_sec),
        //    drop straight to IDLE with ZERO delayed EOT ID_FRAME or CW ID.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng.link_state(),
            LinkState::Idle,
            "dead_peer_busy_timeout must drop straight to IDLE without lingering in Disconnecting"
        );
        assert!(
            eng.core.state.lock().unwrap().pending_control_tx.is_empty(),
            "dead_peer_busy_timeout must not queue a delayed EOT ID_FRAME onto a busy channel"
        );
        assert!(eng.core.state.lock().unwrap().pending_cw_id.is_none());
        assert_eq!(rig.tx_burst_count(), 1, "dead_peer_busy_timeout must not transmit");

        // 4. Outbound CONNECT (not yet Connected) and connectionless DGRAM MUST still obey full LBT BUSY.
        rig.set_burst_active(false);
        rig.set_busy(true);
        eng.connect("K5DAT-7", None, None).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Connecting (outbound CONNECT) must still obey full passband BUSY"
        );
        assert!(eng.core.state.lock().unwrap().busy_tx_wait_since.is_some());
        // If CONNECT stays blocked for busy_dead_sec, dead_peer_busy_timeout drops straight to IDLE.
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.is_empty());

        // 5. Clean end-of-contact teardown (local disconnect() and remote handle_disconnect())
        //    must send DISCONNECT / EOT ID_FRAME immediately even when passive passband BUSY is ON.
        let tx_before = rig.tx_burst_count();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x2222;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            tx_before + 1,
            "Connected disconnect() must transmit DISCONNECT immediately despite passive BUSY"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);

        let tx_before_eot = rig.tx_burst_count();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x3333;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x3333;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            tx_before_eot + 1,
            "Remote DISCONNECT EOT ID_FRAME must transmit immediately despite passive BUSY"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);
    }

    #[test]
    fn connected_session_defers_only_to_bursts_on_its_own_slot_issue_62() {
        fn connected_engine(
            narrow: bool,
        ) -> (Arc<crate::clock::SimClock>, Arc<crate::backend::SimRigBackend>, OpenHFLinkEngine) {
            let clock = Arc::new(crate::clock::SimClock::new());
            let hub = SimChannelHub::new();
            let rig = hub.attach("KG9NI-1");
            let mut cfg = EngineConfig::new("KG9NI-1");
            cfg.cw_id_enabled = false;
            cfg.ack_timeout_sec = 6.0;
            cfg.max_link_timeouts = 3;
            cfg.narrow_only = narrow;
            let eng =
                OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();
            {
                let mut st = eng.core.state.lock().unwrap();
                st.link_state = LinkState::Connected;
                st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
                st.session_id = 0x4444;
                st.session_carrier_hz = if narrow { 1_700.0 } else { USB_CARRIER_HZ as f64 };
                st.last_peer_rx_mono = Some(clock.now());
            }
            eng.open_stream(1, "winlink-b2f", false, false, 0);
            (clock, rig, eng)
        }

        // Narrow session on S3 (1700 Hz) while another QSO runs on S1 (600 Hz): our DATA, and the
        // session-bound teardown DISCONNECT, must not wait for their bursts.
        let (_clock, rig, eng) = connected_engine(true);
        rig.set_burst_span(Some((600.0, true)));
        eng.send_stream_data(1, b"73 de KG9NI\r", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1, "a burst on another narrow slot must not hold our DATA");
        assert!(
            eng.core.state.lock().unwrap().busy_tx_wait_since.is_none(),
            "a burst on another slot must not arm dead_peer_busy_timeout"
        );
        eng.core.state.lock().unwrap().in_flight = None;
        eng.disconnect();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 2, "teardown DISCONNECT must not wait for another slot's burst");

        // A burst on our own slot (with a little CFO) still holds DATA.
        let (_clock, rig, eng) = connected_engine(true);
        rig.set_burst_span(Some((1_710.0, true)));
        eng.send_stream_data(1, b"more", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 0, "a burst on our own slot must hold DATA");
        rig.set_burst_span(None);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1);

        // A Wide Connected session follows the same VARA HF / PACTOR connected-session LBT rule
        // (#140): passive passband BUSY must not stall in-session DATA (e.g. Winlink FQ on a
        // scanning gateway), while any incoming Open-HF burst overlapping its 2.8 kHz passband
        // (including a narrow burst at 600 Hz) STILL holds DATA.
        let (_clock, rig, eng) = connected_engine(false);
        rig.set_busy(true);
        rig.set_burst_span(None);
        eng.send_stream_data(1, b"FQ\r", false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "Wide Connected DATA must transmit despite passive passband BUSY (#140)"
        );
        assert!(
            eng.core.state.lock().unwrap().busy_tx_wait_since.is_none(),
            "passive passband BUSY must not arm dead_peer_busy_timeout on a Wide Connected link"
        );
        assert!(
            eng.core.state.lock().unwrap().queued_tx_items_locked(_clock.now(), true, false).is_empty(),
            "Wide Connected DATA must not report as held by passive BUSY"
        );
        assert!(
            !eng.get_status().tx_waiting_busy,
            "tx_waiting_busy must stay false for Wide Connected DATA under passive BUSY"
        );
        // Any narrow burst inside the Wide session's 2.8 kHz passband still holds DATA and
        // surfaces in `tx_waiting_busy` / `tx_waiting_desc` (#141 review Medium #3).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.in_flight = None;
        }
        eng.send_stream_data(1, b"wide", false, None, Some(false)).unwrap();
        rig.set_busy(false);
        rig.set_burst_span(Some((600.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 1, "a narrow burst inside a Wide session's band must hold it");
        let st_burst = eng.get_status();
        assert!(
            st_burst.tx_waiting_busy,
            "burst-held Wide Connected DATA must surface tx_waiting_busy=true"
        );
        assert!(
            st_burst.tx_waiting_desc.as_deref().unwrap_or("").contains("DATA"),
            "burst-held Wide Connected DATA must name DATA in tx_waiting_desc: {:?}",
            st_burst.tx_waiting_desc
        );
        rig.set_burst_span(None);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_burst_count(), 2);

        // Outbound Wide CONNECT (not yet Connected) STILL obeys full passive passband BUSY.
        let (clock_c, rig_c, eng_c) = connected_engine(false);
        {
            let mut st = eng_c.core.state.lock().unwrap();
            st.link_state = LinkState::Idle;
            st.peer_addr = None;
            st.session_id = 0;
        }
        rig_c.set_busy(true);
        rig_c.set_burst_span(None);
        eng_c.connect("K5DAT-7", None, None).unwrap();
        eng_c.core.run_tick(Duration::ZERO);
        assert_eq!(rig_c.tx_burst_count(), 0, "Wide CONNECT must still obey full passband BUSY");
        assert!(
            eng_c.core.state.lock().unwrap().busy_tx_wait_since.is_some(),
            "Wide CONNECT held by passive BUSY must track busy_tx_wait_since"
        );
        clock_c.advance(Duration::from_secs(37));
        eng_c.core.run_tick(Duration::ZERO);
        assert_eq!(eng_c.link_state(), LinkState::Idle);

        // Remote DISCONNECT on a non-1500 Hz narrow slot (S1, 600 Hz): EOT ID_FRAME must check
        // burst overlap against its own 600 Hz slot, not the default 1500 Hz carrier.
        let (clock, rig, eng) = connected_engine(true);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_carrier_hz = 600.0;
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        let mut peer_disc = L2Frame::new(
            FrameType::Disconnect,
            CallsignAddress::parse("K5DAT-7").unwrap(),
            CallsignAddress::parse("KG9NI-1").unwrap(),
        );
        peer_disc.session_id = 0x4444;
        eng.core.handle_disconnect(&peer_disc);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Burst on our actual 600 Hz slot holds the EOT ID_FRAME.
        rig.set_burst_span(Some((600.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            0,
            "a burst on our 600 Hz slot must hold the 600 Hz EOT ID"
        );
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        // Burst on unrelated 1500 Hz slot must NOT hold the 600 Hz EOT ID_FRAME.
        rig.set_burst_span(Some((1_500.0, true)));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_burst_count(),
            1,
            "a burst on 1500 Hz must not hold a 600 Hz EOT ID"
        );
        assert_eq!(eng.link_state(), LinkState::Idle);
    }

    #[test]
    fn dead_peer_busy_timeout_traces_skipped_eot_id_issue_62() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("KG9NI-1");
        let mut cfg = EngineConfig::new("KG9NI-1");
        cfg.cw_id_enabled = false;
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig.clone(), None, None, clock.clone()).unwrap();
        let traces = Arc::new(Mutex::new(Vec::<String>::new()));
        let t2 = Arc::clone(&traces);
        eng.set_callbacks(EngineCallbacks {
            on_trace: Some(Arc::new(move |m| t2.lock().unwrap().push(m))),
            ..Default::default()
        });
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("K5DAT-7").unwrap());
            st.session_id = 0x5555;
            st.session_carrier_hz = 1_700.0;
            st.last_peer_rx_mono = Some(clock.now());
            st.session_had_tx = true;
            st.id_tracker.record_tx(clock.now(), false);
        }
        eng.open_stream(1, "winlink-b2f", false, false, 0);
        eng.send_stream_data(1, b"x", false, None, Some(false)).unwrap();
        rig.set_burst_span(Some((1_700.0, true)));
        eng.core.run_tick(Duration::ZERO);
        clock.advance(Duration::from_secs(37));
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(
            traces.lock().unwrap().iter().any(|m| m.contains("EOT station ID skipped")),
            "skipping an owed EOT ID must leave a § 97.119 audit trace: {:?}",
            traces.lock().unwrap()
        );
    }

    #[test]
    fn set_narrow_only_and_qsy_preserve_configured_wide_gears_issue_89() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("IW2OHX-15");
        rig.set_cat_freq(Some(14_115_000.0), true);
        let mut cfg = EngineConfig::new("IW2OHX-15");
        cfg.narrow_only = false;
        cfg.initial_gear = GearId::G4;
        cfg.min_gear = GearId::G1;
        cfg.max_gear = GearId::G6;
        cfg.control_gear = GearId::G2;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        // Simulate BPQ sending a redundant BW2750 while already wide: must preserve current ACM.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::G5);
        }
        assert!(eng.set_narrow_only(false));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::G5);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }

        // Switching narrow -> wide must rebuild from configured init_* gears, not G2/G0/G7/G1.
        assert!(eng.set_narrow_only(true));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::N1);
            assert_eq!(st.control_gear, GearId::N1);
        }
        // A redundant BW500 while already narrow must keep the narrow ACM position too.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::N3);
        }
        assert!(eng.set_narrow_only(true));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::N3);
        }
        assert!(eng.set_narrow_only(false));
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(st.acm.current_gear().gear_id, GearId::G4);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }

        // Coordinated QSY returning narrow -> wide must also restore configured wide gears.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.apply_qsy_narrow_locked(true);
            assert_eq!(st.acm.current_gear().gear_id, GearId::N1);
            st.apply_qsy_narrow_locked(false);
            assert_eq!(st.acm.current_gear().gear_id, GearId::G4);
            assert_eq!(st.acm.ladder()[st.acm.min_idx].gear_id, GearId::G1);
            assert_eq!(st.acm.ladder()[st.acm.max_idx].gear_id, GearId::G6);
            assert_eq!(st.control_gear, GearId::G2);
        }
    }

    /// PR #90 review: a configured wide control gear of G0 must survive a narrow -> wide switch
    /// (Rust startup and the Python port both keep it; only `N1..N3` fall back to G1).
    #[test]
    fn wide_reset_keeps_configured_g0_control_gear_and_maps_n_gears_to_g1() {
        for (configured, expected) in [
            (GearId::G0, GearId::G0),
            (GearId::G3, GearId::G3),
            (GearId::N2, GearId::G1),
        ] {
            let hub = SimChannelHub::new();
            let rig = hub.attach("IW2OHX-15");
            rig.set_cat_freq(Some(14_115_000.0), true);
            let mut cfg = EngineConfig::new("IW2OHX-15");
            cfg.narrow_only = false;
            cfg.control_gear = configured;
            let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();
            assert!(eng.set_narrow_only(true));
            assert!(eng.set_narrow_only(false));
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.control_gear, expected, "set_narrow_only, configured {configured:?}");
            st.apply_qsy_narrow_locked(true);
            st.apply_qsy_narrow_locked(false);
            assert_eq!(st.control_gear, expected, "QSY, configured {configured:?}");
        }
    }

    #[test]
    fn busy_ohfd_guard_is_pushed_only_on_change_and_never_blinds_an_overlapping_slot() {
        type Pushes = Arc<Mutex<Vec<Option<(f64, f64)>>>>;
        struct ExcludeRig {
            slots: Mutex<Vec<f32>>,
            pushes: Pushes,
        }
        impl L2RigBackend for ExcludeRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn get_narrow_slots_hz(&self) -> Vec<f32> {
                self.slots.lock().unwrap().clone()
            }
            fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
                let v: Vec<f32> = slots_hz.iter().map(|&f| f as f32).collect();
                *self.slots.lock().unwrap() = v.clone();
                Some(v)
            }
            fn set_busy_exclude_band_hz(&self, band_hz: Option<(f64, f64)>) {
                self.pushes.lock().unwrap().push(band_hz);
            }
        }

        let guard = Some((2480.0, 2720.0));
        // Default slots (2250 Hz occupies up to 2450 Hz) keep the guard; a 2600 Hz slot drops it.
        let defaults: Vec<f32> = ohf_proto::DEFAULT_NARROW_SLOTS_HZ.to_vec();
        assert_eq!(effective_busy_exclude_band(true, guard, &defaults), guard);
        assert_eq!(effective_busy_exclude_band(true, guard, &[600.0, 2600.0]), None);
        assert_eq!(effective_busy_exclude_band(false, guard, &defaults), None);

        let pushes: Pushes = Arc::new(Mutex::new(Vec::new()));
        let rig = Arc::new(ExcludeRig {
            slots: Mutex::new(defaults),
            pushes: Arc::clone(&pushes),
        });
        let mut cfg = EngineConfig::new("NT7S");
        cfg.narrow_only = true;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();
        pushes.lock().unwrap().clear();

        eng.set_ohfd_guard_band_hz(guard);
        for _ in 0..5 {
            eng.core.emit_status();
        }
        assert_eq!(
            *pushes.lock().unwrap(),
            vec![guard],
            "status emissions must not re-push an unchanged exclusion (it locks the BUSY detector)"
        );

        // A narrow slot inside the guard band must stay BUSY-monitored.
        eng.set_narrow_slots_hz(&[600.0, 2600.0]).unwrap();
        assert_eq!(pushes.lock().unwrap().last().copied(), Some(None));
        eng.stop();
    }

    #[test]
    fn ohfd_scans_should_pause_matches_link_status_predicate() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let eng = OpenHFLinkEngine::new(EngineConfig::new("NT7S"), rig, None, None).unwrap();
        let from_status = |e: &OpenHFLinkEngine| {
            let st = e.get_status();
            st.state != "IDLE" || st.rx_scans_shed_recent > 0
        };
        assert!(!eng.ohfd_scans_should_pause());
        assert_eq!(eng.ohfd_scans_should_pause(), from_status(&eng));
        for ls in [LinkState::Connecting, LinkState::Connected, LinkState::Disconnecting] {
            eng.core.state.lock().unwrap().link_state = ls;
            assert!(eng.ohfd_scans_should_pause(), "{ls:?}");
            assert_eq!(eng.ohfd_scans_should_pause(), from_status(&eng), "{ls:?}");
        }
        eng.core.state.lock().unwrap().link_state = LinkState::Idle;
        eng.stop();
    }

    #[test]
    fn abort_retries_defer_while_in_flight_is_active() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("K5PO");
        let mut cfg = EngineConfig::new("K5PO");
        cfg.ack_timeout_sec = 4.0;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();
        let seq = {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("NT7S").unwrap());
            st.peer_capabilities = vec![CAP_STREAM_ABORT.to_owned()];
            st.session_id = 7;
            st.open_stream_locked(2, "", true, false, 0).tx_buf = b"payload".to_vec();
            drop(st);
            eng.abort_stream(2, "tx").unwrap();
            let mut st = eng.core.state.lock().unwrap();
            let seq = st.unacked_aborts.last().expect("abort tracked").seq;
            st.pending_control_tx.clear(); // mark initial send transmitted
            let mut data = k5po_frame(FrameType::Data, 20975, 2);
            data.session_id = 7;
            st.set_in_flight_locked(data, GearId::N1, 57, Vec::new(), false, None);
            seq
        };

        // Even well past 2 * ack_timeout_sec, do not re-queue STREAM_RESUME while data is in flight.
        clock.advance(Duration::from_secs(20));
        eng.core.service_abort_retries(clock.now());
        {
            let st = eng.core.state.lock().unwrap();
            assert!(
                st.pending_control_tx.is_empty(),
                "must defer STREAM_RESUME abort retry while a frame is in flight"
            );
            assert_eq!(st.unacked_aborts[0].retries, 0);
        }

        // Once in_flight clears, the abort retry runs on schedule.
        eng.core.state.lock().unwrap().in_flight = None;
        eng.core.service_abort_retries(clock.now()); // arms sent_at
        clock.advance(Duration::from_secs(9));
        eng.core.service_abort_retries(clock.now());
        let st = eng.core.state.lock().unwrap();
        assert!(
            st.pending_control_tx.iter().any(|p| p.frame.seq == seq),
            "abort retry must resume once in_flight clears"
        );
        assert_eq!(st.unacked_aborts[0].retries, 1);
    }

    #[test]
    fn calibrate_tx_logs_tx_calibrate_event() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ohf_cal_log_test_{}_{}",
            std::process::id(),
            nanos
        ));
        let logger = Arc::new(FieldTrialLogger::new(&dir, "NT7S", false, 0).unwrap());
        let log_path = logger.log_path.clone();
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        rig.set_cat_freq(Some(21_165_000.0), true);
        let cfg = EngineConfig::new("NT7S");
        let eng = OpenHFLinkEngine::new(cfg, rig, None, Some(logger)).unwrap();

        eng.start_calibrate_tx("burst_g4", Some(1.0), Some(0.25))
            .unwrap();
        std::thread::sleep(Duration::from_millis(80));
        eng.stop_calibrate_tx();

        let text = std::fs::read_to_string(&log_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let cal: JsonValue = text
            .lines()
            .filter_map(|l| serde_json::from_str::<JsonValue>(l).ok())
            .find(|v| v.get("kind").and_then(JsonValue::as_str) == Some("tx_calibrate"))
            .expect("expected tx_calibrate JSONL event");
        assert_eq!(cal.get("mode").and_then(JsonValue::as_str), Some("burst_g4"));
        assert_eq!(cal.get("gear").and_then(JsonValue::as_str), Some("G4"));
        assert_eq!(cal.get("seq").and_then(JsonValue::as_i64), Some(1));
        assert_eq!(cal.get("tx_gain").and_then(JsonValue::as_f64), Some(0.25));
        assert_eq!(cal.get("keyed").and_then(JsonValue::as_bool), Some(true));
    }

    #[test]
    fn ml_acm_dgram_isolation_bandwidth_reset_and_shadow_invariance() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let mut cfg = EngineConfig::new("NT7S");
        cfg.acm_mode = AcmMode::Shadow;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        let make_rx = |snr: f64, evm: f64| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.1,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };

        // Active QSO with W7AW on +24 dB clean path.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 42;
            let rx_hi = make_rx(24.0, -24.0);
            let classic_pair = st.reply_and_rec_gear_locked(&rx_hi, false, GearId::G2);
            let shadow_pair = st.reply_and_rec_gear_for_session_locked(
                10.0,
                &rx_hi,
                false,
                GearId::G2,
                true,
                false,
            );
            assert_eq!(
                shadow_pair, classic_pair,
                "Shadow mode must return identical on-air gears to Classic"
            );
            assert!(
                st.last_ml_decision.is_some(),
                "Shadow mode must still compute last_ml_decision"
            );
        }
        let ml_before_dgram = eng.core.state.lock().unwrap().last_ml_decision.unwrap();

        // Connectionless DGRAM ACK from a third-party weak station (session_id = 0, dst != W7AW)
        // must NOT pollute the active QSO's RxChannelTracker or overwrite last_ml_decision.
        let rx_third_party = make_rx(-6.0, 3.0);
        eng.core.send_sack(
            CallsignAddress::parse("K7XYZ").unwrap(),
            99,
            true,
            0,
            &rx_third_party,
            None,
            USB_CARRIER_HZ as f64,
            0,
            None,
            0,
            false,
            false,
        );
        {
            let st = eng.core.state.lock().unwrap();
            let ml_after = st.last_ml_decision.expect("session ML decision preserved");
            assert_eq!(ml_after.rec_gear, ml_before_dgram.rec_gear);
            assert_eq!(ml_after.p_rv0, ml_before_dgram.p_rv0);
        }

        // Switching narrow_only mid-session resets RxChannelTracker and clears last_ml_decision.
        assert!(eng.set_narrow_only(true));
        {
            let st = eng.core.state.lock().unwrap();
            assert!(
                st.last_ml_decision.is_none(),
                "set_narrow_only must clear stale ML decision"
            );
        }
    }

    #[test]
    fn ml_acm_grok_review_guards_short_burst_bridge_same_peer_dgram_qsy_and_mode_reset() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("NT7S");
        let mut cfg = EngineConfig::new("NT7S");
        cfg.acm_mode = AcmMode::Ml;
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();

        let make_rx = |snr: f64, evm: f64, gear: GearId, narrow_hdr: bool| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(ohf_phy::BurstHeader {
                callsign: "W7AW".to_owned(),
                gear_id: gear,
                narrow_mode: narrow_hdr,
                n_payload_blocks: 1,
                seq_num: 1,
                version: 2,
                rv: 0,
                payload_len: 128,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.1,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };

        // 1. Wide session hearing a narrow N1 burst at ~8 dB narrow SNR must preserve Classic's
        //    narrow-in-wide bridge (stay N1/G0 rather than running the wide GBDT).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("W7AW").unwrap());
            st.session_id = 42;
            let rx_n1 = make_rx(7.0, -6.5, GearId::N1, true);
            let (_, classic_rec) = st.reply_and_rec_gear_locked(&rx_n1, false, GearId::G2);
            let (_, ml_rec) = st.reply_and_rec_gear_for_session_locked(
                5.0,
                &rx_n1,
                false,
                GearId::G2,
                true,
                false,
            );
            assert!(
                matches!(classic_rec, GearId::G0 | GearId::N1),
                "Classic narrow bridge expects G0/N1 at 7 dB narrow SNR, got {classic_rec:?}"
            );
            assert_eq!(
                ml_rec, classic_rec,
                "ML mode must preserve Classic narrow-in-wide bridge"
            );
            assert!(st.last_ml_decision.is_none());
        }

        // 2. Short burst / failed burst cap (`allow_ml_upshift_above_classic = false`,
        //    `is_connect_handshake = false`) must exercise `min(ml_dec, classic_rec)` and never
        //    recommend a gear above Classic's SNR/EVM recommendation.
        {
            let mut st = eng.core.state.lock().unwrap();
            // Marginal SNR where Classic holds lower than an aggressive GBDT guess:
            let rx_short = make_rx(19.5, -18.5, GearId::G2, false);
            let (_, classic_rec) = st.reply_and_rec_gear_locked(&rx_short, false, GearId::G2);
            let (_, capped_rec) = st.reply_and_rec_gear_for_session_locked(
                10.0,
                &rx_short,
                false,
                GearId::G2,
                false,
                false,
            );
            let cl_idx = crate::acm::GEAR_LADDER
                .iter()
                .position(|g| g.gear_id == classic_rec)
                .unwrap();
            let ml_idx = crate::acm::GEAR_LADDER
                .iter()
                .position(|g| g.gear_id == capped_rec)
                .unwrap();
            assert!(
                ml_idx <= cl_idx,
                "short-tail ML rec ({capped_rec:?}) must never exceed Classic ({classic_rec:?})"
            );
        }

        // Seed a clean high-SNR full DATA_BURST observation into the tracker.
        let rx_hi = make_rx(26.0, -25.0, GearId::G4, false);
        eng.core.send_sack(
            CallsignAddress::parse("W7AW").unwrap(),
            10,
            true,
            0,
            &rx_hi,
            None,
            USB_CARRIER_HZ as f64,
            42,
            Some(0b11111),
            5,
            false,
            true,
        );
        let ml_seeded = eng
            .core
            .state
            .lock()
            .unwrap()
            .last_ml_decision
            .expect("full DATA_BURST populates last_ml_decision");

        // 3. Same-peer connectionless DGRAM (`session_id = 0`, dst == active QSO peer W7AW)
        //    must NOT mutate RxChannelTracker or last_ml_decision.
        let rx_weak = make_rx(-6.0, 3.0, GearId::G1, false);
        eng.core.send_sack(
            CallsignAddress::parse("W7AW").unwrap(),
            77,
            true,
            0,
            &rx_weak,
            None,
            USB_CARRIER_HZ as f64,
            0,
            None,
            0,
            false,
            false,
        );
        {
            let st = eng.core.state.lock().unwrap();
            let after = st.last_ml_decision.expect("preserved after same-peer DGRAM");
            assert_eq!(after.rec_gear, ml_seeded.rec_gear);
            assert_eq!(after.p_rv0, ml_seeded.p_rv0);
        }

        // 4. Duplicate DATA SACK (`force_robust = true`) must NOT mutate tracker/last_ml_decision.
        eng.core.send_sack(
            CallsignAddress::parse("W7AW").unwrap(),
            10,
            true,
            0,
            &rx_weak,
            None,
            USB_CARRIER_HZ as f64,
            42,
            Some(0b11111),
            5,
            true,
            false,
        );
        {
            let st = eng.core.state.lock().unwrap();
            let after = st.last_ml_decision.expect("preserved after duplicate SACK");
            assert_eq!(after.rec_gear, ml_seeded.rec_gear);
            assert_eq!(after.p_rv0, ml_seeded.p_rv0);
        }

        // 5. Same-bandwidth frequency QSY commit resets RxChannelTracker and last_ml_decision.
        {
            let mut st = eng.core.state.lock().unwrap();
            let now = eng.core.clock.now();
            st.qsy_state = QsyState::Probing {
                role: QsyRole::Initiator,
                qid: 9,
                peer: "W7AW".to_owned(),
                old_freq_hz: 14_105_000.0,
                old_narrow: false,
                target_freq_hz: 14_115_000.0,
                target_narrow: false,
                fallback_sec: 20,
                is_cross_band: false,
                reason: "qrm".to_owned(),
                advisory: None,
                next_probe_at: Some(now + Duration::from_secs(5)),
                probes_sent: 1,
                deadline: now + Duration::from_secs(20),
            };
        }
        eng.core.maybe_commit_qsy_from_peer_frame();
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(
                st.last_ml_decision.is_none(),
                "same-bandwidth QSY commit must clear last_ml_decision"
            );
            let h = st.rx_channel_tracker.observe(50.0, &rx_hi, false);
            assert_eq!(
                h.dt_since_prev_sec, 0.0,
                "same-bandwidth QSY commit must reset RxChannelTracker"
            );
        }

        // 6. Round-tripping ml -> classic -> ml resets RxChannelTracker so stale history isn't reused.
        eng.set_acm_mode(AcmMode::Classic);
        eng.set_acm_mode(AcmMode::Ml);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.last_ml_decision.is_none());
            let h = st.rx_channel_tracker.observe(80.0, &rx_hi, false);
            assert_eq!(
                h.dt_since_prev_sec, 0.0,
                "ml -> classic -> ml must reset RxChannelTracker"
            );
        }

        // 7. Phase B 7-rung narrow (`narrow_only && peer_narrow_v2`) runs active ML (`gbdt-v2`),
        //    populating `last_ml_decision`, selecting N4/N5 on strong clean narrow bursts, and
        //    enforcing explicit `--max-gear N4` ceilings.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.narrow_only = true;
            st.peer_narrow_v2 = true;
            st.acm.narrow_only = true;
            st.acm.set_extended_narrow(true);
            st.rx_channel_tracker.reset();
            st.last_ml_decision = None;
            let rx_pb_hi = make_rx(24.0, -23.0, GearId::N2H, true);
            let (_, pb_rec) = st.reply_and_rec_gear_for_session_locked(
                100.0,
                &rx_pb_hi,
                true,
                GearId::N1,
                true,
                false,
            );
            let dec = st
                .last_ml_decision
                .expect("Phase B narrow ML must populate last_ml_decision");
            assert_eq!(dec.rec_gear, pb_rec);
            assert!(
                matches!(pb_rec, GearId::N4 | GearId::N5),
                "Phase B narrow ML at +24 dB clean should recommend N4/N5, got {pb_rec:?}"
            );

            // Explicit ceiling (`max_idx = N4`) must never recommend N5.
            st.acm = AcmController::new(GearId::N1, GearId::G0, GearId::N4, true, true, 0.35)
                .with_mode(AcmMode::Ml);
            let (_, capped_pb) = st.reply_and_rec_gear_for_session_locked(
                115.0,
                &rx_pb_hi,
                true,
                GearId::N1,
                true,
                false,
            );
            assert_ne!(
                capped_pb,
                GearId::N5,
                "Phase B narrow ML must enforce explicit --max-gear N4"
            );
        }
    }

    #[test]
    fn connecting_promotes_to_connected_on_matching_session_data_and_data_burst_issue_110() {
        let hub = SimChannelHub::new();
        let rig = hub.attach("HB9BRJ");
        let events = Arc::new(Mutex::new(Vec::<String>::new()));
        let ev_st = Arc::clone(&events);
        let ev_rx = Arc::clone(&events);
        let cfg = EngineConfig::new("HB9BRJ");
        let eng = OpenHFLinkEngine::new(cfg, rig, None, None).unwrap();
        eng.update_callbacks(|cbs| {
            cbs.on_state_change = Some(Arc::new(move |state, peer| {
                ev_st
                    .lock()
                    .unwrap()
                    .push(format!("state:{state}:{}", peer.unwrap_or("")));
            }));
            cbs.on_stream_data = Some(Arc::new(move |sid, _off, data, _fin| {
                ev_rx
                    .lock()
                    .unwrap()
                    .push(format!("data:{sid}:{}", String::from_utf8_lossy(&data)));
            }));
        });

        let rx_ok = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(ohf_phy::BurstHeader {
                callsign: "HB9AK-1".to_owned(),
                gear_id: GearId::G1,
                narrow_mode: false,
                n_payload_blocks: 1,
                seq_num: 16362,
                version: 2,
                rv: 0,
                payload_len: 118,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 18.0,
            evm_db: -14.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.4,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pkt = RxBurstPacket::from_baseband(vec![], USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide);
        let rms = CallsignAddress::parse("HB9AK-1").unwrap();
        let me = CallsignAddress::parse("HB9BRJ").unwrap();

        // Put engine into CONNECTING with an active in-flight CONNECT and sid=0x2345.
        eng.connect("HB9AK-1", None, None).unwrap();
        let sid = {
            let mut st = eng.core.state.lock().unwrap();
            st.session_id = 0x2345;
            st.link_state = LinkState::Connecting;
            st.session_id
        };
        events.lock().unwrap().clear();

        // 1. Stale/wrong session_id (and sid=0) while CONNECTING must NOT promote or deliver.
        for bad_sid in [0u16, 0x9999u16] {
            let mut bad = L2Frame::new(FrameType::Data, rms.clone(), me.clone());
            bad.session_id = bad_sid;
            bad.seq = 100;
            bad.stream_id = StreamId::Winlink as u8;
            bad.payload = b"[WL2K-STALE]\r".to_vec();
            eng.core.handle_data(&bad, &rx_ok, &pkt);
            assert_eq!(eng.link_state(), LinkState::Connecting);
            assert!(events.lock().unwrap().is_empty());
        }

        // 2. Valid DATA from target peer matching exact non-zero session_id promotes CONNECTING -> CONNECTED,
        //    clears in-flight CONNECT, emits CONNECTED *before* delivering the banner, and queues SACK.
        let mut banner = L2Frame::new(FrameType::Data, rms.clone(), me.clone());
        banner.session_id = sid;
        banner.seq = 16362;
        banner.stream_id = StreamId::Winlink as u8;
        banner.payload = b"[WL2K-5.0-B2FWIHJM$]\r".to_vec();
        eng.core.handle_data(&banner, &rx_ok, &pkt);

        assert_eq!(eng.link_state(), LinkState::Connected);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_none(), "in-flight CONNECT must be cleared on implicit promotion");
            assert!(
                st.pending_control_tx
                    .iter()
                    .any(|c| c.frame.ftype == FrameType::Sack),
                "SACK must be queued for the banner DATA frame"
            );
        }
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "state:CONNECTED:HB9AK-1".to_owned(),
                "data:5:[WL2K-5.0-B2FWIHJM$]\r".to_owned(),
            ],
            "CONNECTED state event must fire strictly before B2F stream data"
        );

        // 2b. A late matching-session CONN_ACK arriving after implicit promotion must hydrate
        //     peer capabilities, zstd, wide-N1 bridge, and ACM feedback without re-emitting CONNECTED.
        events.lock().unwrap().clear();
        let mut late_ack = L2Frame::new(FrameType::ConnAck, rms.clone(), me.clone());
        late_ack.session_id = sid;
        late_ack.seq = 16363;
        late_ack.flags = FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP;
        late_ack.meta = vec![
            (
                CborValue::Text("comp".to_owned()),
                CborValue::Array(vec![
                    CborValue::Text("zstd".to_owned()),
                    CborValue::Text("zlib".to_owned()),
                ]),
            ),
            (
                CborValue::Text("caps".to_owned()),
                CborValue::Array(vec![CborValue::Text("winlink".to_owned())]),
            ),
            (CborValue::Text("snr".to_owned()), CborValue::Integer(19.into())),
            (
                CborValue::Text("rec_gear".to_owned()),
                CborValue::Text("G5".to_owned()),
            ),
        ];
        eng.core.handle_conn_ack(&late_ack);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.conn_ack_received);
            assert!(st.peer_supports_zstd, "late CONN_ACK must hydrate peer_supports_zstd");
            assert!(st.peer_wide_n1_bridge, "late CONN_ACK must hydrate peer_wide_n1_bridge");
            assert!(
                st.peer_capabilities.iter().any(|c| c == "winlink")
                    && st.peer_capabilities.iter().any(|c| c == "stream_abort"),
                "late CONN_ACK must hydrate peer_capabilities: {:?}",
                st.peer_capabilities
            );
            assert_eq!(
                st.acm.current_gear().gear_id,
                GearId::G5,
                "late CONN_ACK must apply peer rec_gear"
            );
        }
        assert!(
            events.lock().unwrap().is_empty(),
            "late CONN_ACK must NOT re-emit a duplicate CONNECTED state event"
        );
        // A duplicate second CONN_ACK must be ignored (must not overwrite hydrated caps).
        let mut dup_ack = L2Frame::new(FrameType::ConnAck, rms.clone(), me.clone());
        dup_ack.session_id = sid;
        dup_ack.seq = 16364;
        eng.core.handle_conn_ack(&dup_ack);
        assert!(
            eng.core.state.lock().unwrap().peer_supports_zstd,
            "duplicate CONN_ACK after hydration must be ignored"
        );

        // 3. Same implicit promotion for DATA_BURST (including narrow mode promotion).
        eng.abort();
        eng.connect("HB9AK-1", None, None).unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.session_id = 0x5678;
            st.link_state = LinkState::Connecting;
            st.narrow_only = false;
        }
        events.lock().unwrap().clear();

        let mut burst = L2Frame::new(FrameType::DataBurst, rms, me);
        burst.session_id = 0x5678;
        burst.seq = 16401;
        burst.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        burst.subframes = vec![SubFrame {
            stream_id: StreamId::Winlink as u8,
            flags: 0,
            stream_offset: 0,
            payload: b"PQ 12345678\r".to_vec(),
        }];
        eng.core.handle_data_burst(&burst, &rx_ok, &pkt);
        assert_eq!(eng.link_state(), LinkState::Connected);
        assert!(
            eng.is_narrow_only(),
            "narrow DATA_BURST implicit promotion must switch session to narrow"
        );
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "state:CONNECTED:HB9AK-1".to_owned(),
                "data:5:PQ 12345678\r".to_owned(),
            ]
        );
    }

    #[test]
    fn narrow_v2_capability_negotiation_and_short_sack_stepdown() {
        let (eng, _rig) = make_engine("NT7S", true);
        let peer = CallsignAddress::parse("K5PO").unwrap();
        let me = CallsignAddress::parse("NT7S").unwrap();

        let make_rx = |snr: f64, evm: f64| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                callsign: "K5PO".to_owned(),
                gear_id: GearId::N1,
                narrow_mode: true,
                n_payload_blocks: 6,
                seq_num: 10,
                version: 2,
                rv: 0,
                payload_len: 100,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.2,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let pkt = RxBurstPacket::from_baseband(vec![], USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Narrow);

        // 1. Outbound CONNECT advertises FLAG_NARROW_V2.
        eng.connect("K5PO", None, None).unwrap();
        let conn_flags = eng
            .core
            .state
            .lock()
            .unwrap()
            .in_flight
            .as_ref()
            .expect("CONNECT in flight")
            .frame
            .flags;
        assert_ne!(conn_flags & FLAG_NARROW_V2, 0, "CONNECT must advertise FLAG_NARROW_V2");

        // 2. Legacy CONN_ACK (WITHOUT FLAG_NARROW_V2): must keep legacy 4-rung ladder & full L2 SACKs.
        let mut legacy_ack = L2Frame::new(FrameType::ConnAck, peer.clone(), me.clone());
        legacy_ack.session_id = eng.core.state.lock().unwrap().session_id;
        legacy_ack.seq = 1;
        legacy_ack.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        legacy_ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Integer(22.into())),
            cbor_kv("rec_gear", CborValue::Text("N3".to_owned())),
        ];
        eng.core.handle_conn_ack(&legacy_ack);
        let sid = {
            let mut st = eng.core.state.lock().unwrap();
            assert!(!st.peer_narrow_v2, "legacy peer must not set peer_narrow_v2");
            assert!(!st.acm.extended_narrow, "legacy peer must stay on 4-rung ladder");
            assert_eq!(st.acm.current_gear().gear_id, GearId::N3);
            let rx_hi = make_rx(22.0, -24.0);
            let (_, rec) = st.reply_and_rec_gear_locked(&rx_hi, true, GearId::N1);
            assert_eq!(rec, GearId::N3, "must never recommend Phase B gear to legacy peer");
            st.pending_control_tx.clear();
            st.session_id
        };
        let rx_hi = make_rx(22.0, -24.0);
        eng.core.send_sack(
            peer.clone(),
            10,
            true,
            0,
            &rx_hi,
            Some(true),
            USB_CARRIER_HZ as f64,
            sid,
            None,
            5,
            false,
            false,
        );
        assert!(
            eng.core
                .state
                .lock()
                .unwrap()
                .pending_control_tx
                .last()
                .unwrap()
                .short_sack
                .is_none(),
            "must never send ShortSack to legacy peer"
        );

        // 3. Phase B CONNECT (WITH FLAG_NARROW_V2): enables extended 7-rung ladder & Short-SACK step-down.
        eng.abort();
        let mut v2_conn = L2Frame::new(FrameType::Connect, peer.clone(), me.clone());
        v2_conn.session_id = 0x5544;
        v2_conn.seq = 5;
        v2_conn.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8()
            | FLAG_NARROW_V2;
        let rx_conn = make_rx(17.0, -20.0);
        eng.core
            .handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.peer_narrow_v2);
            assert!(st.acm.extended_narrow);
            assert!(
                st.peer_capabilities.iter().any(|c| c == CAP_NARROW_V2),
                "peer_capabilities must include narrow_v2"
            );
            let conn_ack = st.pending_control_tx.pop().expect("CONN_ACK queued");
            assert_ne!(
                conn_ack.frame.flags & FLAG_NARROW_V2,
                0,
                "CONN_ACK must advertise FLAG_NARROW_V2"
            );
        }

        // High-SNR clean ACK -> Fast QPSK Short-SACK (robust_bpsk = false).
        let rx_hi = make_rx(14.0, -16.0);
        eng.core.send_sack(
            peer.clone(),
            20,
            true,
            0,
            &rx_hi,
            Some(true),
            USB_CARRIER_HZ as f64,
            0x5544,
            None,
            5,
            false,
            false,
        );
        let ss_fast = eng
            .core
            .state
            .lock()
            .unwrap()
            .pending_control_tx
            .pop()
            .unwrap()
            .short_sack
            .expect("Phase B clean ACK must use ShortSack");
        assert!(!ss_fast.robust_bpsk, "SNR >= 6.5 dB clean ACK uses Fast QPSK Short-SACK");
        assert_eq!(ss_fast.rec_gear, GearId::N2H);

        // First force_robust (lost SACK) -> steps down to Robust pi/2-BPSK Short-SACK.
        eng.core.send_sack(
            peer.clone(),
            20,
            true,
            0,
            &rx_hi,
            Some(true),
            USB_CARRIER_HZ as f64,
            0x5544,
            None,
            5,
            true,
            false,
        );
        let ss_rob = eng
            .core
            .state
            .lock()
            .unwrap()
            .pending_control_tx
            .pop()
            .unwrap()
            .short_sack
            .expect("1st force_robust uses Robust BPSK Short-Sack");
        assert!(ss_rob.robust_bpsk, "1st force_robust must step down to Robust BPSK");

        // Second consecutive force_robust -> steps all the way down to Legacy G0 full SACK.
        eng.core.send_sack(
            peer.clone(),
            20,
            true,
            0,
            &rx_hi,
            Some(true),
            USB_CARRIER_HZ as f64,
            0x5544,
            None,
            5,
            true,
            false,
        );
        let ss_legacy = eng
            .core
            .state
            .lock()
            .unwrap()
            .pending_control_tx
            .pop()
            .unwrap();
        assert!(
            ss_legacy.short_sack.is_none() && ss_legacy.gear_id == GearId::G0,
            "2nd force_robust must fall back to Legacy G0 SACK"
        );

        // 4. Asymmetric POTA dup-CONNECT CONN_ACK step-down:
        //    Phase B peer (FLAG_NARROW_V2): N1 -> N0 -> G0 -> G0.
        eng.abort();
        let mut p_conn = L2Frame::new(FrameType::Connect, peer.clone(), me.clone());
        p_conn.session_id = 0x7711;
        p_conn.seq = 1;
        p_conn.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8()
            | FLAG_NARROW_V2;
        let rx_loud = make_rx(16.0, -19.0);
        let mut gears_v2 = Vec::new();
        for seq in 1u16..=4 {
            p_conn.seq = seq;
            eng.core
                .handle_connect(&p_conn, rx_loud.header.as_ref().unwrap(), &rx_loud, &pkt);
            gears_v2.push(
                eng.core
                    .state
                    .lock()
                    .unwrap()
                    .pending_control_tx
                    .pop()
                    .unwrap()
                    .gear_id,
            );
        }
        assert_eq!(
            gears_v2,
            vec![GearId::N1, GearId::N0, GearId::G0, GearId::G0],
            "Phase B dup CONNECT must step CONN_ACK down N1 -> N0 -> G0"
        );

        //    Legacy peer (no FLAG_NARROW_V2): N1 -> G0 -> G0 (never N0).
        eng.abort();
        p_conn.session_id = 0x7722;
        p_conn.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        let mut gears_leg = Vec::new();
        for seq in 1u16..=3 {
            p_conn.seq = seq;
            eng.core
                .handle_connect(&p_conn, rx_loud.header.as_ref().unwrap(), &rx_loud, &pkt);
            gears_leg.push(
                eng.core
                    .state
                    .lock()
                    .unwrap()
                    .pending_control_tx
                    .pop()
                    .unwrap()
                    .gear_id,
            );
        }
        assert_eq!(
            gears_leg,
            vec![GearId::N1, GearId::G0, GearId::G0],
            "Legacy peer dup CONNECT must step CONN_ACK directly N1 -> G0"
        );

        //    Wide session (100 W caller -> 5 W QRP): G1 -> N1 -> G0.
        let (eng_w, _rig_w) = make_engine("NT7S", false);
        let mut rx_w = make_rx(14.0, -16.0);
        if let Some(h) = rx_w.header.as_mut() {
            h.gear_id = GearId::G1;
            h.narrow_mode = false;
        }
        let pkt_w = RxBurstPacket::from_baseband(vec![], USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide);
        let mut w_conn = L2Frame::new(FrameType::Connect, peer.clone(), me.clone());
        w_conn.session_id = 0x7733;
        let mut gears_w = Vec::new();
        for seq in 1u16..=3 {
            w_conn.seq = seq;
            eng_w
                .core
                .handle_connect(&w_conn, rx_w.header.as_ref().unwrap(), &rx_w, &pkt_w);
            gears_w.push(
                eng_w
                    .core
                    .state
                    .lock()
                    .unwrap()
                    .pending_control_tx
                    .pop()
                    .unwrap()
                    .gear_id,
            );
        }
        assert_eq!(
            gears_w,
            vec![GearId::G1, GearId::N1, GearId::G0],
            "Wide dup CONNECT must step CONN_ACK down G1 -> N1 -> G0"
        );

        // 5. Review-hardening regressions:
        // 5a. Short-SACK recovers to Fast QPSK after a routine HARQ NACK (`ok=false`) or `< 6.5 dB` dip
        //     (must NOT latch permanently on Robust BPSK).
        eng.abort();
        v2_conn.session_id = 0x5588;
        eng.core
            .handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        eng.core.state.lock().unwrap().pending_control_tx.clear();
        let rx_hi = make_rx(14.0, -16.0);
        // Routine HARQ NACK -> Robust BPSK (1.88 s)
        eng.core.send_sack(peer.clone(), 30, false, 1, &rx_hi, Some(true), USB_CARRIER_HZ as f64, 0x5588, None, 5, false, false);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().short_sack.unwrap().robust_bpsk);
        // Next clean high-SNR ACK -> MUST recover immediately to Fast QPSK (1.48 s)!
        eng.core.send_sack(peer.clone(), 31, true, 0, &rx_hi, Some(true), USB_CARRIER_HZ as f64, 0x5588, None, 5, false, false);
        assert!(
            !eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().short_sack.unwrap().robust_bpsk,
            "clean burst after HARQ NACK must recover to Fast QPSK Short-SACK"
        );
        // 5b. Connected peer sending connectionless DGRAM (`session_id == 0`) or third-party legacy
        //     DGRAM must get a full L2 SACK (NOT ShortSack) and legacy `rec_gear` (<= N3).
        eng.core.send_sack(peer.clone(), 32, true, 0, &make_rx(22.0, -24.0), Some(true), USB_CARRIER_HZ as f64, 0, None, 0, false, false);
        let dgram_ctrl = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert!(dgram_ctrl.short_sack.is_none(), "session_id=0 DGRAM must not send ShortSack");
        assert_eq!(dgram_ctrl.frame.meta_get("rec_gear").and_then(cbor_as_str), Some("N3"));
        let third = CallsignAddress::parse("W1AW").unwrap();
        eng.core.send_sack(third, 33, true, 0, &make_rx(22.0, -24.0), Some(true), USB_CARRIER_HZ as f64, 0, None, 0, false, false);
        let third_ctrl = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert!(third_ctrl.short_sack.is_none());
        assert_eq!(third_ctrl.frame.meta_get("rec_gear").and_then(cbor_as_str), Some("N3"));
        // 5c. `sub_count > 8` or `ack_bitmap > 0xFF` falls back to full L2 SACK.
        eng.core.send_sack(peer.clone(), 34, false, 0, &rx_hi, Some(true), USB_CARRIER_HZ as f64, 0x5588, Some(0x101), 9, false, false);
        assert!(eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().short_sack.is_none());
        // 5d. Mid-session QSY (`apply_qsy_narrow_locked`) preserves `extended_narrow` when `peer_narrow_v2`.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.narrow_locked = false;
            st.apply_qsy_narrow_locked(false);
            assert!(!st.narrow_only);
            st.apply_qsy_narrow_locked(true);
            assert!(st.narrow_only && st.acm.extended_narrow, "QSY back to narrow must restore extended_narrow");
        }
        // 5e. Dup-CONNECT prunes a still-queued superseded `ConnAck` instead of queuing two back-to-back.
        eng.abort();
        v2_conn.session_id = 0x5599;
        v2_conn.seq = 1;
        eng.core.handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        v2_conn.seq = 2;
        eng.core.handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        {
            let st = eng.core.state.lock().unwrap();
            let cacks: Vec<GearId> = st
                .pending_control_tx
                .iter()
                .filter(|c| c.frame.ftype == FrameType::ConnAck)
                .map(|c| c.gear_id)
                .collect();
            assert_eq!(cacks, vec![GearId::N0], "dup CONNECT must replace queued N1 ConnAck with N0");
        }
        // 5f. Explicit Phase B `initial_gear` on outbound `connect` stays on legacy ladder until CONN_ACK.
        eng.abort();
        eng.connect("K5PO", Some(GearId::N2H), None).unwrap();
        assert!(!eng.core.state.lock().unwrap().acm.extended_narrow, "outbound connect must wait for FLAG_NARROW_V2");
        // 5g. `qsy_proposal_timing` treats all Phase B narrow gears as narrow (9.0, 30.0).
        for g in [GearId::N0, GearId::N1H, GearId::N2H, GearId::N4, GearId::N5] {
            assert_eq!(crate::qsy::qsy_proposal_timing(g), (9.0, 30.0));
        }

        // 6. Grok review regressions:
        // 6a. Compact 8-byte binary SACK round-trips ALL 16 gears (including N0, N1H, N2H, N4, N5)
        //     in exact 32 bytes without rewriting N0->G0 or N1H/N2H->N2.
        for &g in &GearId::ALL {
            let mut f = L2Frame::new(FrameType::Sack, me.clone(), peer.clone());
            f.seq = 40;
            f.session_id = 0x5588;
            f.flags = FrameFlags {
                narrow: g.is_narrow(),
                ..Default::default()
            }
            .to_u8();
            f.meta = vec![
                cbor_kv("ack_seq", CborValue::Integer(40.into())),
                cbor_kv("ok", CborValue::Bool(true)),
                cbor_kv("next_rv", CborValue::Integer(0.into())),
                cbor_kv("sub_count", CborValue::Integer(3.into())),
                cbor_kv("ack_bitmap", CborValue::Integer(0b111.into())),
                cbor_kv("rec_gear", CborValue::Text(g.as_str().to_owned())),
                cbor_kv("snr", CborValue::Float(10.5)),
                cbor_kv("evm", CborValue::Float(-14.0)),
            ];
            let wire = pack_l2_frame(&f).expect("pack compact SACK");
            assert_eq!(wire.len(), crate::frames::L2_HDR_BYTES + 8, "compact SACK must stay 32 B for {g:?}");
            let dec = unpack_l2_frame(&wire).expect("unpack compact SACK");
            assert_eq!(
                dec.meta_get("rec_gear").and_then(cbor_as_str),
                Some(g.as_str()),
                "compact SACK rec_gear round-trip failed for {g:?}"
            );
        }

        // 6b. Short-SACK fallback to legacy G0 SACK preserves N0 / N1H / N2H across wire pack/unpack.
        eng.abort();
        v2_conn.session_id = 0x55AA;
        v2_conn.seq = 1;
        eng.core
            .handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        eng.core.state.lock().unwrap().pending_control_tx.clear();
        let rx_3db = make_rx(3.0, -5.0); // recommends N0 on Phase B ladder
        // 1st force_robust -> Robust BPSK Short-SACK; 2nd force_robust -> G0 full L2 SACK fallback.
        eng.core.send_sack(peer.clone(), 50, true, 0, &rx_3db, Some(true), USB_CARRIER_HZ as f64, 0x55AA, None, 2, true, false);
        let _ = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        eng.core.send_sack(peer.clone(), 50, true, 0, &rx_3db, Some(true), USB_CARRIER_HZ as f64, 0x55AA, None, 2, true, false);
        let fb_ctrl = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert!(fb_ctrl.short_sack.is_none() && fb_ctrl.gear_id == GearId::G0);
        let fb_wire = pack_l2_frame(&fb_ctrl.frame).expect("pack fallback G0 SACK");
        let fb_dec = unpack_l2_frame(&fb_wire).expect("unpack fallback G0 SACK");
        assert_eq!(
            fb_dec.meta_get("rec_gear").and_then(cbor_as_str),
            Some("N0"),
            "G0 fallback SACK must preserve N0 (not rewrite to G0)"
        );

        // 6c. Short-SACK RX MUST be bound to `session_carrier_hz` (±150 Hz); a bound one also
        //     proves the peer is v2 (missed CONN_ACK + #110 implicit promotion).
        eng.abort();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.narrow_only = true;
            st.peer_narrow_v2 = false; // CONN_ACK missed: v2 not yet learned
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x6677;
            st.session_carrier_hz = 600.0;
            let s = st.open_stream_locked(2, "file", false, false, 0);
            s.tx_acked_offset = 0;
            let mut df = L2Frame::new(FrameType::Data, me.clone(), peer.clone());
            df.seq = 77;
            df.stream_id = 2;
            df.session_id = 0x6677;
            df.stream_offset = 0;
            df.payload = vec![0x42; 200];
            st.set_in_flight_locked(df, GearId::N1, 200, vec![0x42; 200], false, None);
        }
        let ss_spoof = ohf_phy::framing::ShortSack {
            session_id: 0x6677,
            ack_seq: 77,
            ok: true,
            next_rv: 0,
            sub_count: 1,
            ack_bitmap: 0x01,
            rec_gear: GearId::N5,
            snr_db: Some(20.0),
            evm_db: Some(-22.0),
            robust_bpsk: false,
        };
        let phy = ohf_phy::modem::HarqPhyModem::new(16);
        let ss_bb = phy
            .encode_narrow_short_sack(&ss_spoof, 600.0, -3.0)
            .baseband_iq;
        let ss_pkt_600 =
            RxBurstPacket::from_baseband(ss_bb.clone(), 600.0, ohf_phy::DecodeMode::Narrow);
        // Deliver Short-SACK on WRONG slot (2250 Hz vs 600 Hz) -> MUST NOT ACK!
        let ss_pkt_wrong_slot =
            RxBurstPacket::from_baseband(ss_bb, 2250.0, ohf_phy::DecodeMode::Narrow);
        eng.core.handle_rx_packet(ss_pkt_wrong_slot);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_some(), "Short-SACK on wrong carrier slot must not clear in_flight");
            assert_eq!(st.streams.get(&2).unwrap().tx_acked_offset, 0);
        }
        // Deliver same Short-SACK on matching slot (600 Hz) with peer_narrow_v2 still false (missed
        // CONN_ACK) -> MUST ACK, advance tx_acked_offset to 200 and learn peer_narrow_v2!
        eng.core.handle_rx_packet(ss_pkt_600);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.in_flight.is_none(), "bound Short-SACK on session slot must clear in_flight");
            assert_eq!(st.streams.get(&2).unwrap().tx_acked_offset, 200);
            assert!(st.peer_narrow_v2, "bound Short-SACK must mark the peer as narrow_v2");
        }

        // 6d. Heard-list narrow recommendation uses Phase B extended ladder (recommends N5 at 22 dB).
        let rx_heard_hi = make_rx(22.0, -24.0);
        eng.core.record_heard_and_spot(
            "W1AW",
            &rx_heard_hi,
            &pkt,
            "DGRAM",
            "CQ",
            "",
            None,
            0,
            Some(0),
            false,
        );
        assert_eq!(
            eng.core.state.lock().unwrap().heard.get("W1AW").unwrap().rec_narrow_gear,
            GearId::N5,
            "heard-list narrow recommendation at 22 dB must use Phase B ladder (N5)"
        );

        // 6e. Compact SACK clears pre-set FLAG_NARROW when rec_gear is G1..G7.
        let mut f_g2 = L2Frame::new(FrameType::Sack, me, peer);
        f_g2.seq = 41;
        f_g2.session_id = 0x5588;
        f_g2.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        f_g2.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(41.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("rec_gear", CborValue::Text("G2".to_owned())),
        ];
        let dec_g2 = unpack_l2_frame(&pack_l2_frame(&f_g2).unwrap()).unwrap();
        assert_eq!(dec_g2.meta_get("rec_gear").and_then(cbor_as_str), Some("G2"));

        // 6f. Wide-started engine with `--max-gear N4` preserves ceiling N4 when entering narrow
        //     via inbound narrow Phase B CONNECT or `set_narrow_only(true)`.
        let mut cfg_w_n4 = EngineConfig::new("NT7S");
        cfg_w_n4.narrow_only = false;
        cfg_w_n4.max_gear = GearId::N4;
        let eng_w_n4 = OpenHFLinkEngine::new(cfg_w_n4, _rig_w.clone(), None, None).unwrap();
        eng_w_n4
            .core
            .handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        {
            let mut st = eng_w_n4.core.state.lock().unwrap();
            assert!(st.narrow_only && st.acm.extended_narrow);
            assert_eq!(
                st.acm.ladder()[st.acm.max_idx].gear_id,
                GearId::N4,
                "inbound narrow Phase B CONNECT from wide must preserve --max-gear N4"
            );
            assert_eq!(
                st.acm.update_from_feedback(Some(22.5), Some(-24.0), Some(GearId::N5), true, 0),
                GearId::N4
            );
        }
        eng_w_n4.abort();
        eng_w_n4.set_narrow_only(true);
        eng_w_n4
            .core
            .handle_connect(&v2_conn, rx_conn.header.as_ref().unwrap(), &rx_conn, &pkt);
        {
            let mut st = eng_w_n4.core.state.lock().unwrap();
            assert_eq!(
                st.acm.ladder()[st.acm.max_idx].gear_id,
                GearId::N4,
                "set_narrow_only(true) from wide must preserve --max-gear N4"
            );
            assert_eq!(
                st.acm.update_from_feedback(Some(22.5), Some(-24.0), Some(GearId::N5), true, 0),
                GearId::N4
            );
        }
    }

    #[test]
    fn mycall_l1_header_uses_session_alias_and_learns_peer_l1_callsign_for_harq_nack() {
        // 1. Sender fix: a gateway (HB9AK-13) answering on MYCALL alias HB9AK-1 stamps HB9AK-1
        //    into the L1 BurstHeader of session frames (DATA/CONN_ACK/SACK) while keeping primary
        //    HB9AK-13 for station ID frames.
        let sent_iq: Arc<Mutex<Vec<Vec<num_complex::Complex64>>>> =
            Arc::new(Mutex::new(Vec::new()));
        struct CaptureRig {
            sent: Arc<Mutex<Vec<Vec<num_complex::Complex64>>>>,
        }
        impl L2RigBackend for CaptureRig {
            fn transmit(&self, baseband_iq: &[num_complex::Complex64], _usb_audio: &[f64]) {
                self.sent.lock().unwrap().push(baseband_iq.to_vec());
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
        }

        let gw_rig = Arc::new(CaptureRig {
            sent: sent_iq.clone(),
        });
        let mut gw_cfg = EngineConfig::new("HB9AK-13");
        gw_cfg.initial_gear = GearId::G2;
        let gw = OpenHFLinkEngine::new(gw_cfg, gw_rig, None, None).unwrap();
        {
            let mut st = gw.core.state.lock().unwrap();
            st.local_aliases = vec![CallsignAddress::parse("HB9AK-1").unwrap()];
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("HB9BRJ").unwrap());
            st.active_called_addr = Some(CallsignAddress::parse("HB9AK-1").unwrap());
            st.session_id = 0x7788;
        }
        let mut data_f = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("HB9AK-1").unwrap(),
            CallsignAddress::parse("HB9BRJ").unwrap(),
        );
        data_f.seq = 1234;
        data_f.session_id = 0x7788;
        data_f.payload = b"hello winlink".to_vec();
        let data_wire = pack_l2_frame(&data_f).unwrap();
        assert!(gw.core.transmit_wire::<fn() -> bool>(
            &data_wire,
            GearId::G2,
            1234,
            0,
            false,
            "DATA",
            USB_CARRIER_HZ as f64,
            None,
            false,
            None,
        ));
        let mut id_f = L2Frame::new(
            FrameType::IdFrame,
            CallsignAddress::parse("HB9AK-13").unwrap(),
            CallsignAddress::parse("CQ").unwrap(),
        );
        id_f.seq = 1235;
        let id_wire = pack_l2_frame(&id_f).unwrap();
        assert!(gw.core.transmit_wire::<fn() -> bool>(
            &id_wire,
            GearId::G1,
            1235,
            0,
            true,
            "ID_FRAME",
            USB_CARRIER_HZ as f64,
            None,
            false,
            None,
        ));
        let captures = sent_iq.lock().unwrap().clone();
        assert_eq!(captures.len(), 2);
        let mut dec = HarqPhyModem::new(16);
        let rx_data = dec.decode_harq_baseband(
            &captures[0],
            ohf_phy::DecodeMode::Wide,
            USB_CARRIER_HZ as f64,
            None,
            3,
            250.0,
        );
        assert!(rx_data.header_ok && rx_data.payload_ok);
        assert_eq!(
            rx_data.header.as_ref().unwrap().callsign,
            "HB9AK-1",
            "session DATA burst must stamp MYCALL alias into L1 BurstHeader"
        );
        let rx_id = dec.decode_harq_baseband(
            &captures[1],
            ohf_phy::DecodeMode::Wide,
            USB_CARRIER_HZ as f64,
            None,
            3,
            250.0,
        );
        assert!(rx_id.header_ok && rx_id.payload_ok);
        assert_eq!(
            rx_id.header.as_ref().unwrap().callsign,
            "HB9AK-13",
            "ID_FRAME must retain primary station callsign in L1 BurstHeader"
        );

        // 2. Receiver compatibility fix: HB9BRJ connects to an UNPATCHED peer whose L1 header
        //    carries HB9AK-13 while L2 src is HB9AK-1 (issue #124). HB9BRJ learns peer_l1_callsign,
        //    sends HARQ NACK on HDR_ONLY CRC failure, avoids third-party NAV, and clears both keys
        //    on session reset.
        let (cli, _cli_rig) = make_engine("HB9BRJ", false);
        cli.connect("HB9AK-1", None, None).unwrap();
        let conn_seq = cli.core.state.lock().unwrap().in_flight.as_ref().unwrap().seq;
        let sess_id = cli.core.state.lock().unwrap().session_id;

        // Unpatched gateway sends CONN_ACK with L2 src=HB9AK-1, L1 hdr=HB9AK-13.
        let mut ack = L2Frame::new(
            FrameType::ConnAck,
            CallsignAddress::parse("HB9AK-1").unwrap(),
            CallsignAddress::parse("HB9BRJ").unwrap(),
        );
        ack.seq = 200;
        ack.session_id = sess_id;
        ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((conn_seq as i64).into())),
            cbor_kv("snr", CborValue::Integer(10.into())),
            cbor_kv("evm", CborValue::Integer((-10).into())),
            cbor_kv("rec_gear", CborValue::Text("G2".to_owned())),
        ];
        let ack_wire = pack_l2_frame(&ack).unwrap();
        let phy_tx = HarqPhyModem::new(16);
        let tx_ack = phy_tx
            .encode_harq_burst(&ack_wire, GearId::G1, "HB9AK-13", 200, 0, USB_CARRIER_HZ as f64, -3.0)
            .unwrap();
        cli.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_ack.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let st = cli.core.state.lock().unwrap();
            assert_eq!(st.link_state, LinkState::Connected);
            assert_eq!(
                st.peer_l1_callsign.as_deref(),
                Some("HB9AK-13"),
                "client must learn unpatched peer's L1 callsign from valid CONN_ACK"
            );
        }

        // A delayed frame from the same peer carrying a stale session_id must NOT overwrite
        // the learned peer_l1_callsign.
        let mut stale_f = L2Frame::new(
            FrameType::Data,
            CallsignAddress::parse("HB9AK-1").unwrap(),
            CallsignAddress::parse("HB9BRJ").unwrap(),
        );
        stale_f.seq = 201;
        stale_f.session_id = sess_id.wrapping_add(1).max(1);
        stale_f.payload = b"stale".to_vec();
        let stale_wire = pack_l2_frame(&stale_f).unwrap();
        let tx_stale = phy_tx
            .encode_harq_burst(&stale_wire, GearId::G1, "HB9AK-9", 201, 0, USB_CARRIER_HZ as f64, -3.0)
            .unwrap();
        cli.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_stale.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(
            cli.core.state.lock().unwrap().peer_l1_callsign.as_deref(),
            Some("HB9AK-13"),
            "stale session_id frame must not overwrite peer_l1_callsign"
        );

        // Now inject a DATA burst with L1 hdr=HB9AK-13 whose payload is corrupted (HDR_ONLY).
        let tx_data = phy_tx
            .encode_harq_burst(&data_wire, GearId::G2, "HB9AK-13", 53746, 0, USB_CARRIER_HZ as f64, -3.0)
            .unwrap();
        let mut corrupt_iq = tx_data.baseband_iq;
        let cut = (corrupt_iq.len() * 6) / 10;
        for s in &mut corrupt_iq[cut..] {
            *s = num_complex::Complex64::new(0.0, 0.0);
        }
        cli.core.handle_rx_packet(RxBurstPacket::from_baseband(
            corrupt_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let st = cli.core.state.lock().unwrap();
            let sack = st
                .pending_control_tx
                .iter()
                .find(|c| c.frame.ftype == FrameType::Sack)
                .expect("HDR_ONLY burst from learned peer_l1_callsign must queue HARQ NACK");
            assert_eq!(sack.frame.dst.format_call(), "HB9AK-1");
            assert_eq!(sack.frame.meta_get("ack_seq").and_then(cbor_as_i64), Some(53746));
            assert_eq!(sack.frame.meta_get("ok").and_then(cbor_as_bool), Some(false));
            assert_eq!(sack.frame.meta_get("next_rv").and_then(cbor_as_i64), Some(1));
            assert_eq!(
                st.mac.nav_remaining_sec(cli.core.clock.now()),
                0.0,
                "HDR_ONLY from our own peer_l1_callsign must NOT set third-party NAV"
            );
        }

        // Resetting session returns BOTH L2 peer_addr and learned L1 callsign and clears peer_l1_callsign.
        let cleared = cli.core.state.lock().unwrap().reset_session_state_locked(false);
        assert_eq!(cleared, vec!["HB9AK-1".to_owned(), "HB9AK-13".to_owned()]);
        assert_eq!(cli.core.state.lock().unwrap().peer_l1_callsign, None);
    }

    #[test]
    fn session_reset_clears_stale_acm_gear_and_ewma() {
        // Reproduces issue #124: Session 1 ended at G0 with stale EWMA = 2.67 dB; Session 2
        // started stuck at G0 and crawled in N1 instead of stepping cleanly to wide G1.
        let (eng, _rig) = make_engine("HB9BRJ", false);

        {
            let mut st = eng.core.state.lock().unwrap();
            let init_g = st.init_initial_gear;
            st.acm.reset_to(GearId::G0);
            st.acm.snr_ewma_db = Some(2.67);
            st.acm.evm_ewma_db = Some(-0.5);
            st.acm.consecutive_failures = 2;
            st.acm.consecutive_rv0_acks = 1;
            st.acm.consecutive_lower_recs = 1;
            let _ = st.finish_disconnect_to_idle_locked();
            assert_eq!(st.acm.current_gear().gear_id, init_g);
            assert_eq!(st.acm.snr_ewma_db, None);
            assert_eq!(st.acm.evm_ewma_db, None);
            assert_eq!(st.acm.consecutive_failures, 0);
            assert_eq!(st.acm.consecutive_rv0_acks, 0);
            assert_eq!(st.acm.consecutive_lower_recs, 0);

            // Session 2 CONN_ACK at +5 dB SNR recommending G1 now steps initial -> G1 (wide), not G0 -> N1.
            let next = st.acm.update_from_feedback(Some(5.0), Some(-1.0), Some(GearId::G1), true, 0);
            assert_eq!(next, GearId::G1);
        }

        // In narrow-only mode with a wide OR Phase B initial_gear (not on the legacy narrow ladder
        // after set_extended_narrow(false)), reset restores N1 instead of staying stuck at G0.
        let hub = SimChannelHub::new();
        for init_g in [GearId::G2, GearId::N4, GearId::N2H] {
            let nrig = hub.attach("HB9BRJ-2");
            let mut ncfg = EngineConfig::new("HB9BRJ-2");
            ncfg.narrow_only = true;
            ncfg.initial_gear = init_g;
            let neng = OpenHFLinkEngine::new(ncfg, nrig, None, None).unwrap();
            let mut st = neng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::G0);
            st.acm.snr_ewma_db = Some(-3.0);
            st.acm.consecutive_lower_recs = 1;
            let _ = st.reset_session_state_locked(false);
            assert_eq!(
                st.acm.current_gear().gear_id,
                GearId::N1,
                "narrow reset with init_initial_gear={init_g:?} must fall back to N1"
            );
            assert_eq!(st.acm.snr_ewma_db, None);
            assert_eq!(st.acm.consecutive_lower_recs, 0);
        }

        // Wide mode with a narrow-only initial_gear falls back to G2 on reset (not stuck at G0).
        let wrig = hub.attach("HB9BRJ-3");
        let mut wcfg = EngineConfig::new("HB9BRJ-3");
        wcfg.narrow_only = false;
        wcfg.initial_gear = GearId::N2;
        let weng = OpenHFLinkEngine::new(wcfg, wrig, None, None).unwrap();
        {
            let mut st = weng.core.state.lock().unwrap();
            st.acm.reset_to(GearId::G0);
            let _ = st.reset_session_state_locked(false);
            assert_eq!(st.acm.current_gear().gear_id, GearId::G2);
        }
    }

    #[test]
    fn queued_second_file_while_first_buffered_or_unacked_delivers_both_with_flipped_epoch_issue_133() {
        // Reproduces issue #133 for both cases:
        //  (a) file 2 queued while file 1 is still in tx_buf
        //  (b) file 2 queued while file 1's FIN is in_flight (un-ACKed)
        for queue_while_inflight in [false, true] {
            let (tx_eng, _rig_a) = make_engine("W1AAA", false);
            let (rx_eng, _rig_b) = make_engine("W2BBB", false);
            {
                let mut a = tx_eng.core.state.lock().unwrap();
                a.link_state = LinkState::Connected;
                a.peer_addr = Some(CallsignAddress::parse("W2BBB").unwrap());
                a.session_id = 0x4242;
                let mut b = rx_eng.core.state.lock().unwrap();
                b.link_state = LinkState::Connected;
                b.peer_addr = Some(CallsignAddress::parse("W1AAA").unwrap());
                b.session_id = 0x4242;
            }

            let file1 = vec![b'1'; 150];
            let file2 = vec![b'2'; 150];
            tx_eng
                .send_stream_data(2, &file1, true, Some(false), Some(false))
                .unwrap();

            if !queue_while_inflight {
                // Case (a): queue file 2 immediately while file 1 is still in tx_buf.
                tx_eng
                    .send_stream_data(2, &file2, true, Some(false), Some(false))
                    .unwrap();
                assert_eq!(tx_eng.stream_tx_unacked_bytes(2), 300);
            }

            // Pop and deliver file 1 (epoch 0, fin=true).
            let (f1, g1, subs1) = tx_eng
                .core
                .state
                .lock()
                .unwrap()
                .pick_next_data_frame_locked()
                .expect("file 1 frame");
            assert_eq!(f1.ftype, FrameType::Data);
            assert!(f1.is_fin(), "file 1 must carry its own FIN");
            assert_eq!(f1.tx_epoch() & 1, 0);
            {
                let mut a = tx_eng.core.state.lock().unwrap();
                a.set_in_flight_locked(f1.clone(), g1, 0, Vec::new(), false, Some(subs1));
            }

            if queue_while_inflight {
                // Case (b): file 1's tx_buf is drained into in_flight (FIN un-ACKed); queue file 2 now.
                assert!(tx_eng.core.state.lock().unwrap().streams[&2].tx_buf.is_empty());
                assert_eq!(tx_eng.stream_tx_unacked_bytes(2), 150);
                tx_eng
                    .send_stream_data(2, &file2, true, Some(false), Some(false))
                    .unwrap();
                assert_eq!(tx_eng.stream_tx_unacked_bytes(2), 300);
            }

            // Receiver processes file 1.
            let mut got_files: Vec<(Vec<u8>, bool)> = Vec::new();
            {
                let mut b = rx_eng.core.state.lock().unwrap();
                let del = b.deliver_stream_subframe_locked(
                    f1.seq,
                    -1,
                    f1.stream_id,
                    f1.stream_offset as u64,
                    &f1.payload,
                    f1.comp_alg(),
                    f1.is_fin(),
                    f1.is_urgent(),
                    f1.tx_epoch(),
                );
                for (_, _, chunk, fin) in del {
                    got_files.push((chunk, fin));
                }
            }

            // Sender receives SACK for file 1.
            let mut sack1 = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse("W2BBB").unwrap(),
                CallsignAddress::parse("W1AAA").unwrap(),
            );
            sack1.session_id = 0x4242;
            sack1.seq = 1;
            sack1.meta = vec![
                cbor_kv("ack_seq", CborValue::Integer((f1.seq as i64).into())),
                cbor_kv("ok", CborValue::Bool(true)),
                cbor_kv("next_rv", CborValue::Integer(0.into())),
            ];
            tx_eng.core.handle_sack(&sack1);
            assert_eq!(
                tx_eng.stream_tx_unacked_bytes(2),
                150,
                "file 2 must still be reported unacked after file 1 is SACKed"
            );
            assert!(!tx_eng.is_tx_idle(), "sender must not report idle while file 2 is pending");

            // Pop and deliver file 2: must promote onto offset 0 with flipped tx_epoch = 1!
            let (f2, g2, subs2) = tx_eng
                .core
                .state
                .lock()
                .unwrap()
                .pick_next_data_frame_locked()
                .expect("file 2 frame");
            assert_eq!(f2.ftype, FrameType::Data);
            assert_eq!(f2.stream_offset, 0, "file 2 must restart at offset 0");
            assert!(f2.is_fin(), "file 2 must carry its own FIN");
            assert_eq!(f2.tx_epoch() & 1, 1, "file 2 must flip tx_epoch to 1");
            {
                let mut a = tx_eng.core.state.lock().unwrap();
                a.set_in_flight_locked(f2.clone(), g2, 0, Vec::new(), false, Some(subs2));
            }
            {
                let mut b = rx_eng.core.state.lock().unwrap();
                let del = b.deliver_stream_subframe_locked(
                    f2.seq,
                    -1,
                    f2.stream_id,
                    f2.stream_offset as u64,
                    &f2.payload,
                    f2.comp_alg(),
                    f2.is_fin(),
                    f2.is_urgent(),
                    f2.tx_epoch(),
                );
                for (_, _, chunk, fin) in del {
                    got_files.push((chunk, fin));
                }
            }
            let mut sack2 = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse("W2BBB").unwrap(),
                CallsignAddress::parse("W1AAA").unwrap(),
            );
            sack2.session_id = 0x4242;
            sack2.seq = 2;
            sack2.meta = vec![
                cbor_kv("ack_seq", CborValue::Integer((f2.seq as i64).into())),
                cbor_kv("ok", CborValue::Bool(true)),
                cbor_kv("next_rv", CborValue::Integer(0.into())),
            ];
            tx_eng.core.handle_sack(&sack2);

            assert_eq!(tx_eng.stream_tx_unacked_bytes(2), 0);
            assert!(tx_eng.is_tx_idle());
            assert_eq!(got_files.len(), 2, "receiver must receive both files with 2 separate FINs");
            assert_eq!(got_files[0], (file1, true));
            assert_eq!(got_files[1], (file2, true));
        }
    }

    #[test]
    fn lost_conn_ack_implicit_promotion_does_not_misread_tx_epoch_and_recovers_narrow_on_short_sack_issue_134() {
        let me = CallsignAddress::parse("W1AAA").unwrap();
        let peer = CallsignAddress::parse("W2BBB").unwrap();
        let pkt = RxBurstPacket::from_baseband(Vec::new(), USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide);

        // 1. Wide responder DATA with tx_epoch=1 (bit 0x80 set!) after lost CONN_ACK must NOT
        //    misinterpret 0x80 as FLAG_NARROW and switch the wide caller into 500 Hz mode.
        let (caller, _rig) = make_engine("W1AAA", false);
        caller.connect("W2BBB", None, None).unwrap();
        {
            let mut st = caller.core.state.lock().unwrap();
            st.session_id = 0x3a5c;
            st.link_state = LinkState::Connecting;
        }
        let mut wide_ep1 = L2Frame::new(FrameType::Data, peer.clone(), me.clone());
        wide_ep1.session_id = 0x3a5c;
        wide_ep1.seq = 100;
        wide_ep1.stream_id = 2;
        wide_ep1.flags = FrameFlags {
            tx_epoch: 1,
            fin: true,
            ..Default::default()
        }
        .to_u8();
        wide_ep1.payload = b"wide epoch 1".to_vec();
        let rx_g2 = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(ohf_phy::BurstHeader {
                callsign: "W2BBB".to_owned(),
                gear_id: GearId::G2,
                narrow_mode: false,
                n_payload_blocks: 1,
                seq_num: 100,
                version: 2,
                rv: 0,
                payload_len: 40,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 20.0,
            evm_db: -22.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.2,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        caller.core.handle_data(&wide_ep1, &rx_g2, &pkt);
        assert_eq!(caller.link_state(), LinkState::Connected);
        assert!(
            !caller.is_narrow_only(),
            "wide DATA with tx_epoch=1 (0x80) must NOT switch caller to narrow"
        );

        // 2. Narrow-only L1 gear (N1H) on DATA after lost CONN_ACK switches caller immediately
        //    to 500 Hz narrow v2.
        caller.abort();
        caller.connect("W2BBB", None, None).unwrap();
        {
            let mut st = caller.core.state.lock().unwrap();
            st.session_id = 0x3a5d;
            st.link_state = LinkState::Connecting;
            st.narrow_only = false;
        }
        let mut n1h_data = L2Frame::new(FrameType::Data, peer.clone(), me.clone());
        n1h_data.session_id = 0x3a5d;
        n1h_data.seq = 101;
        n1h_data.stream_id = 5;
        n1h_data.flags = 0; // tx_epoch = 0
        n1h_data.payload = b"hello narrow".to_vec();
        let mut rx_n1h = rx_g2.clone();
        rx_n1h.header.as_mut().unwrap().gear_id = GearId::N1H;
        rx_n1h.header.as_mut().unwrap().narrow_mode = true;
        caller.core.handle_data(&n1h_data, &rx_n1h, &pkt);
        assert_eq!(caller.link_state(), LinkState::Connected);
        assert!(caller.is_narrow_only(), "N1H DATA must switch caller to 500 Hz narrow");
        assert!(
            caller.core.state.lock().unwrap().peer_narrow_v2,
            "N1H L1 gear proves Phase B narrow_v2"
        );

        // 3. Wide caller that promoted on ambiguous N1 DATA (stayed wide) receives a matching-
        //    session SHORT_SACK -> MUST switch to 500 Hz narrow v2, accept the SACK, ACK in_flight,
        //    and NOT set third-party NAV.
        caller.abort();
        caller.connect("W2BBB", None, None).unwrap();
        {
            let mut st = caller.core.state.lock().unwrap();
            st.session_id = 0x3a5e;
            st.link_state = LinkState::Connected;
            st.narrow_only = false;
            st.peer_narrow_v2 = false;
            let mut tx_f = L2Frame::new(FrameType::Data, me.clone(), peer.clone());
            tx_f.seq = 62621;
            tx_f.stream_id = 2;
            tx_f.session_id = 0x3a5e;
            let s = st.open_stream_locked(2, "", false, false, 0);
            s.tx_offset = 110;
            st.set_in_flight_locked(
                tx_f,
                GearId::G2,
                0,
                Vec::new(),
                false,
                Some(vec![SubframeState {
                    stream_id: 2,
                    stream_offset: 0,
                    raw_data: vec![0x42; 110],
                    was_fin: true,
                    urgent: false,
                    epoch: 0,
                }]),
            );
        }
        let ss = ShortSack {
            session_id: 0x3a5e,
            ack_seq: 62621,
            ok: true,
            robust_bpsk: false,
            next_rv: 0,
            sub_count: 1,
            rec_gear: GearId::N5,
            ack_bitmap: 0x01,
            snr_db: Some(22.0),
            evm_db: Some(-24.0),
        };
        let phy = HarqPhyModem::default();
        let ss_tx = phy.encode_narrow_short_sack(&ss, 1500.0, -3.0);
        caller.core.handle_rx_packet(RxBurstPacket::from_baseband(
            ss_tx.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Auto,
        ));
        {
            let st = caller.core.state.lock().unwrap();
            assert!(st.narrow_only, "matching-session SHORT_SACK must switch caller to narrow");
            assert!(st.peer_narrow_v2, "SHORT_SACK proves peer_narrow_v2");
            assert!(st.in_flight.is_none(), "SHORT_SACK must ACK the in-flight burst");
            assert_eq!(st.streams[&2].tx_acked_offset, 110);
            assert_eq!(
                st.mac.nav_remaining_sec(caller.core.clock.now()),
                0.0,
                "own session SHORT_SACK must NOT set third-party NAV"
            );
        }

        // 4. Narrow responder hearing wide G1 SACK from its connected caller re-emits CONN_ACK.
        let (resp, _rig_r) = make_engine("W2BBB", false);
        {
            let mut st = resp.core.state.lock().unwrap();
            st.narrow_only = true;
            st.link_state = LinkState::Connected;
            st.connect_originator = "remote".to_owned();
            st.peer_addr = Some(me.clone());
            st.session_id = 0x3a5f;
            st.last_connect_seq = Some(77);
        }
        let mut wide_sack = L2Frame::new(FrameType::Sack, me.clone(), peer.clone());
        wide_sack.session_id = 0x3a5f;
        wide_sack.seq = 62620;
        let mut rx_g1 = rx_g2.clone();
        rx_g1.header.as_mut().unwrap().gear_id = GearId::G1;
        resp.core.maybe_reemit_narrow_conn_ack_on_wide_rx(&wide_sack, &rx_g1);
        {
            let st = resp.core.state.lock().unwrap();
            let ca = st
                .pending_control_tx
                .iter()
                .find(|c| c.frame.ftype == FrameType::ConnAck)
                .expect("narrow responder must re-emit CONN_ACK on wide-only SACK");
            assert!(ca.frame.is_narrow());
            assert_eq!(ca.frame.session_id, 0x3a5f);
        }

        // 5. Critical PR #136 regression: compact binary SACK for a WIDE session recommending "N1"
        //    sets FLAG_NARROW=1 on the wire (`pack_l2_frame` -> `unpack_l2_frame`), and MUST NOT
        //    downgrade the wide session to 500 Hz narrow_only!
        let (wide_eng, _rig_w) = make_engine("W1AAA", false);
        wide_eng.connect("W2BBB", None, None).unwrap();
        {
            let mut st = wide_eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.session_id = 0x5151;
            st.narrow_only = false;
            st.peer_wide_n1_bridge = true;
        }
        let mut wide_n1_sack = L2Frame::new(FrameType::Sack, peer.clone(), me.clone());
        wide_n1_sack.session_id = 0x5151;
        wide_n1_sack.seq = 10;
        wide_n1_sack.flags = 0; // wide session SACK
        wide_n1_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Float(1.0)),
            cbor_kv("evm", CborValue::Float(-2.0)),
            cbor_kv("rec_gear", CborValue::Text("N1".to_owned())),
        ];
        let wire_n1 = pack_l2_frame(&wide_n1_sack).unwrap();
        let unpacked_n1 = unpack_l2_frame(&wire_n1).unwrap();
        assert!(
            unpacked_n1.is_narrow(),
            "wire format sets FLAG_NARROW=1 for N1 rec_gear qualifier"
        );
        wide_eng.core.handle_sack(&unpacked_n1);
        assert!(
            !wide_eng.is_narrow_only(),
            "wide-session SACK recommending N1 MUST NOT downgrade a wide session to 500 Hz"
        );

        // Whereas a matching-session SACK with narrow-only rec_gear="N4" DOES switch to 500 Hz v2,
        // and a wide-burst in_flight ACKed by SHORT_SACK shifts SNR +7.8 dB onto the 400 Hz scale.
        let mut n4_sack = wide_n1_sack.clone();
        n4_sack.seq = 11;
        n4_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(2.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Float(12.0)),
            cbor_kv("evm", CborValue::Float(-14.0)),
            cbor_kv("rec_gear", CborValue::Text("N4".to_owned())),
        ];
        let unpacked_n4 = unpack_l2_frame(&pack_l2_frame(&n4_sack).unwrap()).unwrap();
        wide_eng.core.handle_sack(&unpacked_n4);
        assert!(wide_eng.is_narrow_only(), "SACK rec_gear=N4 must switch to 500 Hz narrow");
        assert!(wide_eng.core.state.lock().unwrap().peer_narrow_v2);

        // 6. Symmetric SNR/EVM scale shift: wide G2 in_flight ACKed by SHORT_SACK (+12 dB wide)
        //    seeds narrow ACM EWMA at ~+19.8 dB (12.0 + 7.8 dB), not raw +12.0 dB.
        {
            let st = caller.core.state.lock().unwrap();
            let ewma = st.acm.snr_ewma_db.expect("SHORT_SACK must seed narrow ACM SNR EWMA");
            assert!(
                (ewma - (22.0 + NARROW_SNR_OFFSET_DB)).abs() < 0.25,
                "wide burst ACKed by SHORT_SACK must shift SNR +7.8 dB onto 400 Hz scale, got {ewma}"
            );
        }
    }

    #[test]
    fn non_abort_stream_resume_and_zero_byte_fin_preserve_epoch_and_pending_queue_issue_133() {
        let (eng, _rig) = make_engine("W1AAA", false);
        let peer = CallsignAddress::parse("W2BBB").unwrap();
        let me = CallsignAddress::parse("W1AAA").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x7777;
        }

        // 1. 0-byte fin=true on an already-closed drained stream must NOT double-flip tx_epoch!
        eng.send_stream_data(2, b"file1", true, Some(false), Some(false))
            .unwrap();
        let (f1, _, _) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert_eq!(f1.tx_epoch() & 1, 0);
        // Drain complete (no in_flight); send an empty fin=true, then real file 2.
        eng.send_stream_data(2, b"", true, Some(false), Some(false))
            .unwrap();
        eng.send_stream_data(2, b"file2", true, Some(false), Some(false))
            .unwrap();
        let (f2, g2, subs2) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert_eq!(
            f2.tx_epoch() & 1,
            1,
            "0-byte fin=true must not double-flip tx_epoch back to 0"
        );

        // 2. Non-abort STREAM_RESUME clears tx_closed so pending_transfers does NOT clobber resume.
        // Put f2 in flight so file3 queues into `pending_transfers`, then clear in_flight and send
        // non-abort STREAM_RESUME before resumed bytes arrive.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(f2, g2, 0, Vec::new(), false, Some(subs2));
        }
        let resume_cb_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let abort_events: Arc<Mutex<Vec<(u8, String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let tx_done_events: Arc<Mutex<Vec<(u8, u64, u64)>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let rc = Arc::clone(&resume_cb_count);
            let ae = Arc::clone(&abort_events);
            let td = Arc::clone(&tx_done_events);
            eng.set_callbacks(EngineCallbacks {
                on_stream_resume_req: Some(Arc::new(move |_sid, _off| {
                    rc.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                })),
                on_stream_abort: Some(Arc::new(move |sid, side, by| {
                    ae.lock().unwrap().push((sid, side, by));
                })),
                on_stream_tx_done: Some(Arc::new(move |sid, tid, bytes| {
                    td.lock().unwrap().push((sid, tid, bytes));
                })),
                ..Default::default()
            });
        }
        let (_, tid3) = eng
            .send_stream_data_with_transfer_id(2, b"file3_queued", true, Some(false), Some(false))
            .unwrap();
        assert!(tid3.is_some());
        let tid2 = eng.core.state.lock().unwrap().streams[&2]
            .tx_active_transfer_id
            .expect("active file2 must have a transfer_id");
        let mut resume_f = L2Frame::new(FrameType::StreamResume, peer.clone(), me.clone());
        resume_f.session_id = 0x7777;
        resume_f.stream_id = 2;
        resume_f.seq = 99;
        resume_f.meta = vec![cbor_kv("rx_offset", CborValue::Integer(2.into()))];
        let rx_ok = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: None,
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 18.0,
            evm_db: -20.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.1,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.1,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        // 2. Mid-transfer non-abort STREAM_RESUME is handled atomically inside the daemon (#136):
        //    rewinds file2 to offset 2 (`b"le2"`), keeps `tx_closed = true`, preserves `file3_queued`,
        //    and does NOT fire `on_stream_resume_req` so multiple attached clients can never collide!
        eng.core.handle_stream_resume(&resume_f, &rx_ok);
        assert_eq!(
            resume_cb_count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "active mid-transfer resume must be handled once in daemon without broadcasting client resubmit"
        );
        let (f2_resumed, g_res, subs_res) = {
            let mut st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].tx_closed, "daemon-side resume must preserve tx_closed");
            assert_eq!(st.streams[&2].tx_offset, 2);
            assert_eq!(st.streams[&2].pending_transfers.len(), 1);
            st.pick_next_data_frame_locked()
                .expect("daemon-rewound file2 suffix must be immediately schedulable")
        };
        assert_eq!(f2_resumed.stream_offset, 2);
        assert_eq!(f2_resumed.payload, b"le2");
        assert_eq!(f2_resumed.tx_epoch() & 1, 1);
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(f2_resumed.clone(), g_res, 0, Vec::new(), false, Some(subs_res));
        }
        // ACK resumed file2 suffix -> emits on_stream_tx_done(2, tid2, 5) AND promotes file3_queued!
        let mut ack2 = L2Frame::new(FrameType::Sack, peer.clone(), me.clone());
        ack2.session_id = 0x7777;
        ack2.seq = 100;
        ack2.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((f2_resumed.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
        ];
        eng.core.handle_sack(&ack2);
        assert_eq!(
            *tx_done_events.lock().unwrap(),
            vec![(2, tid2, 5)],
            "completing file2 must emit STREAM_TX_DONE keyed to tid2"
        );
        let (f3, g3, subs3) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .expect("file3 must promote after resumed file2 is ACKed");
        assert_eq!(f3.stream_offset, 0);
        assert_eq!(f3.payload, b"file3_queued");
        assert_eq!(
            f3.tx_epoch() & 1,
            0,
            "file3 must flip tx_epoch from file2's epoch 1 to 0"
        );

        // 3. Out-of-range STREAM_RESUME (rx_offset=99 > len("file3_queued")) while file4 is queued
        //    behind file3 must explicitly abort the TX queue instead of stranding file4 (#136 P1 #4).
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(f3, g3, 0, Vec::new(), false, Some(subs3));
        }
        eng.send_stream_data(2, b"file4_behind", true, Some(false), Some(false))
            .unwrap();
        let mut bad_resume = L2Frame::new(FrameType::StreamResume, peer.clone(), me.clone());
        bad_resume.session_id = 0x7777;
        bad_resume.stream_id = 2;
        bad_resume.seq = 101;
        bad_resume.meta = vec![cbor_kv("rx_offset", CborValue::Integer(99.into()))];
        eng.core.handle_stream_resume(&bad_resume, &rx_ok);
        assert_eq!(
            *abort_events.lock().unwrap(),
            vec![(2, "tx".to_owned(), "local".to_owned())],
            "invalid-offset resume must explicitly abort TX stream queue"
        );
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].pending_transfers.is_empty(), "file4 must not be stranded");
            assert_eq!(st.stream_tx_unacked_bytes_locked(2), 0);
        }
        // Still only tid2 completed (file3/file4 were aborted, NEVER emitted STREAM_TX_DONE).
        assert_eq!(tx_done_events.lock().unwrap().len(), 1);

        // 4. Partial SACK (ack_bitmap=0b10 ACKing only final 50 B subframe of a 306 B DATA_BURST)
        //    must NOT fire STREAM_TX_DONE until the missing 256 B subframe is also ACKed (#136 P1 #2).
        let (_, tid_p) = eng
            .send_stream_data_with_transfer_id(2, &[b'P'; 306], true, Some(false), Some(false))
            .unwrap();
        let tid_p = tid_p.expect("306 B FIN transfer must receive transfer_id");
        let (burst_f, burst_g, burst_subs) = {
            let mut st = eng.core.state.lock().unwrap();
            st.acm = crate::acm::AcmController::new(
                GearId::G2,
                GearId::G0,
                GearId::G7,
                false,
                true,
                0.25,
            );
            // Force a 2-subframe burst (256 B + 50 B) matching Grok's reproduction.
            let s = st.streams.get_mut(&2).unwrap();
            s.tx_buf.clear();
            let sf0 = SubframeState {
                stream_id: 2,
                stream_offset: 0,
                raw_data: vec![b'P'; 256],
                was_fin: false,
                urgent: false,
                epoch: s.tx_epoch,
            };
            let sf1 = SubframeState {
                stream_id: 2,
                stream_offset: 256,
                raw_data: vec![b'P'; 50],
                was_fin: true,
                urgent: false,
                epoch: s.tx_epoch,
            };
            let mut bf = L2Frame::new(FrameType::DataBurst, me.clone(), peer.clone());
            bf.seq = st.alloc_seq();
            bf.session_id = 0x7777;
            (bf, GearId::G2, vec![sf0, sf1])
        };
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(burst_f.clone(), burst_g, 0, Vec::new(), false, Some(burst_subs));
        }
        let mut partial_sack = L2Frame::new(FrameType::Sack, peer.clone(), me.clone());
        partial_sack.session_id = 0x7777;
        partial_sack.seq = 102;
        partial_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((burst_f.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(2.into())),
            cbor_kv("ack_bitmap", CborValue::Integer(0b10.into())),
        ];
        eng.core.handle_sack(&partial_sack);
        assert_eq!(
            eng.core.state.lock().unwrap().streams[&2].tx_acked_offset,
            306,
            "tx_acked_offset tracks highest ACKed end offset (306)"
        );
        assert_eq!(
            eng.stream_tx_unacked_bytes(2),
            256,
            "256 B subframe must remain unacked"
        );
        assert!(
            !tx_done_events.lock().unwrap().iter().any(|&(_, tid, _)| tid == tid_p),
            "partial SACK MUST NOT emit STREAM_TX_DONE while 256 B remain unacked"
        );
        // Now send & ACK the missing 256 B retry subframe -> STREAM_TX_DONE fires!
        let (retry_f, retry_g, retry_subs) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(retry_f.clone(), retry_g, 0, Vec::new(), false, Some(retry_subs));
        }
        let mut final_sack = L2Frame::new(FrameType::Sack, peer, me);
        final_sack.session_id = 0x7777;
        final_sack.seq = 103;
        final_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((retry_f.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
        ];
        eng.core.handle_sack(&final_sack);
        assert!(
            tx_done_events
                .lock()
                .unwrap()
                .contains(&(2, tid_p, 306)),
            "STREAM_TX_DONE must fire once final missing subframe is ACKed"
        );
    }

    #[test]
    fn wide_to_narrow_short_sack_nack_rechunks_wide_in_flight_to_narrow_rv0_issue_134() {
        let (caller, _rig) = make_engine("W1AAA", false);
        let peer = CallsignAddress::parse("W2BBB").unwrap();
        let me = CallsignAddress::parse("W1AAA").unwrap();
        {
            let mut st = caller.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x6262;
            st.session_carrier_hz = USB_CARRIER_HZ as f64;
        }

        // Send a wide G2 DATA frame (> N1's 200 B chunk cap so re-chunking splits it too).
        let payload = vec![b'K'; 260];
        caller
            .send_stream_data(2, &payload, true, Some(false), Some(false))
            .unwrap();
        let (wide_frm, wide_gear, wide_subs) = caller
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert!(wide_gear.is_wide(), "initial frame must be wide, got {wide_gear:?}");
        let old_seq = wide_frm.seq;
        {
            let mut st = caller.core.state.lock().unwrap();
            st.set_in_flight_locked(wide_frm, wide_gear, 0, Vec::new(), false, Some(wide_subs));
        }

        // Simulate matching-session SHORT_SACK NACK (ok=false, next_rv=1, rec_gear=N1) switching
        // session to 500 Hz narrow v2, then feeding the synthesized SACK through handle_sack.
        {
            let mut st = caller.core.state.lock().unwrap();
            st.session_forced_narrow = true;
            st.narrow_only = true;
            st.peer_narrow_v2 = true;
            st.acm = st.new_narrow_acm_locked(true);
            st.control_gear = GearId::N1;
        }
        let mut synth = L2Frame::new(FrameType::Sack, peer, me);
        synth.session_id = 0x6262;
        synth.flags = FrameFlags {
            narrow: true,
            ..Default::default()
        }
        .to_u8();
        synth.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((old_seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("next_rv", CborValue::Integer(1.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
            cbor_kv("rec_gear", CborValue::Text("N1".to_owned())),
            cbor_kv("snr", CborValue::Float(12.0)),
            cbor_kv("evm", CborValue::Float(-14.0)),
        ];
        caller.core.handle_sack(&synth);

        // Must NOT leave wide G2 frame in flight at RV1; next picked frame must be narrow RV0 with fresh seq!
        let (narrow_only, in_flight_none, next_frm, next_gear, next_subs, max_chunk, max_subs) = {
            let mut st = caller.core.state.lock().unwrap();
            let (nf, ng, ns) = st
                .pick_next_data_frame_locked()
                .expect("re-queued wide data must be scheduled immediately at narrow gear");
            (
                st.narrow_only,
                st.in_flight.is_none(),
                nf,
                ng,
                ns,
                st.acm.current_gear().max_chunk_bytes,
                st.acm.current_gear().max_subframes,
            )
        };
        assert!(narrow_only);
        assert!(
            in_flight_none,
            "wide in_flight frame must be cleared on wide->narrow switch so G2 RV1 is never sent"
        );
        assert!(
            next_gear.is_narrow(),
            "next on-air gear after wide->narrow switch must be narrow, got {next_gear:?}"
        );
        assert_ne!(next_frm.seq, old_seq, "re-chunked narrow frame must allocate a fresh seq");
        assert!(next_subs.len() <= max_subs);
        assert!(
            next_subs.iter().all(|s| s.raw_data.len() <= max_chunk),
            "every re-chunked narrow subframe must fit narrow gear chunk cap ({max_chunk} B)"
        );
    }

    #[test]
    fn queued_stream_open_options_do_not_leak_between_transfers_issue_136() {
        let (eng, _rig) = make_engine("W1AAA", false);
        let peer = CallsignAddress::parse("W2BBB").unwrap();
        let me = CallsignAddress::parse("W1AAA").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x7373;
        }

        // Open A compressible=true, urgent=false and place it in flight.
        eng.open_stream(2, "a.txt", true, false, 0);
        eng.send_stream_data(2, &[b'A'; 120], true, None, None)
            .unwrap();
        let (fa, ga, subsa) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert!(!fa.is_urgent());
        assert!(fa.payload.len() < 40, "A should be compressed, got {} B", fa.payload.len());
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(fa.clone(), ga, 0, Vec::new(), false, Some(subsa));
        }

        // While A is draining, open B with compressible=false, urgent=true and send with None overrides.
        eng.open_stream(2, "b.bin", false, true, 0);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.streams[&2].compressible, "B's open must not mutate active A's compressible");
            assert!(!st.streams[&2].urgent, "B's open must not mutate active A's urgent");
        }
        eng.send_stream_data(2, &[b'B'; 120], true, None, None)
            .unwrap();

        // ACK A -> B must promote with compressible=false (120 B raw) and urgent=true!
        let mut sack_a = L2Frame::new(FrameType::Sack, peer.clone(), me.clone());
        sack_a.session_id = 0x7373;
        sack_a.seq = 1;
        sack_a.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((fa.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
        ];
        eng.core.handle_sack(&sack_a);
        let (fb, gb, subsb) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert!(fb.is_urgent(), "B must inherit urgent=true from its queued STREAM_OPEN");
        assert_eq!(
            fb.comp_alg(),
            COMP_NONE,
            "B must remain uncompressed (compressible=false)"
        );
        assert_eq!(fb.payload.len(), 120);

        // Put B in flight, queue C with compressible=true, urgent=false, ACK B -> C must revert!
        {
            let mut st = eng.core.state.lock().unwrap();
            st.set_in_flight_locked(fb.clone(), gb, 0, Vec::new(), false, Some(subsb));
        }
        eng.open_stream(2, "c.txt", true, false, 0);
        eng.send_stream_data(2, &[b'C'; 120], true, None, None)
            .unwrap();
        let mut sack_b = L2Frame::new(FrameType::Sack, peer, me);
        sack_b.session_id = 0x7373;
        sack_b.seq = 2;
        sack_b.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((fb.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
        ];
        eng.core.handle_sack(&sack_b);
        let (fc, _, _) = eng
            .core
            .state
            .lock()
            .unwrap()
            .pick_next_data_frame_locked()
            .unwrap();
        assert!(!fc.is_urgent(), "C must not inherit urgent=true from B");
        assert!(fc.payload.len() < 40, "C must be compressed, got {} B", fc.payload.len());
    }

    #[test]
    fn connect_retry_timeout_capped_for_scanning_gateways_issue_111() {
        let (wide_eng, _rig_w) = make_engine("W1AAA", false);
        {
            let mut st = wide_eng.core.state.lock().unwrap();
            st.ack_timeout_sec = 6.0;
            st.link_state = LinkState::Connecting;
            // Wide G1 CONNECT caps at 2.5 s (~3.4 s total cycle for 3-4 s scanners).
            let t_g1 = st.compute_retry_timeout_locked(false, false, true, GearId::G1);
            assert!(
                (t_g1 - CONNECT_RETRY_WIDE_SEC).abs() < 1e-9,
                "wide G1 CONNECT retry must cap at {CONNECT_RETRY_WIDE_SEC}s, got {t_g1}s"
            );
            // Wide survival G0 and narrow N1 cap at 3.0 s.
            let t_g0 = st.compute_retry_timeout_locked(false, false, true, GearId::G0);
            assert!(
                (t_g0 - CONNECT_RETRY_NARROW_OR_ROBUST_SEC).abs() < 1e-9,
                "G0 CONNECT retry must cap at {CONNECT_RETRY_NARROW_OR_ROBUST_SEC}s, got {t_g0}s"
            );
            let t_n1 = st.compute_retry_timeout_locked(false, false, true, GearId::N1);
            assert!(
                (t_n1 - CONNECT_RETRY_NARROW_OR_ROBUST_SEC).abs() < 1e-9,
                "N1 CONNECT retry must cap at {CONNECT_RETRY_NARROW_OR_ROBUST_SEC}s, got {t_n1}s"
            );
            // Fast test ack_timeout_sec (< cap) must be preserved, not inflated.
            st.ack_timeout_sec = 0.05;
            let t_fast = st.compute_retry_timeout_locked(false, false, true, GearId::G1);
            assert!((t_fast - 0.05).abs() < 1e-9, "got {t_fast}");
            // Connected DATA frames still use the full ack_timeout_sec.
            st.ack_timeout_sec = 6.0;
            st.link_state = LinkState::Connected;
            st.connect_originator = "local".to_owned();
            let t_data = st.compute_retry_timeout_locked(true, false, false, GearId::G2);
            assert!((t_data - 6.0).abs() < 1e-9, "connected DATA must use full ack_timeout_sec, got {t_data}");
        }

        // Calling connect() initializes in_flight.retry_timeout_sec with the scanning cap too.
        {
            let mut st = wide_eng.core.state.lock().unwrap();
            st.link_state = LinkState::Idle;
            st.ack_timeout_sec = 6.0;
        }
        wide_eng.connect("HB9AK", None, None).unwrap();
        let init_to = wide_eng
            .core
            .state
            .lock()
            .unwrap()
            .in_flight
            .as_ref()
            .unwrap()
            .retry_timeout_sec;
        assert!((init_to - CONNECT_RETRY_WIDE_SEC).abs() < 1e-9, "got {init_to}");

        // Narrow connect() initializes to CONNECT_RETRY_NARROW_OR_ROBUST_SEC (3.0 s).
        let (narrow_eng, _rig_n) = make_engine("W1AAA", false);
        narrow_eng.set_narrow_only(true);
        {
            let mut st = narrow_eng.core.state.lock().unwrap();
            st.ack_timeout_sec = 6.0;
        }
        narrow_eng.connect("HB9AK", None, None).unwrap();
        let narrow_init_to = narrow_eng
            .core
            .state
            .lock()
            .unwrap()
            .in_flight
            .as_ref()
            .unwrap()
            .retry_timeout_sec;
        assert!(
            (narrow_init_to - CONNECT_RETRY_NARROW_OR_ROBUST_SEC).abs() < 1e-9,
            "narrow connect must initialize to {CONNECT_RETRY_NARROW_OR_ROBUST_SEC}s, got {narrow_init_to}s"
        );

        // Final-cycle CONNECT downgrade (G1 -> G0) steps retry_timeout_sec from 2.5 s -> 3.0 s.
        {
            let mut st = wide_eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_mut().unwrap();
            inf.gear_id = GearId::G0;
            let t_down = st.compute_retry_timeout_locked(false, false, true, GearId::G0);
            assert!(
                (t_down - CONNECT_RETRY_NARROW_OR_ROBUST_SEC).abs() < 1e-9,
                "G1 -> G0 downgrade must step CONNECT retry to {CONNECT_RETRY_NARROW_OR_ROBUST_SEC}s, got {t_down}s"
            );
        }
    }

    #[test]
    fn hdr_only_burst_sets_last_rx_was_hdr_only_and_clears_on_next_burst() {
        use ohf_phy::HarqPhyModem;

        let (eng, _rig) = make_engine("HB9AK", false);
        eng.set_registered_callsigns(&["HB9AK", "HB9AK-10"]);
        assert!(!eng.last_rx_was_hdr_only());

        // Encode a real G1 CONNECT burst from a caller, then corrupt only the payload tail so the
        // L1 header CRC-16 passes while the outer L2 payload CRC-32 fails (HDR_ONLY).
        let caller_addr = CallsignAddress::parse("W1AAA").unwrap();
        let gw_addr = CallsignAddress::parse("HB9AK").unwrap();
        let mut frm = L2Frame::new(FrameType::Connect, caller_addr, gw_addr);
        frm.seq = 1;
        frm.session_id = 0x4242;
        let wire = pack_l2_frame(&frm).unwrap();

        let corrupt_tail = |mut iq: Vec<num_complex::Complex64>| -> Vec<num_complex::Complex64> {
            let tail_start = (iq.len() * 65) / 100;
            for (i, s) in iq[tail_start..].iter_mut().enumerate() {
                let sign = if i % 2 == 0 { 1.0 } else { -1.0 };
                *s = num_complex::Complex64::new(sign * 25.0, -sign * 25.0);
            }
            iq
        };

        let phy = HarqPhyModem::new(8);
        let iq = corrupt_tail(
            phy.encode_harq_burst(&wire, GearId::G1, "W1AAA", 1, 0, USB_CARRIER_HZ as f64, 0.0)
                .unwrap()
                .baseband_iq,
        );
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            eng.last_rx_was_hdr_only(),
            "corrupted-payload G1 rv=0 burst with valid remote L1 header must flag last_rx_was_hdr_only"
        );

        // Session reset clears last_rx_was_hdr_only so it cannot stay stale after disconnect.
        eng.core.state.lock().unwrap().reset_session_state_locked(false);
        assert!(!eng.last_rx_was_hdr_only());

        // High-speed data gear (G2) or HARQ retry (rv=1) HDR_ONLY must NOT hold scanning gateways.
        let g2_iq = corrupt_tail(
            phy.encode_harq_burst(&wire, GearId::G2, "W1AAA", 3, 0, USB_CARRIER_HZ as f64, 0.0)
                .unwrap()
                .baseband_iq,
        );
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            g2_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            !eng.last_rx_was_hdr_only(),
            "non-CONNECT gear G2 HDR_ONLY must not trigger scanning-gateway hold"
        );

        let rv1_iq = corrupt_tail(
            phy.encode_harq_burst(&wire, GearId::G1, "W1AAA", 4, 1, USB_CARRIER_HZ as f64, 0.0)
                .unwrap()
                .baseband_iq,
        );
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            rv1_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            !eng.last_rx_was_hdr_only(),
            "rv > 0 HARQ retry HDR_ONLY must not trigger scanning-gateway hold"
        );

        // Self-callsign and registered MYCALL alias HDR_ONLY echoes must never flag hold.
        for self_call in ["HB9AK", "HB9AK-10"] {
            let self_iq = corrupt_tail(
                phy.encode_harq_burst(&wire, GearId::G1, self_call, 5, 0, USB_CARRIER_HZ as f64, 0.0)
                    .unwrap()
                    .baseband_iq,
            );
            eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
                self_iq,
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
            assert!(
                !eng.last_rx_was_hdr_only(),
                "self/alias {self_call} HDR_ONLY echo must not trigger scanning-gateway hold"
            );
        }

        // Valid G1 rv=0 remote HDR_ONLY followed by noise clears the flag back to false.
        let iq2 = corrupt_tail(
            phy.encode_harq_burst(&wire, GearId::G1, "W1AAA", 6, 0, USB_CARRIER_HZ as f64, 0.0)
                .unwrap()
                .baseband_iq,
        );
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            iq2,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(eng.last_rx_was_hdr_only());

        let noise = vec![num_complex::Complex64::new(0.0, 0.0); 4000];
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            noise,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert!(
            !eng.last_rx_was_hdr_only(),
            "subsequent non-HDR_ONLY burst must clear last_rx_was_hdr_only"
        );
    }

    #[test]
    fn step5_pre_tx_gate_cancels_stale_connect_if_in_flight_cleared() {
        let (eng, rig) = make_engine("W1AAA", false);
        eng.connect("HB9AK", None, None).unwrap();
        let (wire, seq) = {
            let st = eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_ref().unwrap();
            (inf.wire_bytes.clone(), inf.seq)
        };
        // Simulate CONN_ACK arriving during turnaround guard and clearing in_flight.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.in_flight = None;
        }
        let tx_before = rig.tx_burst_count();
        let sent = eng.core.transmit_wire(
            &wire,
            GearId::G1,
            seq,
            0,
            true,
            "CONNECT",
            USB_CARRIER_HZ as f64,
            None,
            false,
            Some(|| {
                let st = eng.core.state.lock().unwrap();
                st.in_flight.as_ref().is_some_and(|i| i.seq == seq)
            }),
        );
        assert!(!sent, "pre_tx_gate must abort stale CONNECT once CONN_ACK cleared in_flight");
        assert_eq!(rig.tx_burst_count(), tx_before, "rig must never key PTT for stale CONNECT");
    }

    #[test]
    fn queued_conn_ack_during_turnaround_guard_prevents_second_connect_tx_issue_138() {
        use crate::clock::SimClock;
        use std::collections::VecDeque;

        // Real single-worker reproduction (PR #138 Grok finding #2):
        // Peer CONN_ACK arrives into the backend RX queue while the caller's single worker loop
        // is inside wait_rx_turnaround_guard() right before CONNECT attempt #2.
        // The pre-TX RX-queue gate must defer TX without regulatory abort so the next tick decodes
        // CONN_ACK and transitions to CONNECTED with ZERO second CONNECT TX.
        struct QueuedAckRig {
            guard: Duration,
            tx_count: AtomicU64,
            rx_q: Mutex<VecDeque<RxBurstPacket>>,
            deferred_ack: Mutex<Option<RxBurstPacket>>,
        }

        impl L2RigBackend for QueuedAckRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_count.fetch_add(1, Ordering::SeqCst);
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                self.rx_q.lock().unwrap().pop_front()
            }
            fn has_pending_rx(&self) -> bool {
                !self.rx_q.lock().unwrap().is_empty()
            }
            fn rx_turnaround_guard(&self) -> Duration {
                // On attempt #2, simulate CONN_ACK arriving into the backend RX queue during the
                // turnaround guard wait (before pre_tx_gate runs!).
                if self.tx_count.load(Ordering::SeqCst) >= 1 {
                    if let Some(pkt) = self.deferred_ack.lock().unwrap().take() {
                        self.rx_q.lock().unwrap().push_back(pkt);
                    }
                }
                self.guard
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_105_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(QueuedAckRig {
            guard: Duration::from_millis(680),
            tx_count: AtomicU64::new(0),
            rx_q: Mutex::new(VecDeque::new()),
            deferred_ack: Mutex::new(None),
        });
        let mut cfg = EngineConfig::new("W1AAA");
        cfg.ack_timeout_sec = 6.0;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            rig.clone(),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        eng.connect("HB9AK", None, None).unwrap();
        let (sess_id, conn_seq) = {
            let st = eng.core.state.lock().unwrap();
            (st.session_id, st.in_flight.as_ref().unwrap().seq)
        };

        // Tick 1: transmits CONNECT attempt #1.
        eng.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1, "attempt #1 must transmit");
        assert_eq!(eng.link_state(), LinkState::Connecting);

        // Prepare a real peer-generated CONN_ACK burst to arrive during attempt #2's turnaround guard.
        let mut ack = L2Frame::new(
            FrameType::ConnAck,
            CallsignAddress::parse("HB9AK").unwrap(),
            CallsignAddress::parse("W1AAA").unwrap(),
        );
        ack.session_id = sess_id;
        ack.seq = 1;
        ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((conn_seq as i64).into())),
            cbor_kv("gear", CborValue::Text("G2".to_owned())),
            cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".to_owned())),
            cbor_kv("snr", CborValue::Float(15.0)),
            cbor_kv("evm", CborValue::Float(-18.0)),
        ];
        let ack_wire = pack_l2_frame(&ack).unwrap();
        let phy = ohf_phy::HarqPhyModem::new(8);
        let ack_iq = phy
            .encode_harq_burst(&ack_wire, GearId::G1, "HB9AK", 1, 0, USB_CARRIER_HZ as f64, 0.0)
            .unwrap()
            .baseband_iq;
        *rig.deferred_ack.lock().unwrap() = Some(RxBurstPacket::from_baseband(
            ack_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));

        // Simulate recent RX burst so wait_rx_turnaround_guard() is active, then advance past 2.0 s retry timeout.
        clock.advance_secs_f64(CONNECT_RETRY_WIDE_SEC + 0.1);
        eng.core.state.lock().unwrap().last_rx_burst_mono = Some(clock.now());

        // Tick 2: retry timer fires -> enters wait_rx_turnaround_guard() -> CONN_ACK lands in rx_q ->
        // pre_tx_gate sees has_pending_rx() -> defers TX without transmitting or aborting CONNECT!
        eng.run_tick(Duration::ZERO);
        assert_eq!(
            rig.tx_count.load(Ordering::SeqCst),
            1,
            "pre-TX RX-queue gate must suppress duplicate CONNECT attempt #2"
        );
        assert_eq!(
            eng.link_state(),
            LinkState::Connecting,
            "RX deferral must NOT trigger CONNECT regulatory abort to IDLE"
        );

        // Tick 3: worker drains queued CONN_ACK -> CONNECTED cleanly with only 1 CONNECT TX total!
        eng.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Connected);
        assert_eq!(
            rig.tx_count.load(Ordering::SeqCst),
            1,
            "must reach CONNECTED with zero duplicate CONNECT transmission"
        );
    }

    #[test]
    fn scanner_arrival_offsets_against_complete_encoded_g1_and_n1_connect_bursts() {
        let phy = ohf_phy::HarqPhyModem::new(8);
        let (wide_eng, _) = make_engine("W1AAA", false);
        wide_eng.add_capability("winlink");
        {
            let mut st = wide_eng.core.state.lock().unwrap();
            st.ack_timeout_sec = 6.0;
        }
        wide_eng.connect("HB9AK", None, None).unwrap();
        let (g1_wire, g1_gap) = {
            let st = wide_eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_ref().unwrap();
            (inf.wire_bytes.clone(), inf.retry_timeout_sec)
        };
        let g1_air = phy
            .encode_harq_burst(&g1_wire, GearId::G1, "W1AAA", 1, 0, USB_CARRIER_HZ as f64, 0.0)
            .unwrap()
            .duration_sec;
        let g1_cycle = g1_air + g1_gap;
        let g1_legacy_cycle = g1_air + 6.0;
        assert!(
            g1_cycle <= 4.5,
            "G1 full Winlink CONNECT ({g1_air:.2}s) + gap ({g1_gap:.2}s) = {g1_cycle:.2}s"
        );
        // Idealized arithmetic preamble-start upper bound (40 arrival offsets over [0, cycle)
        // with 4.0 s dwell; real detector lock overhead is exercised separately in Python via
        // MultiSlotBurstDetector): new 2.0 s gap catches >=90% vs ~50% with legacy 6.0 s gap.
        let dwell_4s = 4.0_f64;
        let count_hits = |cycle: f64| -> usize {
            (0..40)
                .filter(|&step| {
                    let arrival = (step as f64 / 40.0) * cycle;
                    let next_preamble = if arrival == 0.0 { 0.0 } else { cycle };
                    next_preamble - arrival <= dwell_4s
                })
                .count()
        };
        let g1_hits = count_hits(g1_cycle);
        let g1_legacy_hits = count_hits(g1_legacy_cycle);
        assert!(
            g1_hits >= 36 && g1_hits > g1_legacy_hits + 10,
            "4.0 s dwell G1 hits={g1_hits}/40 (cycle={g1_cycle:.2}s) vs legacy={g1_legacy_hits}/40 (cycle={g1_legacy_cycle:.2}s)"
        );

        // Narrow N1 full CONNECT (~6.74-7.5 s + 3.0 s gap): verify real air time and honest hit fraction.
        let (narrow_eng, _) = make_engine("W1AAA", false);
        narrow_eng.add_capability("winlink");
        narrow_eng.set_narrow_only(true);
        {
            let mut st = narrow_eng.core.state.lock().unwrap();
            st.ack_timeout_sec = 6.0;
        }
        narrow_eng.connect("HB9AK", None, None).unwrap();
        let (n1_wire, n1_gap) = {
            let st = narrow_eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_ref().unwrap();
            (inf.wire_bytes.clone(), inf.retry_timeout_sec)
        };
        let n1_air = phy
            .encode_harq_burst(&n1_wire, GearId::N1, "W1AAA", 1, 0, USB_CARRIER_HZ as f64, 0.0)
            .unwrap()
            .duration_sec;
        let n1_cycle = n1_air + n1_gap;
        let n1_legacy_cycle = n1_air + 6.0;
        assert!(n1_air > 5.0, "sanity: full N1 CONNECT air time is >5s, got {n1_air:.2}s");
        assert!((n1_gap - CONNECT_RETRY_NARROW_OR_ROBUST_SEC).abs() < 1e-9);
        let n1_hits = count_hits(n1_cycle);
        let n1_legacy_hits = count_hits(n1_legacy_cycle);
        // Improved hit fraction vs legacy 6.0 s gap, while honestly < 100% since n1_air > 4.0 s.
        assert!(
            (12..40).contains(&n1_hits) && n1_hits > n1_legacy_hits,
            "N1 4s dwell hits={n1_hits}/40 (cycle={n1_cycle:.2}s) vs legacy={n1_legacy_hits}/40 (cycle={n1_legacy_cycle:.2}s)"
        );
    }

    #[test]
    fn deferred_data_harq_repair_preserves_rv1_and_sends_immediately_without_timeout() {
        use crate::clock::SimClock;
        use std::collections::VecDeque;

        // Grok PR #138 re-review #2: after DATA RV0 + HARQ NACK requesting RV1, if a noise burst
        // lands in the backend RX queue during turnaround guard and defers TX, the engine must
        // preserve nack_ready=true, rv=1, and prior last_tx_time so the first clear tick after
        // draining noise immediately transmits RV1 (no 6 s stall, no skip to RV2).
        struct DeferRepairRig {
            guard: Duration,
            tx_rvs: Mutex<Vec<u8>>,
            rx_q: Mutex<VecDeque<RxBurstPacket>>,
            inject_noise_once: Mutex<Option<RxBurstPacket>>,
        }

        impl L2RigBackend for DeferRepairRig {
            fn transmit(&self, bb: &[num_complex::Complex64], _usb: &[f64]) {
                let mut phy = ohf_phy::HarqPhyModem::new(4);
                let dec = phy.decode_harq_baseband(
                    bb,
                    ohf_phy::DecodeMode::Wide,
                    DEFAULT_MAX_CFO_HZ,
                    None,
                    1,
                    USB_CARRIER_HZ as f64,
                );
                self.tx_rvs.lock().unwrap().push(dec.rv);
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                self.rx_q.lock().unwrap().pop_front()
            }
            fn has_pending_rx(&self) -> bool {
                !self.rx_q.lock().unwrap().is_empty()
            }
            fn rx_turnaround_guard(&self) -> Duration {
                if let Some(noise) = self.inject_noise_once.lock().unwrap().take() {
                    self.rx_q.lock().unwrap().push_back(noise);
                }
                self.guard
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_105_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(DeferRepairRig {
            guard: Duration::from_millis(680),
            tx_rvs: Mutex::new(Vec::new()),
            rx_q: Mutex::new(VecDeque::new()),
            inject_noise_once: Mutex::new(None),
        });
        let mut cfg = EngineConfig::new("W1AAA");
        cfg.ack_timeout_sec = 6.0;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            rig.clone(),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        let peer = CallsignAddress::parse("HB9AK").unwrap();
        let me = CallsignAddress::parse("W1AAA").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x7777;
            st.connect_originator = "local".to_owned();
        }
        eng.send_stream_data(1, b"HARQ RV1 defer regression payload", true, None, Some(false))
            .unwrap();

        // Tick 1: transmits DATA RV0.
        eng.run_tick(Duration::ZERO);
        assert_eq!(*rig.tx_rvs.lock().unwrap(), vec![0], "expected initial RV0");
        let data_seq = eng.core.state.lock().unwrap().in_flight.as_ref().unwrap().seq;

        // Deliver HARQ NACK requesting RV1.
        let mut nack = L2Frame::new(FrameType::Sack, peer, me);
        nack.session_id = 0x7777;
        nack.seq = 1;
        nack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((data_seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("next_rv", CborValue::Integer(1.into())),
            cbor_kv("sub_count", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Float(10.0)),
            cbor_kv("evm", CborValue::Float(-14.0)),
        ];
        eng.core.handle_sack(&nack);
        {
            let st = eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_ref().unwrap();
            assert!(inf.nack_ready && inf.rv == 1);
        }

        // Stage a noise burst to arrive during the turnaround guard on RV1 repair.
        *rig.inject_noise_once.lock().unwrap() = Some(RxBurstPacket::from_baseband(
            vec![num_complex::Complex64::new(0.0, 0.0); 2000],
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        eng.core.state.lock().unwrap().last_rx_burst_mono = Some(clock.now());

        // Tick 2: deferred by noise in RX queue (no TX yet, nack_ready & rv=1 preserved!).
        eng.run_tick(Duration::ZERO);
        assert_eq!(*rig.tx_rvs.lock().unwrap(), vec![0], "noise deferral must hold TX");
        {
            let st = eng.core.state.lock().unwrap();
            let inf = st.in_flight.as_ref().unwrap();
            assert!(inf.nack_ready, "nack_ready must be restored after RX deferral");
            assert_eq!(inf.rv, 1, "requested RV1 must be preserved after RX deferral");
        }

        // Tick 3 (ZERO 6s wait!): drains noise and immediately transmits RV1!
        eng.run_tick(Duration::ZERO);
        assert_eq!(
            *rig.tx_rvs.lock().unwrap(),
            vec![0, 1],
            "first clear tick after noise must immediately send RV1 (never stall 6s or skip to RV2)"
        );
    }

    #[test]
    fn final_timeout_drains_queued_conn_ack_behind_noise_and_bounded_noise_still_times_out() {
        use crate::clock::SimClock;
        use std::collections::VecDeque;

        // Grok PR #138 re-review #3: [noise, CONN_ACK] queued on the final CONNECT attempt past
        // deadline must decode CONN_ACK -> CONNECTED instead of dropping to IDLE, while continuous
        // noise past MAX_RX_DRAIN_PER_TICK must still allow the watchdog timeout to commit.
        struct QueueRig {
            tx_count: AtomicU64,
            rx_q: Mutex<VecDeque<RxBurstPacket>>,
        }
        impl L2RigBackend for QueueRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_count.fetch_add(1, Ordering::SeqCst);
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                self.rx_q.lock().unwrap().pop_front()
            }
            fn has_pending_rx(&self) -> bool {
                !self.rx_q.lock().unwrap().is_empty()
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_105_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(QueueRig {
            tx_count: AtomicU64::new(0),
            rx_q: Mutex::new(VecDeque::new()),
        });
        let mut cfg = EngineConfig::new("W1AAA");
        cfg.ack_timeout_sec = 6.0;
        cfg.max_harq_attempts = 1;
        cfg.max_link_timeouts = 1;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            rig.clone(),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        eng.connect("HB9AK", None, None).unwrap();
        let (sess_id, conn_seq) = {
            let st = eng.core.state.lock().unwrap();
            (st.session_id, st.in_flight.as_ref().unwrap().seq)
        };
        // Tick 1: transmits the single allowed CONNECT attempt.
        eng.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);

        // Queue [noise, CONN_ACK] and advance past the final timeout deadline.
        let mut ack = L2Frame::new(
            FrameType::ConnAck,
            CallsignAddress::parse("HB9AK").unwrap(),
            CallsignAddress::parse("W1AAA").unwrap(),
        );
        ack.session_id = sess_id;
        ack.seq = 1;
        ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((conn_seq as i64).into())),
            cbor_kv("gear", CborValue::Text("G2".to_owned())),
            cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".to_owned())),
            cbor_kv("snr", CborValue::Float(15.0)),
            cbor_kv("evm", CborValue::Float(-18.0)),
        ];
        let phy = ohf_phy::HarqPhyModem::new(8);
        let ack_iq = phy
            .encode_harq_burst(&pack_l2_frame(&ack).unwrap(), GearId::G1, "HB9AK", 1, 0, USB_CARRIER_HZ as f64, 0.0)
            .unwrap()
            .baseband_iq;
        {
            let mut q = rig.rx_q.lock().unwrap();
            q.push_back(RxBurstPacket::from_baseband(
                vec![num_complex::Complex64::new(0.0, 0.0); 2000],
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
            q.push_back(RxBurstPacket::from_baseband(
                ack_iq,
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
        }
        clock.advance_secs_f64(CONNECT_RETRY_WIDE_SEC + 1.0);

        // Tick 2: drains noise + CONN_ACK before final timeout -> CONNECTED!
        eng.run_tick(Duration::ZERO);
        assert_eq!(
            eng.link_state(),
            LinkState::Connected,
            "queued CONN_ACK behind noise on final timeout must reach CONNECTED"
        );

        // Bounded drain check: continuous unrelated noise past MAX_RX_DRAIN_PER_TICK must NOT stall watchdog.
        eng.abort();
        eng.connect("HB9AK", None, None).unwrap();
        eng.run_tick(Duration::ZERO);
        clock.advance_secs_f64(CONNECT_RETRY_WIDE_SEC + 1.0);
        for _ in 0..(MAX_RX_DRAIN_PER_TICK + 4) {
            rig.rx_q.lock().unwrap().push_back(RxBurstPacket::from_baseband(
                vec![num_complex::Complex64::new(0.0, 0.0); 1000],
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
        }
        // Within <= MAX_RX_DRAIN_PER_TICK + 2 ticks the watchdog must fire even if noise keeps arriving.
        for _ in 0..(MAX_RX_DRAIN_PER_TICK + 2) {
            if eng.link_state() == LinkState::Idle {
                break;
            }
            rig.rx_q.lock().unwrap().push_back(RxBurstPacket::from_baseband(
                vec![num_complex::Complex64::new(0.0, 0.0); 1000],
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
            eng.run_tick(Duration::ZERO);
        }
        assert_eq!(
            eng.link_state(),
            LinkState::Idle,
            "continuous unrelated noise must not indefinitely stall the final timeout watchdog"
        );
    }

    #[test]
    fn sustained_rx_backlog_expires_default_connect_without_keying_and_clearing_backlog_recovers() {
        use crate::clock::SimClock;
        use std::collections::VecDeque;

        // Grok PR #138 re-review at 08c08bc:
        // 1. Default retry budget (max_link_timeouts=3, max_harq_attempts=5, ack_timeout=6s):
        //    send CONNECT once, queue 9 noise packets and replenish 8 per tick (1 always remains
        //    after each MAX_RX_DRAIN_PER_TICK=8 drain), advancing 5s per tick with channel clear.
        //    Must expire to IDLE without keying a second TX over pending RX!
        struct BacklogRig {
            tx_count: AtomicU64,
            rx_q: Mutex<VecDeque<RxBurstPacket>>,
        }
        impl L2RigBackend for BacklogRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_count.fetch_add(1, Ordering::SeqCst);
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                self.rx_q.lock().unwrap().pop_front()
            }
            fn has_pending_rx(&self) -> bool {
                !self.rx_q.lock().unwrap().is_empty()
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_105_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let make_noise = || {
            RxBurstPacket::from_baseband(
                vec![num_complex::Complex64::new(0.0, 0.0); 1000],
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            )
        };

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(BacklogRig {
            tx_count: AtomicU64::new(0),
            rx_q: Mutex::new(VecDeque::new()),
        });
        let mut cfg = EngineConfig::new("W1AAA");
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        cfg.max_harq_attempts = 5;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            rig.clone(),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        eng.connect("HB9AK", None, None).unwrap();
        eng.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);

        // Queue 9 noise packets initially, then replenish 8 per tick (1 always remains).
        for _ in 0..9 {
            rig.rx_q.lock().unwrap().push_back(make_noise());
        }
        for _ in 0..24 {
            clock.advance_secs_f64(5.0);
            eng.run_tick(Duration::ZERO);
            if eng.link_state() == LinkState::Idle {
                break;
            }
            for _ in 0..MAX_RX_DRAIN_PER_TICK {
                rig.rx_q.lock().unwrap().push_back(make_noise());
            }
        }
        assert_eq!(
            eng.link_state(),
            LinkState::Idle,
            "sustained RX backlog must expire CONNECTING to IDLE well before 120 s"
        );
        assert_eq!(
            rig.tx_count.load(Ordering::SeqCst),
            1,
            "stalled session must end without keying over pending RX"
        );
        assert_eq!(eng.core.state.lock().unwrap().last_disconnect_reason, "timeout");

        // 2. Temporary backlog that clears after 2 ticks (10 s < 36 s) sends CONNECT attempt #2 cleanly.
        rig.rx_q.lock().unwrap().clear();
        rig.tx_count.store(0, Ordering::SeqCst);
        eng.connect("HB9AK", None, None).unwrap();
        eng.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);
        for _ in 0..9 {
            rig.rx_q.lock().unwrap().push_back(make_noise());
        }
        for _ in 0..2 {
            clock.advance_secs_f64(5.0);
            eng.run_tick(Duration::ZERO);
            for _ in 0..MAX_RX_DRAIN_PER_TICK {
                rig.rx_q.lock().unwrap().push_back(make_noise());
            }
        }
        assert_eq!(eng.link_state(), LinkState::Connecting);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);
        // Stop replenishing: next two ticks drain remaining noise and transmit CONNECT attempt #2.
        clock.advance_secs_f64(5.0);
        eng.run_tick(Duration::ZERO);
        clock.advance_secs_f64(5.0);
        eng.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Connecting);
        assert_eq!(
            rig.tx_count.load(Ordering::SeqCst),
            2,
            "clearing temporary RX backlog must resume ordinary CONNECT retry"
        );

        // 3. Temporary backlog that delivers a valid CONN_ACK reaches CONNECTED without extra TX.
        let (sess_id, conn_seq) = {
            let st = eng.core.state.lock().unwrap();
            (st.session_id, st.in_flight.as_ref().unwrap().seq)
        };
        let mut ack = L2Frame::new(
            FrameType::ConnAck,
            CallsignAddress::parse("HB9AK").unwrap(),
            CallsignAddress::parse("W1AAA").unwrap(),
        );
        ack.session_id = sess_id;
        ack.seq = 1;
        ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((conn_seq as i64).into())),
            cbor_kv("gear", CborValue::Text("G2".to_owned())),
            cbor_kv("proto", CborValue::Text("ohf2800-l2-v3.2".to_owned())),
            cbor_kv("snr", CborValue::Float(15.0)),
            cbor_kv("evm", CborValue::Float(-18.0)),
        ];
        let phy = ohf_phy::HarqPhyModem::new(8);
        let ack_iq = phy
            .encode_harq_burst(&pack_l2_frame(&ack).unwrap(), GearId::G1, "HB9AK", 1, 0, USB_CARRIER_HZ as f64, 0.0)
            .unwrap()
            .baseband_iq;
        {
            let mut q = rig.rx_q.lock().unwrap();
            for _ in 0..9 {
                q.push_back(make_noise());
            }
            q.push_back(RxBurstPacket::from_baseband(
                ack_iq,
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Wide,
            ));
        }
        clock.advance_secs_f64(5.0);
        eng.run_tick(Duration::ZERO); // drains 8 noise, defers TX (2 left)
        clock.advance_secs_f64(5.0);
        eng.run_tick(Duration::ZERO); // drains 1 noise + CONN_ACK -> CONNECTED!
        assert_eq!(eng.link_state(), LinkState::Connected);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 2, "must reach CONNECTED without a 3rd CONNECT TX");
    }

    #[test]
    fn matching_short_sack_clears_rx_defer_watchdog_for_later_backlog_issue_138() {
        use crate::clock::SimClock;
        use ohf_phy::ShortSack;
        use std::collections::VecDeque;

        // Grok PR #138 watchdog recheck at 305aed7:
        // 1. 500 Hz v2 session sends DATA #1; 9 noise packets + peer Short-SACK arrive when retry
        //    is due -> tick 1 defers retry (stamping rx_defer_wait_since), tick 2 drains noise +
        //    Short-SACK (acking all DATA and clearing rx_defer_wait_since).
        // 2. Advance 40 s (> 36 s watchdog interval) with no outstanding DATA.
        // 3. Queue new DATA #2 and a fresh batch of 9 noise packets -> must NOT drop to IDLE;
        //    second batch gets a fresh timeout budget and DATA #2 transmits once queue drains!
        struct BacklogRig {
            tx_count: AtomicU64,
            rx_q: Mutex<VecDeque<RxBurstPacket>>,
        }
        impl L2RigBackend for BacklogRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {
                self.tx_count.fetch_add(1, Ordering::SeqCst);
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                self.rx_q.lock().unwrap().pop_front()
            }
            fn has_pending_rx(&self) -> bool {
                !self.rx_q.lock().unwrap().is_empty()
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_105_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let make_noise = || {
            RxBurstPacket::from_baseband(
                vec![num_complex::Complex64::new(0.0, 0.0); 1000],
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Narrow,
            )
        };

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(BacklogRig {
            tx_count: AtomicU64::new(0),
            rx_q: Mutex::new(VecDeque::new()),
        });
        let mut cfg = EngineConfig::new("W1AAA");
        cfg.narrow_only = true;
        cfg.ack_timeout_sec = 6.0;
        cfg.max_link_timeouts = 3;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            rig.clone(),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("HB9AK").unwrap());
            st.session_id = 0x55AA;
            st.connect_originator = "local".to_owned();
            st.peer_narrow_v2 = true;
            st.acm.set_extended_narrow(true);
            st.last_peer_rx_mono = Some(clock.now());
        }

        // Send DATA #1.
        eng.send_stream_data(1, b"first narrow payload", false, None, Some(false))
            .unwrap();
        eng.run_tick(Duration::ZERO);
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);
        let seq1 = eng.core.state.lock().unwrap().in_flight.as_ref().unwrap().seq;

        // Queue 9 noise packets ahead of a real peer Short-SACK when DATA #1 retry is due.
        let phy = ohf_phy::HarqPhyModem::new(8);
        let ss = ShortSack {
            session_id: 0x55AA,
            ack_seq: seq1,
            ok: true,
            next_rv: 0,
            sub_count: 1,
            ack_bitmap: 0x01,
            rec_gear: GearId::N2,
            snr_db: Some(12.0),
            evm_db: Some(-16.0),
            robust_bpsk: false,
        };
        let ss_iq = phy
            .encode_narrow_short_sack(&ss, USB_CARRIER_HZ as f64, 0.0)
            .baseband_iq;
        {
            let mut q = rig.rx_q.lock().unwrap();
            for _ in 0..9 {
                q.push_back(make_noise());
            }
            q.push_back(RxBurstPacket::from_baseband(
                ss_iq,
                USB_CARRIER_HZ as f64,
                ohf_phy::DecodeMode::Narrow,
            ));
        }

        clock.advance_secs_f64(6.5);
        eng.run_tick(Duration::ZERO); // drains 8 noise, defers retry (stamps rx_defer_wait_since)
        assert!(eng.core.state.lock().unwrap().rx_defer_wait_since.is_some());
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);

        eng.run_tick(Duration::ZERO); // drains 1 noise + Short-SACK -> ACKs DATA #1 & clears timer!
        assert_eq!(eng.link_state(), LinkState::Connected);
        assert!(eng.core.state.lock().unwrap().in_flight.is_none());
        assert!(
            eng.core.state.lock().unwrap().rx_defer_wait_since.is_none(),
            "matching peer Short-SACK must clear rx_defer_wait_since"
        );

        // Advance 40 s (> 36 s watchdog limit) with no outstanding DATA, then send DATA #2 behind 9 noise packets.
        clock.advance_secs_f64(40.0);
        eng.send_stream_data(1, b"second narrow payload after quiet", false, None, Some(false))
            .unwrap();
        {
            let mut q = rig.rx_q.lock().unwrap();
            for _ in 0..9 {
                q.push_back(make_noise());
            }
        }
        eng.run_tick(Duration::ZERO); // drains 8 noise, defers DATA #2 with a FRESH watchdog budget!
        assert_eq!(
            eng.link_state(),
            LinkState::Connected,
            "second backlog after Short-SACK + 40 s quiet must NOT trip stale RX watchdog"
        );
        assert_eq!(rig.tx_count.load(Ordering::SeqCst), 1);

        eng.run_tick(Duration::ZERO); // drains final noise packet and transmits DATA #2!
        assert_eq!(eng.link_state(), LinkState::Connected);
        assert_eq!(
            rig.tx_count.load(Ordering::SeqCst),
            2,
            "DATA #2 must transmit cleanly once second backlog drains"
        );
    }

    #[test]
    fn wide_fast_turn_negotiation_steady_classifier_and_post_sack_yield_gating() {
        use crate::ml_acm::RxHistorySummary;
        use ohf_phy::HarqRxResult;

        // 1. 4-gate is_wide_channel_steady classifier checks.
        let mut rx = HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: GearId::G4,
                narrow_mode: false,
                n_payload_blocks: 30,
                payload_len: 1000,
                callsign: "HB9AUR".to_owned(),
                seq_num: 1,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: 17.0,
            evm_db: -16.5,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.20,
            doppler_coherence: 0.995,
            est_doppler_hz: 0.25,
            ch_h_profile_db: vec![-2.0, -1.0, -0.5, -0.2, 0.0, 0.2, 0.1, -0.1, 0.0, 0.3, 0.1, -0.2, -0.5, -1.0, -1.5, -2.5],
            est_noise_var: 0.02,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let clean_hist = RxHistorySummary {
            norm_snr_db: 17.0,
            norm_evm_db: -16.5,
            snr_ewma: 17.0,
            evm_ewma: -16.5,
            snr_trend_db: 0.0,
            snr_std_recent: 0.4,
            evm_std_recent: 0.3,
            recent_rv0_rate: 1.0,
            recent_fail_rate: 0.0,
            dt_since_prev_sec: 4.0,
        };
        assert!(!EngineState::is_wide_channel_steady(&rx, &clean_hist, 1), "n_obs < 2 must hold off");
        assert!(EngineState::is_wide_channel_steady(&rx, &clean_hist, 2), "clean groundwave must pass all 4 gates");

        // Gate 1: Doppler
        let mut r_dop = rx.clone();
        r_dop.doppler_coherence = 0.97;
        assert!(!EngineState::is_wide_channel_steady(&r_dop, &clean_hist, 3));
        // Gate 2: Equalizer fidelity / PA clip (snr + evm > 2.2)
        let mut r_clip = rx.clone();
        r_clip.evm_db = -14.0;
        assert!(!EngineState::is_wide_channel_steady(&r_clip, &clean_hist, 3));
        // Gate 3: Center passband notch (> 3.2 dB), missing h_profile (fail closed), or delay spread >= 0.75 ms
        let mut r_empty_prof = rx.clone();
        r_empty_prof.ch_h_profile_db.clear();
        assert!(!EngineState::is_wide_channel_steady(&r_empty_prof, &clean_hist, 3));
        let mut r_notch = rx.clone();
        r_notch.ch_h_profile_db[7] = -4.5;
        assert!(!EngineState::is_wide_channel_steady(&r_notch, &clean_hist, 3));
        rx.delay_spread_ms = 0.65;
        assert!(EngineState::is_wide_channel_steady(&rx, &clean_hist, 3));
        rx.delay_spread_ms = 0.80;
        assert!(!EngineState::is_wide_channel_steady(&rx, &clean_hist, 3));
        rx.delay_spread_ms = 0.20;
        // Gate 4: QRN blanking, CW notching, or SNR volatility / recent fail
        let mut r_cw = rx.clone();
        r_cw.cw_notched_bins = 2;
        assert!(!EngineState::is_wide_channel_steady(&r_cw, &clean_hist, 3));
        let mut noisy_hist = clean_hist;
        noisy_hist.snr_std_recent = 1.8;
        assert!(!EngineState::is_wide_channel_steady(&rx, &noisy_hist, 3));

        // 2. FLAG_FAST_TURN negotiation on CONNECT/CONN_ACK + post_sack_yield gating on single DATA
        //    and partial DATA_BURST (Winlink B2F turn-around).
        let (eng, _rig) = make_engine("NT7S", false);
        let pkt = RxBurstPacket::from_baseband(vec![], USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide);
        eng.connect("HB9AUR", None, None).unwrap();
        let conn_flags = eng
            .core
            .state
            .lock()
            .unwrap()
            .in_flight
            .as_ref()
            .unwrap()
            .frame
            .flags;
        assert_ne!(conn_flags & FLAG_FAST_TURN, 0, "CONNECT must advertise FLAG_FAST_TURN");

        let me = CallsignAddress::parse("NT7S").unwrap();
        let peer = CallsignAddress::parse("HB9AUR").unwrap();
        let mut ack = L2Frame::new(FrameType::ConnAck, peer.clone(), me.clone());
        ack.session_id = eng.core.state.lock().unwrap().session_id;
        ack.seq = 1;
        ack.flags = FLAG_FAST_TURN | FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP;
        ack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(1.into())),
            cbor_kv("snr", CborValue::Integer(18.into())),
            cbor_kv("evm", CborValue::Integer((-17i64).into())),
            cbor_kv("rec_gear", CborValue::Text("G4".to_owned())),
        ];
        eng.core.handle_conn_ack(&ack);
        assert!(
            eng.core
                .state
                .lock()
                .unwrap()
                .peer_capabilities
                .iter()
                .any(|c| c == CAP_FAST_TURN),
            "CONN_ACK with FLAG_FAST_TURN must record CAP_FAST_TURN"
        );

        // Single non-FIN DATA frame on G4 (base max_subframes=5 > 1) must NOT arm sack_yield_until.
        let mut single_data = L2Frame::new(FrameType::Data, peer.clone(), me.clone());
        single_data.seq = 50;
        single_data.session_id = ack.session_id;
        single_data.stream_id = 5;
        single_data.payload = b"FS Y\r".to_vec();
        eng.core.handle_data(&single_data, &rx, &pkt);
        assert!(
            eng.core.state.lock().unwrap().sack_yield_until.is_none(),
            "single DATA on multi-subframe wide gear must not arm post_sack_yield"
        );

        // Partial tail DATA_BURST (2 subframes on G4 where base max_subframes=5) must NOT arm sack_yield_until.
        let mut partial_burst = L2Frame::new(FrameType::DataBurst, peer.clone(), me.clone());
        partial_burst.seq = 51;
        partial_burst.session_id = ack.session_id;
        for i in 0..2usize {
            partial_burst.subframes.push(SubFrame {
                stream_id: 5,
                flags: 0,
                stream_offset: (5 + i * 4) as u32,
                payload: b"tail".to_vec(),
            });
        }
        eng.core.handle_data_burst(&partial_burst, &rx, &pkt);
        assert!(
            eng.core.state.lock().unwrap().sack_yield_until.is_none(),
            "partial tail DATA_BURST (< base max_subframes) must not arm post_sack_yield"
        );
    }

    #[test]
    fn reverse_sack_hint_stamps_data_flags_and_guides_asymmetric_sack_gear() {
        let (eng, _rig) = make_engine("NT7S", false);
        let me = CallsignAddress::parse("NT7S").unwrap();
        let peer = CallsignAddress::parse("W7AW").unwrap();

        let make_wide_rx = |snr: f64| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                callsign: "W7AW".to_owned(),
                gear_id: GearId::G3,
                narrow_mode: false,
                n_payload_blocks: 8,
                seq_num: 10,
                version: 2,
                rv: 0,
                payload_len: 100,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: -snr + 1.0,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: 0.2,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.0,
            ch_h_profile_db: vec![0.0; 16],
            est_noise_var: 0.01,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };

        // 1. Outbound DATA stamps rv=0 for legacy peer, and rv=1/2/3 for CAP_FAST_TURN wide peer.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x1234;
            st.last_peer_rx_wide_snr_db = Some(14.0);
            st.last_peer_rx_coh = 0.95;
            st.last_peer_rx_tau_ms = 0.3;
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"legacy");
            let (f_leg, _, _) = st.pick_next_data_frame_locked().expect("legacy DATA");
            assert_eq!(f_leg.rv(), 0, "legacy peer without CAP_FAST_TURN must keep rv=0");

            st.peer_capabilities.push(CAP_FAST_TURN.to_owned());
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"hi-snr");
            let (f_hi, _, _) = st.pick_next_data_frame_locked().expect("hi-snr DATA");
            assert_eq!(f_hi.rv(), 3, "wide SNR >= 8.5 & coh >= 0.50 must stamp hint=3 (G2)");

            st.last_peer_rx_wide_snr_db = Some(4.0);
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"mid-snr");
            let (f_mid, _, _) = st.pick_next_data_frame_locked().expect("mid-snr DATA");
            assert_eq!(f_mid.rv(), 2, "wide SNR in [0, 8.5) must stamp hint=2 (G1)");

            st.last_peer_rx_wide_snr_db = Some(-3.0);
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"low-snr");
            let (f_low, _, _) = st.pick_next_data_frame_locked().expect("low-snr DATA");
            assert_eq!(f_low.rv(), 1, "wide SNR < 0 must stamp hint=1 (robust)");

            // Active link timeouts must suppress stale pre-fade hints (rv=0).
            st.last_peer_rx_wide_snr_db = Some(25.0);
            st.consecutive_link_timeouts = 1;
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"fade-retry");
            let (f_fade, _, _) = st.pick_next_data_frame_locked().expect("fade-retry DATA");
            assert_eq!(f_fade.rv(), 0, "link timeout must suppress stale pre-fade reverse_sack_hint");
            st.consecutive_link_timeouts = 0;
        }

        // 2. Inbound peer_sack_hint guides SACK gear on positive wide SACKs, while force_robust overrides.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.acm.set_gear(GearId::G3);
            st.peer_sack_hint = 1; // Peer hears our QRP TX weakly -> must NOT send G2 SACK!
        }
        let strong_rx = make_wide_rx(18.0);
        eng.core.send_sack(peer.clone(), 40, true, 0, &strong_rx, None, 1500.0, 0x1234, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("hint=1 SACK");
            assert_eq!(item.gear_id, GearId::G1, "hint=1 must prevent unproven G2 SACK on asymmetric path");
            st.peer_sack_hint = 3; // Peer hears our TX strongly -> allow G2 SACK
            st.acm.set_gear(GearId::G1);
        }
        let mid_rx = make_wide_rx(4.0);
        eng.core.send_sack(peer.clone(), 41, true, 0, &mid_rx, None, 1500.0, 0x1234, None, 0, false, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("hint=3 SACK");
            assert_eq!(item.gear_id, GearId::G2, "hint=3 must upgrade positive wide SACK to G2");
        }
        // force_robust=true ignores hint=3 and keeps rugged G1.
        eng.core.send_sack(peer.clone(), 41, true, 0, &strong_rx, None, 1500.0, 0x1234, None, 0, true, false);
        {
            let mut st = eng.core.state.lock().unwrap();
            let item = st.pending_control_tx.pop().expect("force_robust SACK");
            assert_eq!(item.gear_id, GearId::G1, "force_robust must override peer_sack_hint");
        }

        // 3. Gate 3 steady-passband check: accept 2.4 kHz SSB roofing filter (flat [3..13],
        //    0.38 ms delay spread) while rejecting 2.2 kHz narrow IF (>3.2 dB ripple on [3..13])
        //    and multipath (>= 0.45 ms).
        {
            let hist = crate::ml_acm::RxHistorySummary {
                norm_snr_db: 22.0,
                norm_evm_db: -21.0,
                snr_ewma: 22.0,
                evm_ewma: -21.0,
                snr_trend_db: 0.0,
                snr_std_recent: 0.3,
                evm_std_recent: 0.2,
                recent_rv0_rate: 1.0,
                recent_fail_rate: 0.0,
                dt_since_prev_sec: 4.0,
            };
            let mut rx_ssb24 = make_wide_rx(22.0);
            rx_ssb24.evm_db = -21.0;
            rx_ssb24.delay_spread_ms = 0.65;
            // Steep band-edge roll-off at bins 0..2 and 14..15, flat across center 1.5 kHz [3..13]
            rx_ssb24.ch_h_profile_db = vec![-9.0, -6.0, -4.2, -1.0, 0.0, 0.3, 0.2, 0.1, 0.0, -0.1, 0.1, -0.2, -1.2, -4.5, -7.0, -10.0];
            assert!(
                EngineState::is_wide_channel_steady(&rx_ssb24, &hist, 3),
                "2.4 kHz SSB roofing filter with flat [3..13] and 0.65 ms Icom DSP delay spread should stay steady"
            );

            let mut rx_if22 = rx_ssb24.clone();
            rx_if22.ch_h_profile_db[3] = -4.0;
            assert!(
                !EngineState::is_wide_channel_steady(&rx_if22, &hist, 3),
                "2.2 kHz narrow IF (>3.2 dB ripple in [3..13]) must be rejected by Gate 3"
            );

            let mut rx_mp = rx_ssb24.clone();
            rx_mp.delay_spread_ms = 0.78;
            assert!(
                !EngineState::is_wide_channel_steady(&rx_mp, &hist, 3),
                "multipath >= 0.75 ms must be rejected by Gate 3"
            );
        }

        // 4. HARQ retry (`rx.rv > 0`) must clear `peer_sack_hint` instead of trusting a stale
        //    pre-fade hint carried in frozen `wire_bytes`.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.peer_sack_hint = 3;
        }
        let mut f_retry = L2Frame::new(FrameType::Data, peer.clone(), me);
        f_retry.seq = 77;
        f_retry.session_id = 0x1234;
        f_retry.stream_id = 1;
        f_retry.stream_offset = 0;
        f_retry.flags = 3u8 << 5; // stale hint=3 from RV0
        f_retry.payload = b"retry-data".to_vec();
        let mut rx_rv1 = make_wide_rx(14.0);
        rx_rv1.rv = 1;
        let pkt = RxBurstPacket::from_baseband(Vec::new(), 1500.0, ohf_phy::DecodeMode::Auto);
        eng.core.handle_data(&f_retry, &rx_rv1, &pkt);
        {
            let st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.peer_sack_hint, 0,
                "HARQ retry (rx.rv > 0) must clear stale pre-fade peer_sack_hint"
            );
        }
    }

    #[test]
    fn hdr_only_on_already_decoded_seq_resends_positive_ack_instead_of_nack() {
        use crate::cbor::cbor_as_u64;
        use crate::clock::SimClock;

        struct NoopRig;
        impl L2RigBackend for NoopRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
        }

        let clock = Arc::new(SimClock::new());
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("K5PO"),
            Arc::new(NoopRig),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let peer = CallsignAddress::parse("NT7S").unwrap();
        let me = CallsignAddress::parse("K5PO").unwrap();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x55AA;
            st.session_carrier_hz = 1500.0;
        }

        // 1. Decode a clean 3-subframe DATA_BURST seq=16721 at G2 RV0; pretend our SACK was lost.
        let mut burst = L2Frame::new(FrameType::DataBurst, peer.clone(), me.clone());
        burst.seq = 16721;
        burst.session_id = 0x55AA;
        for idx in 0..3usize {
            burst.subframes.push(SubFrame {
                stream_id: 2,
                flags: 0,
                stream_offset: (idx * 8) as u32,
                payload: format!("payload{idx}").into_bytes(),
            });
        }
        let wire = pack_l2_frame(&burst).unwrap();
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let enc_rv0 = tx_phy
            .encode_harq_burst(&wire, GearId::G2, "NT7S", 16721, 0, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            enc_rv0.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(st.last_data_ack_seq, Some(16721));
            let first_sack = st.pending_control_tx.pop().expect("initial positive SACK");
            assert_eq!(first_sack.frame.meta_get("ok").and_then(cbor_as_bool), Some(true));
            assert_eq!(first_sack.frame.meta_get("ack_bitmap").and_then(cbor_as_u64), Some(0b111));
        }

        // 2. Peer did not hear our SACK and resends punctured RV2 of seq=16721, which cannot
        //    self-decode once our HARQ soft buffer for 16721 was cleared (HDR_ONLY: Hdr=OK, Pay=CRC_FAIL).
        let enc_rv2 = tx_phy
            .encode_harq_burst(&wire, GearId::G2, "NT7S", 16721, 2, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            enc_rv2.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let mut st = eng.core.state.lock().unwrap();
            let reack = st.pending_control_tx.pop().expect("re-ACK SACK on already-decoded HDR_ONLY");
            assert_eq!(reack.frame.ftype, FrameType::Sack);
            assert_eq!(reack.frame.meta_get("ack_seq").and_then(cbor_as_u64), Some(16721));
            assert_eq!(
                reack.frame.meta_get("ok").and_then(cbor_as_bool),
                Some(true),
                "already-decoded seq HDR_ONLY must re-ACK (ok=true), never trap peer in NACK loop"
            );
            assert_eq!(reack.frame.meta_get("ack_bitmap").and_then(cbor_as_u64), Some(0b111));
            assert_eq!(reack.frame.meta_get("sub_count").and_then(cbor_as_u64), Some(3));
            assert_eq!(reack.gear_id, GearId::G1, "re-ACK must use robust control gear");
        }

        // 3. A genuinely undecoded new seq=16722 RV2 HDR_ONLY must still send a normal NACK (ok=false).
        let mut burst2 = burst.clone();
        burst2.seq = 16722;
        let wire2 = pack_l2_frame(&burst2).unwrap();
        let enc_new_rv2 = tx_phy
            .encode_harq_burst(&wire2, GearId::G2, "NT7S", 16722, 2, 1500.0, 0.0)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            enc_new_rv2.baseband_iq,
            1500.0,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let mut st = eng.core.state.lock().unwrap();
            let nack = st.pending_control_tx.pop().expect("NACK for undecoded new seq");
            assert_eq!(nack.frame.meta_get("ack_seq").and_then(cbor_as_u64), Some(16722));
            assert_eq!(nack.frame.meta_get("ok").and_then(cbor_as_bool), Some(false));
        }
    }

    #[test]
    fn g2_sack_threshold_and_sack_reverse_nack_protect_data_gear() {
        use crate::clock::SimClock;

        struct NoopRig;
        impl L2RigBackend for NoopRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
        }

        let clock = Arc::new(SimClock::new());
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("K5PO"),
            Arc::new(NoopRig),
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let peer = CallsignAddress::parse("NT7S").unwrap();
        let me = CallsignAddress::parse("K5PO").unwrap();
        let make_wide_rx = |snr_db: f64, coh: f64, tau_ms: f64| -> HarqRxResult {
            HarqRxResult {
                detected: true,
                header_ok: true,
                payload_ok: true,
                header: Some(BurstHeader {
                    callsign: "NT7S".to_owned(),
                    gear_id: GearId::G2,
                    narrow_mode: false,
                    n_payload_blocks: 8,
                    seq_num: 10,
                    version: 2,
                    rv: 0,
                    payload_len: 300,
                    is_beacon: false,
                    beacon: None,
                }),
                payload: Vec::new(),
                rv: 0,
                harq_combined: false,
                harq_rv_count: 1,
                next_rv_needed: 0,
                total_cfo_hz: 0.0,
                sro_ppm: 0.0,
                est_snr_db: snr_db,
                evm_db: -(snr_db.max(1.0)),
                hum_freq_hz: 0.0,
                hum_gain_db: 0.0,
                delay_spread_ms: tau_ms,
                doppler_coherence: coh,
                est_doppler_hz: 0.0,
                ch_h_profile_db: vec![0.0; 16],
                est_noise_var: 0.01,
                blanked_fraction: 0.0,
                cw_notched_bins: 0,
                carrier_hz: USB_CARRIER_HZ as f64,
                sync: None,
                tracking: None,
                raw_decoded_bytes: Vec::new(),
                eq_symbols: Vec::new(),
                short_sack: None,
            }
        };

        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x3344;
            st.session_carrier_hz = 1500.0;
            st.peer_capabilities = vec![CAP_FAST_TURN.to_owned()];
            st.acm.set_gear(GearId::G2);

            // 9.5 dB QSB crest must NOT hint G2 SACK (hint=2 -> rugged G1); >= 12.0 dB clean hints 3.
            st.last_peer_rx_wide_snr_db = Some(9.5);
            st.last_peer_rx_coh = 0.85;
            st.last_peer_rx_tau_ms = 0.3;
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"qsb-crest");
            let (f_crest, _, _) = st.pick_next_data_frame_locked().unwrap();
            assert_eq!(f_crest.rv(), 2, "9.5 dB fading crest must stay on hint=2 (G1 SACK)");

            st.last_peer_rx_wide_snr_db = Some(13.0);
            st.last_peer_rx_coh = 0.55; // too volatile for G2 SACK
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"volatile");
            let (f_vol, _, _) = st.pick_next_data_frame_locked().unwrap();
            assert_eq!(f_vol.rv(), 2, "low coherence (<0.65) must stay on hint=2 (G1 SACK)");

            st.last_peer_rx_coh = 0.90;
            st.last_peer_rx_tau_ms = 2.2; // multipath too high for G2 SACK
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"multipath");
            let (f_mp, _, _) = st.pick_next_data_frame_locked().unwrap();
            assert_eq!(f_mp.rv(), 2, "tau >= 2.0 ms must stay on hint=2 (G1 SACK)");

            st.last_peer_rx_tau_ms = 0.4;
            st.get_or_create_stream_locked(1).tx_buf.extend_from_slice(b"clean");
            let (f_clean, _, _) = st.pick_next_data_frame_locked().unwrap();
            assert_eq!(f_clean.rv(), 3, ">=12 dB clean reverse channel allows hint=3 (G2 SACK)");
        }

        // 9.5 dB incoming without hint must send G1 SACK (not G2); 13 dB clean sends G2.
        eng.core.send_sack(peer.clone(), 50, true, 0, &make_wide_rx(9.5, 0.85, 0.3), None, 1500.0, 0x3344, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G1,
            "9.5 dB SACK without hint must stay on G1"
        );
        eng.core.send_sack(peer.clone(), 51, true, 0, &make_wide_rx(13.0, 0.90, 0.3), None, 1500.0, 0x3344, None, 0, false, false);
        let g2_sack = eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(g2_sack.gear_id, GearId::G2, "13 dB clean SACK should use G2");

        // Peer NACKs our G2 SACK (`sack_reverse` with ok=false):
        // - DATA gear (G2) must NOT be slammed to G1/G0 and consecutive_failures stays 0
        // - SNR EWMA is observed
        // - SACK is retried immediately at G1
        // - Future G2 SACKs are blocked until a newer successful outbound report arrives
        let mut nack_of_sack = L2Frame::new(FrameType::Sack, peer.clone(), me);
        nack_of_sack.seq = 900;
        nack_of_sack.session_id = 0x3344;
        nack_of_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer((g2_sack.frame.seq as i64).into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("next_rv", CborValue::Integer(1u64.into())),
            cbor_kv("sub_count", CborValue::Integer(0u64.into())),
            cbor_kv("snr", CborValue::Float(2.5)),
            cbor_kv("evm", CborValue::Float(-2.0)),
            cbor_kv("rec_gear", CborValue::Text("N1".to_owned())),
        ];
        let tx_phy = ohf_phy::HarqPhyModem::new(16);
        let bb = tx_phy
            .encode_harq_burst(&pack_l2_frame(&nack_of_sack).unwrap(), GearId::G1, "NT7S", 900, 0, 1500.0, 0.0)
            .unwrap()
            .baseband_iq;
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(bb, 1500.0, ohf_phy::DecodeMode::Wide));
        {
            let mut st = eng.core.state.lock().unwrap();
            assert_eq!(
                st.acm.current_gear().gear_id,
                GearId::G2,
                "failed control SACK (sack_reverse !ok) must not slam outbound DATA gear down"
            );
            assert_eq!(st.acm.consecutive_failures, 0);
            assert!(st.acm.snr_ewma_db.is_some());
            assert!(st.sack_upgrade_blocked_at.is_some());
            let retry = st.pending_control_tx.pop().expect("immediate robust SACK retry");
            assert_eq!(retry.gear_id, GearId::G1);
            st.peer_sack_hint = 3; // even with hint=3, upgrade block holds G1 until newer ok report
        }
        eng.core.send_sack(peer.clone(), 52, true, 0, &make_wide_rx(14.0, 0.95, 0.2), None, 1500.0, 0x3344, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G1,
            "sack_upgrade_blocked_at must keep SACK on G1 after a failed G2 SACK"
        );
        // Under severe multipath on a narrow survival burst while blocked, hint=3 must NOT upgrade N1 to G1!
        let mut rx_mp_narrow = make_wide_rx(14.0, 0.95, 3.5);
        rx_mp_narrow.header.as_mut().unwrap().narrow_mode = true;
        rx_mp_narrow.header.as_mut().unwrap().gear_id = GearId::N1;
        eng.core.send_sack(peer.clone(), 53, true, 0, &rx_mp_narrow, None, 1500.0, 0x3344, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::N1,
            "sack_upgrade_blocked + hint=3 must never upgrade multipath N1 SACK to wide G1"
        );
        // A newer successful outbound report clears the block and re-enables G2 SACK.
        clock.advance(Duration::from_secs(2));
        eng.core.state.lock().unwrap().outbound_report_at = Some(clock.now());
        eng.core.send_sack(peer, 54, true, 0, &make_wide_rx(14.0, 0.95, 0.2), None, 1500.0, 0x3344, None, 0, false, false);
        assert_eq!(
            eng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G2,
            "a newer successful outbound report must clear sack_upgrade_blocked_at and re-enable G2 SACK"
        );
    }

    #[test]
    fn connected_in_flight_waiting_for_peer_sack_does_not_trigger_busy_hold() {
        use crate::clock::SimClock;

        struct BurstRig {
            burst_active: AtomicBool,
        }
        impl L2RigBackend for BurstRig {
            fn transmit(&self, _bb: &[num_complex::Complex64], _usb: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_burst_active(&self) -> bool {
                self.burst_active.load(Ordering::Relaxed)
            }
            fn is_burst_active_near(&self, _carrier_hz: f64, _narrow: bool) -> bool {
                self.burst_active.load(Ordering::Relaxed)
            }
            fn is_rx_active(&self) -> bool {
                self.burst_active.load(Ordering::Relaxed)
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(BurstRig {
            burst_active: AtomicBool::new(true),
        });
        let eng = OpenHFLinkEngine::new_with_clock(
            EngineConfig::new("NT7S"),
            Arc::clone(&rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let peer = CallsignAddress::parse("K5PO").unwrap();
        let me = CallsignAddress::parse("NT7S").unwrap();

        // Already-transmitted in_flight DATA_BURST (attempts=1, waiting for K5PO's SACK) + more queued file data.
        let now = clock.now();
        {
            let mut st = eng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x7788;
            st.session_carrier_hz = 1500.0;
            let mut frm = L2Frame::new(FrameType::DataBurst, me, peer);
            frm.seq = 16718;
            frm.session_id = 0x7788;
            st.set_in_flight_locked(frm, GearId::G2, 0, Vec::new(), false, None);
            if let Some(inf) = st.in_flight.as_mut() {
                inf.attempts = 1;
                inf.last_tx_time = Some(now);
                inf.retry_timeout_sec = 6.0;
                inf.nack_ready = false;
            }
            st.get_or_create_stream_locked(2).tx_buf.extend_from_slice(b"next file burst");
        }

        // Peer's SACK is currently arriving (`burst_active == true`), but we are waiting for it, NOT trying to TX.
        eng.core.track_busy_hold(now + Duration::from_millis(500), true);
        assert!(
            eng.core.state.lock().unwrap().busy_hold_started.is_none(),
            "receiving peer SACK while in_flight is waiting must NOT log a bogus BUSY hold"
        );
        assert!(!eng.get_status().tx_waiting_busy);

        // Once the in_flight frame IS ready to retransmit (e.g. NACK received) while a burst is active,
        // it IS genuinely held by the incoming burst.
        {
            let mut st = eng.core.state.lock().unwrap();
            st.in_flight.as_mut().unwrap().nack_ready = true;
        }
        eng.core.track_busy_hold(now + Duration::from_millis(600), true);
        assert!(
            eng.core.state.lock().unwrap().busy_hold_started.is_some(),
            "ready-to-TX in_flight deferred by incoming session burst must record busy_hold"
        );
    }

    #[test]
    fn v07_wire_freeze_g1h_cap_narrow_short_sack_hysteresis_and_dgram_retry() {
        use crate::clock::SimClock;
        use crate::frames::{FLAG_EOT_ID, FLAG_WIDE_G1H};
        use num_complex::Complex64;
        use std::sync::Mutex;

        let make_rx = |gear: GearId, snr: f64, evm: f64, tau: f64| HarqRxResult {
            detected: true,
            header_ok: true,
            payload_ok: true,
            header: Some(BurstHeader {
                gear_id: gear,
                narrow_mode: gear.is_narrow(),
                n_payload_blocks: 4,
                payload_len: 32,
                callsign: "W1AW".to_owned(),
                seq_num: 1,
                version: 2,
                rv: 0,
                is_beacon: false,
                beacon: None,
            }),
            payload: Vec::new(),
            rv: 0,
            harq_combined: false,
            harq_rv_count: 1,
            next_rv_needed: 0,
            total_cfo_hz: 0.0,
            sro_ppm: 0.0,
            est_snr_db: snr,
            evm_db: evm,
            hum_freq_hz: 0.0,
            hum_gain_db: 0.0,
            delay_spread_ms: tau,
            doppler_coherence: 0.99,
            est_doppler_hz: 0.0,
            ch_h_profile_db: Vec::new(),
            est_noise_var: 0.0,
            blanked_fraction: 0.0,
            cw_notched_bins: 0,
            carrier_hz: USB_CARRIER_HZ as f64,
            sync: None,
            tracking: None,
            raw_decoded_bytes: Vec::new(),
            eq_symbols: Vec::new(),
            short_sack: None,
        };
        let wide_pkt = RxBurstPacket::from_baseband(vec![], USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide);

        // 1. Wide G1H capability negotiation, legacy downgrade, and implicit promotion.
        let (eng, _rig) = make_engine("NT7S", false);
        let peer = CallsignAddress::parse("W1AW").unwrap();
        let me = CallsignAddress::parse("NT7S").unwrap();

        eng.connect("W1AW", Some(GearId::G2), None).unwrap();
        let conn_flags = eng
            .core
            .state
            .lock()
            .unwrap()
            .in_flight
            .as_ref()
            .unwrap()
            .frame
            .flags;
        assert_ne!(conn_flags & FLAG_WIDE_G1H, 0, "CONNECT must advertise FLAG_WIDE_G1H");
        assert!(
            !eng.core.state.lock().unwrap().acm.extended_wide,
            "outbound CONNECT must stay on legacy 9-rung ladder until CONN_ACK confirms FLAG_WIDE_G1H"
        );

        // Legacy CONN_ACK (no FLAG_WIDE_G1H): peer_wide_g1h=false, rec_gear G1H downgrades to G1.
        let sid = eng.core.state.lock().unwrap().session_id;
        let conn_seq = eng.core.state.lock().unwrap().in_flight.as_ref().unwrap().seq;
        let mut legacy_ca = L2Frame::new(FrameType::ConnAck, peer.clone(), me.clone());
        legacy_ca.seq = 10;
        legacy_ca.session_id = sid;
        legacy_ca.flags = FLAG_EOT_ID | FLAG_WIDE_N1_BRIDGE;
        legacy_ca.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(conn_seq.into())),
            cbor_kv("snr", CborValue::Integer(4.into())),
            cbor_kv("evm", CborValue::Integer((-12).into())),
            cbor_kv("rec_gear", CborValue::Text("G1".into())),
            cbor_kv("comp", CborValue::Array(vec![CborValue::Text("zlib".into())])),
            cbor_kv("caps", CborValue::Array(vec![CborValue::Text("chat".into())])),
        ];
        eng.core.handle_conn_ack(&legacy_ca);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(!st.peer_wide_g1h);
            assert!(!st.acm.extended_wide);
            assert_eq!(st.rec_gear_for_peer_locked(GearId::G1H, false, false, false), GearId::G1);
            assert_eq!(
                st.acm.recommend_gear_for_channel(5.0, Some(-12.0), 0.2, 0.99),
                GearId::G1,
                "legacy wide peer must never be recommended G1H"
            );
        }

        // Implicit promotion: receiving a matching-session G1H DATA burst promotes peer_wide_g1h.
        let mut g1h_data = L2Frame::new(FrameType::Data, peer.clone(), me.clone());
        g1h_data.seq = 11;
        g1h_data.session_id = sid;
        g1h_data.stream_id = 1;
        g1h_data.payload = b"hello G1H".to_vec();
        eng.core
            .handle_data(&g1h_data, &make_rx(GearId::G1H, 5.0, -12.0, 0.2), &wide_pkt);
        {
            let st = eng.core.state.lock().unwrap();
            assert!(st.peer_wide_g1h, "receiving G1H DATA must implicitly enable peer_wide_g1h");
            assert!(st.acm.extended_wide);
            assert_eq!(st.rec_gear_for_peer_locked(GearId::G1H, false, false, true), GearId::G1H);
            assert_eq!(
                st.rec_gear_for_peer_locked(GearId::G1H, false, false, false),
                GearId::G1,
                "stateless DGRAM SACK (allow_wide_g1h=false) must downgrade G1H even when connected to a v0.7 peer"
            );
            assert_eq!(
                st.acm.recommend_gear_for_channel(5.0, Some(-12.0), 0.2, 0.99),
                GearId::G1H,
                "v0.7 peer at 5.0 dB SNR must select G1H in the G1..G2 gap"
            );
        }

        // 2. Narrow Short-SACK 2.0 dB hysteresis (drop < 6.5 dB -> Robust BPSK, require >= 8.5 dB to return Fast QPSK).
        let nhub = SimChannelHub::new();
        let nrig = nhub.attach("NT7S");
        nrig.set_cat_freq(Some(14_105_000.0), true);
        let mut ncfg = EngineConfig::new("NT7S");
        ncfg.narrow_only = true;
        ncfg.cw_id_enabled = false;
        let neng = OpenHFLinkEngine::new(ncfg, nrig, None, None).unwrap();
        {
            let mut st = neng.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(peer.clone());
            st.session_id = 0x5150;
            st.peer_narrow_v2 = true;
            st.acm.set_extended_narrow(true);
        }
        let send_and_pop_robust = |seq: u16, snr: f64| -> bool {
            let rx = make_rx(GearId::N1, snr, -snr - 2.0, 0.2);
            neng.core.send_sack(
                peer.clone(),
                seq,
                true,
                0,
                &rx,
                Some(true),
                1500.0,
                0x5150,
                Some(1),
                1,
                false,
                false,
            );
            let ctrl = neng
                .core
                .state
                .lock()
                .unwrap()
                .pending_control_tx
                .pop()
                .expect("Short-SACK queued");
            ctrl.short_sack.expect("must emit ShortSack").robust_bpsk
        };
        assert!(!send_and_pop_robust(1, 7.5), "7.5 dB from initial state uses Fast QPSK");
        assert!(send_and_pop_robust(2, 6.0), "< 6.5 dB drops to Robust BPSK");
        assert!(
            send_and_pop_robust(3, 7.5),
            "7.5 dB after Robust BPSK must HOLD Robust BPSK (< 8.5 dB hysteresis)"
        );
        assert!(
            !send_and_pop_robust(4, 8.6),
            ">= 8.5 dB upgrades back to Fast QPSK"
        );

        // 3. Automatic 2-turn ACKed DGRAM Chase rv=3 retry, bit-exact L2 bytes, timeout, duplicate force_robust re-SACK & dedup cap.
        struct RecordRig {
            tx_bb: Mutex<Vec<Vec<Complex64>>>,
        }
        impl L2RigBackend for RecordRig {
            fn transmit(&self, baseband_iq: &[Complex64], _usb_audio: &[f64]) {
                self.tx_bb.lock().unwrap().push(baseband_iq.to_vec());
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn is_tx_active(&self) -> bool {
                false
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_115_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }
        let clock = Arc::new(SimClock::new());
        let tx_rig = Arc::new(RecordRig {
            tx_bb: Mutex::new(Vec::new()),
        });
        let ack_events: Arc<Mutex<Vec<DgramAckInfo>>> = Arc::new(Mutex::new(Vec::new()));
        let ack_cb_buf = Arc::clone(&ack_events);
        let mut dcfg = EngineConfig::new("NT7S");
        dcfg.ignore_busy = true;
        dcfg.cw_id_enabled = false;
        let deng = OpenHFLinkEngine::new_with_clock(
            dcfg,
            Arc::clone(&tx_rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        deng.set_callbacks(EngineCallbacks {
            on_dgram_ack: Some(Arc::new(move |ev| {
                ack_cb_buf.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });

        let seq_a = deng
            .send_datagram_with_retry(
                "W1AW",
                b"POTA K-1234 599",
                Some(GearId::G1),
                10,
                Some(500),
                0,
                true,
                None,
                0.0,
                1,
                Some(3.0),
            )
            .unwrap();
        assert_eq!(seq_a, 500);
        // Tick 1 transmits initial rv=0 burst.
        deng.core.run_tick(Duration::from_millis(0));
        assert_eq!(tx_rig.tx_bb.lock().unwrap().len(), 1);

        // Advance clock past 3.0 s with no SACK -> tick queues and sends rv=3 with BIT-IDENTICAL L2 wire bytes.
        clock.advance(Duration::from_millis(3100));
        deng.core.run_tick(Duration::from_millis(0));
        assert_eq!(tx_rig.tx_bb.lock().unwrap().len(), 2, "must auto-transmit rv=3 Chase retry");
        {
            let log = tx_rig.tx_bb.lock().unwrap();
            let mut d0 = HarqPhyModem::default();
            let mut d1 = HarqPhyModem::default();
            let r0 = d0.decode_harq_baseband(&log[0], ohf_phy::DecodeMode::Wide, 250.0, None, 3, 1500.0);
            let r1 = d1.decode_harq_baseband(&log[1], ohf_phy::DecodeMode::Wide, 250.0, None, 3, 1500.0);
            assert!(r0.payload_ok && r1.payload_ok);
            assert_eq!(r0.header.as_ref().unwrap().rv, 0);
            assert_eq!(r1.header.as_ref().unwrap().rv, 3, "retry must use L1 Chase rv=3");
            assert_eq!(r1.header.as_ref().unwrap().seq_num, 500);
            assert_eq!(
                r0.payload, r1.payload,
                "Chase retry L2 wire bytes MUST be bit-identical to attempt 1"
            );
        }

        // Advance clock past second 3.0 s timeout -> emits timeout on_dgram_ack(ok=false) and clears state.
        clock.advance(Duration::from_millis(3100));
        deng.core.run_tick(Duration::from_millis(0));
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].ack_seq, 500);
            assert!(!evs[0].ok, "exhausted retries must report ok=false timeout");
        }
        assert!(deng.core.state.lock().unwrap().pending_ack_dgrams.is_empty());

        // Receiver duplicate ACK_REQ DGRAM: suppresses second delivery, re-SACKs with force_robust=true,
        // and enforces <= 256 cap on rx_dgram_dedup.
        let delivered = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let del_cb = Arc::clone(&delivered);
        let (reng, _rrig) = make_engine("W1AW", false);
        reng.set_callbacks(EngineCallbacks {
            on_dgram_rx: Some(Arc::new(move |_src, _sid, data, _snr| {
                del_cb.lock().unwrap().push(data);
            })),
            ..Default::default()
        });
        let phy = HarqPhyModem::default();
        let mut dg = L2Frame::new(FrameType::Dgram, me.clone(), peer.clone());
        dg.seq = 777;
        dg.stream_id = 10;
        dg.flags = FrameFlags {
            ack_req: true,
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        dg.payload = b"DUP TEST".to_vec();
        let dg_wire = pack_l2_frame(&dg).unwrap();
        let tx_dg0 = phy
            .encode_harq_burst(&dg_wire, GearId::G2, "NT7S", 777, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        let tx_dg3 = phy
            .encode_harq_burst(&dg_wire, GearId::G2, "NT7S", 777, 3, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_dg0.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        let first_sack = reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(first_sack.gear_id, GearId::G2, "first clean DGRAM ACK uses fast G2 SACK");
        // Duplicate Chase rv=3 arrival: must NOT re-deliver payload AND must step SACK down via force_robust=true.
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_dg3.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        let dup_sack = reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap();
        assert_eq!(
            dup_sack.gear_id,
            GearId::G1,
            "duplicate ACK_REQ DGRAM must step down re-SACK to robust G1"
        );
        assert_eq!(delivered.lock().unwrap().len(), 1, "duplicate DGRAM must be deduplicated");

        // Flood 300 distinct DGRAM dedup keys -> rx_dgram_dedup stays <= 256.
        {
            let now_d = reng.core.clock.now();
            let mut st = reng.core.state.lock().unwrap();
            for s in 0..300u16 {
                st.rx_dgram_dedup.insert(("NT7S".to_owned(), s), now_d + Duration::from_millis(s as u64));
            }
        }
        // Trigger one more real DGRAM arrival to invoke bounded eviction.
        dg.seq = 999;
        dg.flags = 0;
        let dg_wire2 = pack_l2_frame(&dg).unwrap();
        let tx_dg_cap = phy
            .encode_harq_burst(&dg_wire2, GearId::G2, "NT7S", 999, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_dg_cap.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        let dedup_len = reng.core.state.lock().unwrap().rx_dgram_dedup.len();
        assert!(dedup_len <= 256, "rx_dgram_dedup must stay capped at <= 256, got {dedup_len}");

        // 4. Review P1 regressions:
        // P1 #3: Idle duplicate narrow FLAG_ACK_REQ DGRAM steps down N1 -> G0 without poisoning session state.
        let mut ndg = L2Frame::new(FrameType::Dgram, me.clone(), peer.clone());
        ndg.seq = 888;
        ndg.stream_id = 10;
        ndg.flags = FrameFlags {
            ack_req: true,
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        ndg.payload = b"POTA 599".to_vec();
        let ndg_wire = pack_l2_frame(&ndg).unwrap();
        let ntx0 = phy
            .encode_harq_burst(&ndg_wire, GearId::N1, "NT7S", 888, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        let ntx3 = phy
            .encode_harq_burst(&ndg_wire, GearId::N1, "NT7S", 888, 3, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            ntx0.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Narrow,
        ));
        assert_eq!(
            reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::N1,
            "first clean narrow DGRAM ACK uses N1"
        );
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            ntx3.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Narrow,
        ));
        assert_eq!(
            reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G0,
            "duplicate narrow DGRAM when idle must step down directly N1 -> G0 (P1 #3)"
        );
        assert!(
            reng.core.state.lock().unwrap().sack_upgrade_blocked_at.is_none(),
            "connectionless DGRAM duplicate must never poison session sack_upgrade_blocked_at"
        );

        // P1 #4: clear_tx_queue / cancel_pending_tx clears armed pending_ack_dgrams.
        let seq_b = deng
            .send_datagram_with_retry(
                "W1AW",
                b"CANCEL TEST",
                Some(GearId::G1),
                10,
                Some(600),
                0,
                true,
                None,
                0.0,
                2,
                Some(3.0),
            )
            .unwrap();
        assert_eq!(seq_b, 600);
        deng.core.run_tick(Duration::from_millis(0));
        assert!(deng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&600));
        assert_eq!(deng.cancel_pending_tx(Some(600), Some("DGRAM")), 1);
        assert!(deng.core.state.lock().unwrap().pending_ack_dgrams.is_empty());

        // P1 #5: AcmController::set_extended_wide preserves configured_max_gear = G1H across false -> true.
        let mut g1h_acm = AcmController::new(GearId::G1, GearId::G0, GearId::G1H, true, false, 0.35);
        g1h_acm.set_extended_wide(false);
        assert_eq!(g1h_acm.ladder()[g1h_acm.max_idx].gear_id, GearId::G1);
        g1h_acm.set_extended_wide(true);
        assert_eq!(
            g1h_acm.ladder()[g1h_acm.max_idx].gear_id,
            GearId::G1H,
            "set_extended_wide(true) must restore configured_max_gear = G1H (P1 #5)"
        );

        // P1 #6: Narrow Short-SACK hysteresis holds Robust BPSK at 7.5 dB right after Legacy G0 step-down.
        {
            let mut st = neng.core.state.lock().unwrap();
            if let Some(ls) = st.last_sent_sack.as_mut() {
                ls.short_sack_robust = None;
                ls.gear_id = GearId::G0;
                ls.short_sack_stepped_down = false;
            }
        }
        assert!(
            send_and_pop_robust(5, 7.5),
            "7.5 dB immediately after Legacy G0 must hold Robust BPSK (< 8.5 dB hysteresis, P1 #6)"
        );
        assert!(
            !send_and_pop_robust(6, 8.6),
            ">= 8.5 dB after Legacy G0 upgrades back to Fast QPSK"
        );
    }

    #[test]
    fn grok_pr156_review_regressions() {
        use crate::SimClock;
        use num_complex::Complex64;
        use std::sync::atomic::AtomicU64;

        // 1. Default dgram_dedup_ttl_sec matches OHF-003 (300 s).
        assert_eq!(EngineConfig::new("NT7S").dgram_dedup_ttl_sec, 300.0);

        struct QsyRecordRig {
            tx_bb: Mutex<Vec<Vec<Complex64>>>,
            dial_hz_bits: AtomicU64,
        }
        impl QsyRecordRig {
            fn new(freq_hz: f64) -> Self {
                Self {
                    tx_bb: Mutex::new(Vec::new()),
                    dial_hz_bits: AtomicU64::new(freq_hz.to_bits()),
                }
            }
        }
        impl L2RigBackend for QsyRecordRig {
            fn transmit(&self, baseband_iq: &[Complex64], _usb_audio: &[f64]) {
                self.tx_bb.lock().unwrap().push(baseband_iq.to_vec());
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn is_tx_active(&self) -> bool {
                false
            }
            fn get_dial_freq_hz(&self) -> Option<f64> {
                Some(f64::from_bits(self.dial_hz_bits.load(Ordering::SeqCst)))
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                self.get_dial_freq_hz()
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
            fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
                self.dial_hz_bits.store(freq_hz.to_bits(), Ordering::SeqCst);
                (true, "cat".to_owned())
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(QsyRecordRig::new(14_115_000.0));
        let ack_events: Arc<Mutex<Vec<DgramAckInfo>>> = Arc::new(Mutex::new(Vec::new()));
        let ack_cb = Arc::clone(&ack_events);
        let mut cfg = EngineConfig::new("NT7S");
        cfg.ignore_busy = true;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            Arc::clone(&rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        eng.set_callbacks(EngineCallbacks {
            on_dgram_ack: Some(Arc::new(move |ev| {
                ack_cb.lock().unwrap().push(ev);
            })),
            ..Default::default()
        });

        // 2. Reject explicit G1H on connectionless DGRAMs (OHF-001 Section 2).
        let g1h_err = eng.send_datagram_with_retry(
            "W1AW",
            b"NO G1H DGRAM",
            Some(GearId::G1H),
            10,
            Some(101),
            0,
            false,
            None,
            0.0,
            0,
            None,
        );
        assert!(
            matches!(g1h_err, Err(EngineError::InvalidArgument(_))),
            "connectionless DGRAM must refuse G1H, got {g1h_err:?}"
        );

        // 3. Auto-retry DGRAM clamps initial rv to 0 even when caller passes rv=1, and 200 Hz QSY
        //    immediately clears armed pending_ack_dgrams + emits on_dgram_ack(ok=false).
        eng.send_datagram_with_retry(
            "W1AW",
            b"QSY CANCEL",
            Some(GearId::G1),
            10,
            Some(200),
            1, // must be clamped to RV0 because max_retries=1
            true,
            None,
            0.0,
            1,
            Some(5.0),
        )
        .unwrap();
        eng.core.run_tick(Duration::from_millis(0));
        {
            let log = rig.tx_bb.lock().unwrap();
            assert_eq!(log.len(), 1);
            let mut dec = HarqPhyModem::default();
            let r = dec.decode_harq_baseband(&log[0], ohf_phy::DecodeMode::Wide, 250.0, None, 3, 1500.0);
            assert!(r.payload_ok);
            assert_eq!(
                r.header.as_ref().unwrap().rv,
                0,
                "auto-retry DGRAM must clamp Attempt 1 to RV0"
            );
        }
        assert!(eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&200));
        // QSY by 200 Hz (>= 100 Hz) must immediately clear pending_ack_dgrams and emit ok=false.
        let (qsy_ok, _, _) = eng.set_dial_freq_hz(14_115_200.0);
        assert!(qsy_ok);
        assert!(
            !eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&200),
            "200 Hz QSY must immediately clear armed pending_ack_dgrams"
        );
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].ack_seq, 200);
            assert!(!evs[0].ok);
        }
        ack_events.lock().unwrap().clear();

        // 4. Narrow/wide mode toggle immediately clears armed pending_ack_dgrams + emits ok=false.
        eng.send_datagram_with_retry(
            "W1AW",
            b"MODE CANCEL",
            Some(GearId::G1),
            10,
            Some(201),
            0,
            true,
            None,
            0.0,
            1,
            Some(5.0),
        )
        .unwrap();
        eng.core.run_tick(Duration::from_millis(0));
        assert!(eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&201));
        assert!(eng.set_narrow_only(true));
        assert!(!eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&201));
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].ack_seq, 201);
            assert!(!evs[0].ok);
        }
        ack_events.lock().unwrap().clear();
        assert!(eng.set_narrow_only(false));

        // 5. Third-party session_id==0 SACK from K1ABC must NOT complete unicast DGRAM sent to W1AW;
        //    SACK from W1AW MUST complete it.
        eng.send_datagram_with_retry(
            "W1AW",
            b"SRC CHECK",
            Some(GearId::G1),
            10,
            Some(202),
            0,
            true,
            None,
            0.0,
            1,
            Some(5.0),
        )
        .unwrap();
        eng.core.run_tick(Duration::from_millis(0));
        assert!(eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&202));
        let phy = HarqPhyModem::default();
        let make_dgram_sack = |sender: &str, ack_seq: u16| -> RxBurstPacket {
            let mut s = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse(sender).unwrap(),
                CallsignAddress::parse("NT7S").unwrap(),
            );
            s.seq = 1;
            s.session_id = 0;
            s.meta = vec![
                cbor_kv("ack_seq", CborValue::Integer(ack_seq.into())),
                cbor_kv("ok", CborValue::Bool(true)),
                cbor_kv("sub_count", CborValue::Integer(1.into())),
                cbor_kv("ack_bitmap", CborValue::Integer(1.into())),
                cbor_kv("next_rv", CborValue::Integer(0.into())),
                cbor_kv("rec_gear", CborValue::Text("G1".into())),
            ];
            let wire = pack_l2_frame(&s).unwrap();
            let tx = phy
                .encode_harq_burst(&wire, GearId::G1, sender, 1, 0, USB_CARRIER_HZ as f64, -1.5)
                .unwrap();
            RxBurstPacket::from_baseband(tx.baseband_iq, USB_CARRIER_HZ as f64, ohf_phy::DecodeMode::Wide)
        };
        eng.core.handle_rx_packet(make_dgram_sack("K1ABC", 202));
        assert!(
            eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&202),
            "third-party SACK from K1ABC must not clear W1AW pending_ack_dgrams"
        );
        assert!(ack_events.lock().unwrap().is_empty());
        eng.core.handle_rx_packet(make_dgram_sack("W1AW", 202));
        assert!(!eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&202));
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].src, "W1AW");
            assert_eq!(evs[0].ack_seq, 202);
            assert!(evs[0].ok);
        }
        ack_events.lock().unwrap().clear();
        // MYCALL SSID alias compatibility: DGRAM to K5CG-10 accepts SACK from base call K5CG.
        eng.send_datagram_with_retry(
            "K5CG-10",
            b"PING ALIAS",
            Some(GearId::G1),
            10,
            Some(203),
            0,
            true,
            None,
            0.0,
            1,
            Some(5.0),
        )
        .unwrap();
        eng.core.run_tick(Duration::from_millis(0));
        eng.core.handle_rx_packet(make_dgram_sack("K5CG", 203));
        assert!(!eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&203));
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1);
            assert_eq!(evs[0].src, "K5CG");
            assert_eq!(evs[0].ack_seq, 203);
            assert!(evs[0].ok);
        }
        ack_events.lock().unwrap().clear();

        // 6. 16-entry pending_ack_dgrams cap eviction emits on_dgram_ack(ok=false) for oldest entry.
        for i in 0..17u16 {
            let seq = 300 + i;
            eng.send_datagram_with_retry(
                "W1AW",
                b"CAP",
                Some(GearId::G1),
                10,
                Some(seq),
                0,
                true,
                None,
                0.0,
                1,
                Some(30.0),
            )
            .unwrap();
            clock.advance(Duration::from_millis(10));
            eng.core.run_tick(Duration::from_millis(0));
        }
        assert_eq!(eng.core.state.lock().unwrap().pending_ack_dgrams.len(), 16);
        assert!(!eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&300));
        {
            let evs = ack_events.lock().unwrap();
            assert_eq!(evs.len(), 1, "17th armed DGRAM must emit ok=false eviction for oldest");
            assert_eq!(evs[0].ack_seq, 300);
            assert!(!evs[0].ok);
        }

        // 7. Wide duplicate FLAG_ACK_REQ DGRAM steps down to G1 even when control_gear == G2.
        let (reng, _rrig) = make_engine("W1AW", false);
        reng.core.state.lock().unwrap().control_gear = GearId::G2;
        let mut dg = L2Frame::new(
            FrameType::Dgram,
            CallsignAddress::parse("NT7S").unwrap(),
            CallsignAddress::parse("W1AW").unwrap(),
        );
        dg.seq = 404;
        dg.stream_id = 10;
        dg.flags = FrameFlags {
            ack_req: true,
            eot_id: true,
            ..Default::default()
        }
        .to_u8();
        dg.payload = b"CTRL G2 STEPDOWN".to_vec();
        let dg_wire = pack_l2_frame(&dg).unwrap();
        let tx0 = phy
            .encode_harq_burst(&dg_wire, GearId::G2, "NT7S", 404, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        let tx3 = phy
            .encode_harq_burst(&dg_wire, GearId::G2, "NT7S", 404, 3, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx0.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(
            reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G2
        );
        reng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx3.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        assert_eq!(
            reng.core.state.lock().unwrap().pending_control_tx.pop().unwrap().gear_id,
            GearId::G1,
            "duplicate wide DGRAM must step down re-SACK to G1 even when control_gear == G2"
        );
    }

    #[test]
    fn graceful_disconnect_flushes_small_stream_tx_including_harq_retry_issue_154() {
        // Reproduces Issue #154 (HB9AUR <-> HB9AK Winlink FQ\r + immediate DISCONNECT):
        // Calling disconnect() while a small closing message ("FQ\r") is unacked in-flight must
        // finish delivering & ACKing "FQ\r" (even across a first-burst CRC fail + HARQ RV1 retry)
        // before transmitting DISCONNECT, so both ends finish cleanly in IDLE.
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig_a = hub.attach("HB9AUR");
        let rig_b = hub.attach("HB9AK");

        let mut cfg_a = EngineConfig::new("HB9AUR");
        cfg_a.ack_timeout_sec = 2.0;
        cfg_a.cw_id_enabled = false;
        let mut cfg_b = EngineConfig::new("HB9AK");
        cfg_b.ack_timeout_sec = 2.0;
        cfg_b.cw_id_enabled = false;

        let eng_a = OpenHFLinkEngine::new_with_clock(cfg_a, rig_a, None, None, clock.clone()).unwrap();
        let eng_b = OpenHFLinkEngine::new_with_clock(cfg_b, rig_b, None, None, clock.clone()).unwrap();

        let rx_b = Arc::new(Mutex::new(Vec::<u8>::new()));
        let rx_b_cb = Arc::clone(&rx_b);
        eng_b.update_callbacks(|cbs| {
            cbs.on_stream_data = Some(Arc::new(move |_sid, _off, data, _fin| {
                rx_b_cb.lock().unwrap().extend_from_slice(&data);
            }));
        });

        // Establish Connected session at sid=0x1540.
        for (e, peer) in [(&eng_a, "HB9AK"), (&eng_b, "HB9AUR")] {
            let mut st = e.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse(peer).unwrap());
            st.session_id = 0x1540;
            st.control_gear = GearId::G1;
            st.acm.reset_to(GearId::G3);
        }

        // HB9AUR sends Winlink "FQ\r" and transmits RV0.
        eng_a.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng_a.core.run_tick(Duration::ZERO); // transmits DATA seq=S rv=0
        let fq_seq = eng_a.core.state.lock().unwrap().in_flight.as_ref().unwrap().seq;

        // Winlink Express immediately sends DISCONNECT before HB9AK has decoded/SACKed FQ\r!
        eng_a.disconnect();
        assert_eq!(
            eng_a.link_state(),
            LinkState::Connected,
            "disconnect() with small unacked FQ\\r must flush first instead of dropping in_flight"
        );
        assert!(
            eng_a.core.state.lock().unwrap().in_flight.is_some(),
            "in_flight FQ\\r must remain active while flushing"
        );
        assert!(
            eng_a.core.state.lock().unwrap().pending_graceful_disconnect.is_some(),
            "pending_graceful_disconnect must be armed"
        );

        // Simulate HB9AK failing CRC on RV0 (HDR_ONLY -> NACK next_rv=1) by injecting a NACK SACK
        // back to HB9AUR (and dropping the RV0 packet from HB9AK's queue after priming HARQ, or
        // simply letting HB9AK receive RV0, failing it via NACK, and then receiving RV1).
        let _rv0_pkt = eng_b.core.backend.receive(Duration::ZERO).expect("HB9AK received RV0");
        let nack = {
            let mut f = L2Frame::new(
                FrameType::Sack,
                CallsignAddress::parse("HB9AK").unwrap(),
                CallsignAddress::parse("HB9AUR").unwrap(),
            );
            f.seq = 100;
            f.session_id = 0x1540;
            f.meta = vec![
                cbor_kv("ack_seq", CborValue::Integer((fq_seq as i64).into())),
                cbor_kv("ok", CborValue::Bool(false)),
                cbor_kv("next_rv", CborValue::Integer(1.into())),
                cbor_kv("snr", CborValue::Float(10.3)),
                cbor_kv("evm", CborValue::Float(-6.9)),
                cbor_kv("rec_gear", CborValue::Text("G3".into())),
            ];
            f
        };
        let phy = HarqPhyModem::default();
        let nack_tx = phy
            .encode_harq_burst(&pack_l2_frame(&nack).unwrap(), GearId::G1, "HB9AK", 100, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        eng_a.core.handle_rx_packet(RxBurstPacket::from_baseband(
            nack_tx.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        // Duplicate disconnect() while flushing must stay a no-op and preserve in_flight.
        eng_a.disconnect();
        assert_eq!(eng_a.link_state(), LinkState::Connected);

        // Next tick: HB9AUR transmits RV1 of FQ\r (still NOT DISCONNECT!).
        eng_a.core.run_tick(Duration::ZERO);
        assert_eq!(eng_a.link_state(), LinkState::Connected);
        assert_eq!(
            eng_a.core.state.lock().unwrap().in_flight.as_ref().unwrap().rv,
            1
        );

        // Now deliver RV0 + RV1 to HB9AK so HB9AK decodes FQ\r and transmits positive SACK.
        eng_b.core.handle_rx_packet(_rv0_pkt); // delivers FQ\r cleanly and queues positive SACK
        eng_b.core.run_tick(Duration::ZERO); // consumes RV1 (duplicate) + transmits positive SACK
        assert_eq!(
            rx_b.lock().unwrap().as_slice(),
            b"FQ\r",
            "HB9AK must receive FQ\\r before DISCONNECT"
        );

        // HB9AUR receives positive SACK -> flush completes -> queues & transmits DISCONNECT!
        eng_a.core.run_tick(Duration::ZERO);
        assert_eq!(
            eng_a.link_state(),
            LinkState::Idle,
            "HB9AUR must transition to IDLE once FQ\\r is ACKed and DISCONNECT is transmitted"
        );

        // HB9AK receives DISCONNECT cleanly (no collision!) and transitions to IDLE.
        eng_b.core.run_tick(Duration::ZERO);
        if eng_b.link_state() == LinkState::Disconnecting {
            eng_b.core.run_tick(Duration::ZERO); // EOT ID if owed
        }
        assert_eq!(
            eng_b.link_state(),
            LinkState::Idle,
            "HB9AK gateway must disconnect cleanly to IDLE after receiving DISCONNECT"
        );
    }

    #[test]
    fn graceful_disconnect_timeout_bulk_bypass_abort_and_stale_sack_issue_154() {
        let clock = Arc::new(crate::clock::SimClock::new());
        let hub = SimChannelHub::new();
        let rig = hub.attach("HB9AUR");
        let mut cfg = EngineConfig::new("HB9AUR");
        cfg.ack_timeout_sec = 1.0; // flush_sec = clamp(3.0, 2.0, 15.0) = 3.0s
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(cfg, rig, None, None, clock.clone()).unwrap();

        let arm_connected = |e: &OpenHFLinkEngine, sid: u16| {
            let mut st = e.core.state.lock().unwrap();
            st.link_state = LinkState::Connected;
            st.peer_addr = Some(CallsignAddress::parse("HB9AK").unwrap());
            st.session_id = sid;
            st.control_gear = GearId::G1;
            st.in_flight = None;
            st.pending_graceful_disconnect = None;
            st.streams.clear();
        };

        // 1. Dead peer: flush deadline expires -> DISCONNECT transmits and returns to IDLE.
        arm_connected(&eng, 0x1541);
        eng.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Connected);
        clock.advance(Duration::from_secs_f64(3.5));
        eng.core.run_tick(Duration::ZERO); // flush times out -> queues & sends DISCONNECT -> IDLE
        assert_eq!(eng.link_state(), LinkState::Idle);

        // 2. Large bulk transfer (> GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES): immediate teardown.
        arm_connected(&eng, 0x1542);
        let bulk = vec![0x42u8; (GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES as usize) + 512];
        eng.send_stream_data(2, &bulk, false, None, Some(false)).unwrap();
        eng.disconnect();
        assert_eq!(
            eng.link_state(),
            LinkState::Disconnecting,
            "disconnect() during a large bulk transfer must tear down immediately without 15s flush"
        );
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);

        // 3. abort() while graceful flush is pending drops immediately to IDLE.
        arm_connected(&eng, 0x1543);
        eng.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Connected);
        eng.abort();
        assert_eq!(eng.link_state(), LinkState::Idle);
        assert!(eng.core.state.lock().unwrap().pending_graceful_disconnect.is_none());

        // 4. Stale SACK from recently disconnected session while IDLE re-sends DISCONNECT
        //    preserving the multi-SSID destination callsign (`MYCALL HB9AUR HB9AUR-10`, #154).
        arm_connected(&eng, 0x1544);
        eng.set_registered_callsigns(&["HB9AUR", "HB9AUR-10"]);
        eng.disconnect(); // idle of data -> immediate DISCONNECT
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
        let tx_before = eng.get_status().frames_tx;
        let mut stale_sack = L2Frame::new(
            FrameType::Sack,
            CallsignAddress::parse("HB9AK").unwrap(),
            CallsignAddress::parse("HB9AUR-10").unwrap(),
        );
        stale_sack.seq = 200;
        stale_sack.session_id = 0x1544;
        stale_sack.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(55.into())),
            cbor_kv("ok", CborValue::Bool(false)),
            cbor_kv("next_rv", CborValue::Integer(1.into())),
            cbor_kv("rec_gear", CborValue::Text("G1".into())),
        ];
        let phy = HarqPhyModem::default();
        let tx_s = phy
            .encode_harq_burst(&pack_l2_frame(&stale_sack).unwrap(), GearId::G1, "HB9AK", 200, 0, USB_CARRIER_HZ as f64, -1.5)
            .unwrap();
        eng.core.handle_rx_packet(RxBurstPacket::from_baseband(
            tx_s.baseband_iq,
            USB_CARRIER_HZ as f64,
            ohf_phy::DecodeMode::Wide,
        ));
        {
            let st = eng.core.state.lock().unwrap();
            let disc = st
                .pending_control_tx
                .iter()
                .find(|c| c.frame.ftype == FrameType::Disconnect && c.frame.session_id == 0x1544)
                .expect("stale SACK from recently disconnected peer must queue a DISCONNECT re-reply");
            assert_eq!(
                disc.frame.src.format_call(),
                "HB9AUR-10",
                "stale DISCONNECT re-reply must preserve the session alias SSID"
            );
        }
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.get_status().frames_tx, tx_before + 1);

        // 5. TX Hold and post-disconnect bulk writes must never stall graceful disconnect for 15s,
        //    and is_disconnecting() must report true while flushing so Winlink hangup won't abort.
        arm_connected(&eng, 0x1545);
        eng.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng.disconnect();
        assert!(eng.is_disconnecting(), "is_disconnecting() must be true while flushing FQ\\r");
        // Post-disconnect bulk write cancels flush immediately on next tick.
        eng.send_stream_data(2, &bulk, false, None, Some(false)).unwrap();
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);

        // TX Hold already active when disconnect() is called -> immediate Disconnecting (no 15s wait).
        arm_connected(&eng, 0x1546);
        eng.set_tx_hold(true);
        eng.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.set_tx_hold(false);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);

        // TX Hold toggled ON after graceful flush armed -> moves to Disconnecting on next tick.
        arm_connected(&eng, 0x1547);
        eng.send_stream_data(StreamId::Winlink as u8, b"FQ\r", false, None, Some(false)).unwrap();
        eng.disconnect();
        assert_eq!(eng.link_state(), LinkState::Connected);
        eng.set_tx_hold(true);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Disconnecting);
        eng.set_tx_hold(false);
        eng.core.run_tick(Duration::ZERO);
        assert_eq!(eng.link_state(), LinkState::Idle);
    }

    #[test]
    fn check_ohfd_tx_allowed_permits_tx_when_channel_is_busy_and_still_enforces_safety_guards() {
        use crate::clock::SimClock;
        use num_complex::Complex64;

        struct AlwaysBusyRig {
            tx_active: AtomicBool,
        }
        impl L2RigBackend for AlwaysBusyRig {
            fn transmit(&self, _baseband_iq: &[Complex64], _usb_audio: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_channel_busy(&self) -> bool {
                true
            }
            fn is_tx_active(&self) -> bool {
                self.tx_active.load(Ordering::Relaxed)
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_085_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let rig = Arc::new(AlwaysBusyRig {
            tx_active: AtomicBool::new(false),
        });
        let mut cfg = EngineConfig::new("NT7S");
        cfg.ignore_busy = false;
        cfg.cw_id_enabled = false;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            Arc::clone(&rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .expect("engine");

        // Passband BUSY (e.g. OHF500 QSO at 600 Hz or another OHFD beacon at 2540 Hz) must NOT
        // lock out OHFD_TX at 2600 Hz.
        assert!(
            eng.check_ohfd_tx_allowed(2600.0).is_ok(),
            "OHFD_TX must be allowed even while passband is_channel_busy() is true"
        );

        // Genuine safety guards must still refuse OHFD_TX.
        eng.set_tx_hold(true);
        assert!(eng.check_ohfd_tx_allowed(2600.0).is_err());
        eng.set_tx_hold(false);

        rig.tx_active.store(true, Ordering::Relaxed);
        assert!(eng.check_ohfd_tx_allowed(2600.0).is_err());
        rig.tx_active.store(false, Ordering::Relaxed);

        assert!(eng.check_ohfd_tx_allowed(2600.0).is_ok());
    }

    #[test]
    fn two_station_narrow_pota_2turn_quick_ack_with_rv3_rescue_and_cbor_qso() {
        use crate::clock::SimClock;
        use crate::qso::{pack_qso_cbor, unpack_qso_cbor, QsoMessage};
        use num_complex::Complex64;

        struct CaptureRig {
            tx_bursts: Mutex<Vec<Vec<Complex64>>>,
        }
        impl CaptureRig {
            fn new() -> Self {
                Self {
                    tx_bursts: Mutex::new(Vec::new()),
                }
            }
            fn pop_all(&self) -> Vec<Vec<Complex64>> {
                std::mem::take(&mut *self.tx_bursts.lock().unwrap())
            }
        }
        impl L2RigBackend for CaptureRig {
            fn transmit(&self, baseband_iq: &[Complex64], _usb_audio: &[f64]) {
                self.tx_bursts.lock().unwrap().push(baseband_iq.to_vec());
            }
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn is_tx_active(&self) -> bool {
                false
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_145_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let act_rig = Arc::new(CaptureRig::new());
        let hunt_rig = Arc::new(CaptureRig::new());
        let mut act_cfg = EngineConfig::new("NT7S");
        act_cfg.narrow_only = true;
        act_cfg.monitor_dgrams = true;
        act_cfg.ignore_busy = true;
        act_cfg.cw_id_enabled = false;
        let mut hunt_cfg = EngineConfig::new("W7HUNT");
        hunt_cfg.narrow_only = true;
        hunt_cfg.monitor_dgrams = true;
        hunt_cfg.ignore_busy = true;
        hunt_cfg.cw_id_enabled = false;

        let act = OpenHFLinkEngine::new_with_clock(
            act_cfg,
            Arc::clone(&act_rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let hunt = OpenHFLinkEngine::new_with_clock(
            hunt_cfg,
            Arc::clone(&hunt_rig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();

        let act_rx = Arc::new(Mutex::new(Vec::<(String, Vec<u8>, f64)>::new()));
        let act_rx_c = Arc::clone(&act_rx);
        let act_acks = Arc::new(Mutex::new(Vec::<DgramAckInfo>::new()));
        let act_acks_c = Arc::clone(&act_acks);
        act.update_callbacks(|cbs| {
            cbs.on_dgram_rx_meta = Some(Arc::new(move |m| {
                act_rx_c.lock().unwrap().push((m.src, m.payload, m.carrier_hz));
            }));
            cbs.on_dgram_ack = Some(Arc::new(move |a| {
                act_acks_c.lock().unwrap().push(a);
            }));
        });

        let hunt_rx = Arc::new(Mutex::new(Vec::<(String, Vec<u8>, f64)>::new()));
        let hunt_rx_c = Arc::clone(&hunt_rx);
        let hunt_acks = Arc::new(Mutex::new(Vec::<DgramAckInfo>::new()));
        let hunt_acks_c = Arc::clone(&hunt_acks);
        hunt.update_callbacks(|cbs| {
            cbs.on_dgram_rx_meta = Some(Arc::new(move |m| {
                hunt_rx_c.lock().unwrap().push((m.src, m.payload, m.carrier_hz));
            }));
            cbs.on_dgram_ack = Some(Arc::new(move |a| {
                hunt_acks_c.lock().unwrap().push(a);
            }));
        });

        // Turn 1: Hunter sends CBOR QsoMessage on S2 (1150 Hz) at N0 with ack_req=true, max_retries=2.
        // Verify default_retry_sec for N0 is 12.5 s (headroom over 7.94 s G0 SACK).
        let t1_msg = QsoMessage {
            stage: "EXCH".into(),
            exchange: "CN85".into(),
            tu_call: String::new(),
            reference: "US-5678".into(),
            snr_db: Some(2),
            rec_gear: "N0".into(),
            note: String::new(),
        };
        let t1_wire = pack_qso_cbor(&t1_msg).unwrap();
        let t1_seq = hunt
            .send_datagram_with_retry(
                "NT7S",
                &t1_wire,
                Some(GearId::N0),
                StreamId::Qso as u8,
                None,
                0,
                true,
                Some(1150.0),
                0.0,
                2,
                None,
            )
            .expect("queue Hunter Turn 1");
        assert!(
            (hunt.core.state.lock().unwrap().pending_dgrams_tx[0].retry_timeout_sec - 12.5).abs()
                < 1e-6,
            "N0 default retry timeout must be 12.5 s"
        );

        // First attempt (RV0) transmits -> simulate complete loss on air!
        hunt.core.run_tick(Duration::ZERO);
        let lost_rv0 = hunt_rig.pop_all();
        assert_eq!(lost_rv0.len(), 1);

        // Advance 13 s -> Hunter automatically transmits Chase RV3 retry with bit-exact L2 bytes!
        clock.advance(Duration::from_secs(13));
        hunt.core.run_tick(Duration::ZERO);
        let rv3_tx = hunt_rig.pop_all();
        assert_eq!(rv3_tx.len(), 1, "Chase RV3 retry must fire after 12.5 s timeout");

        // Deliver Chase RV3 burst to Activator -> Activator decodes CBOR QsoMessage & auto-queues SACK on 1150 Hz!
        let bb = rv3_tx.into_iter().next().unwrap();
        act.core.handle_rx_packet(RxBurstPacket::from_baseband(
            bb,
            1150.0,
            ohf_phy::DecodeMode::Narrow,
        ));
        {
            let rx = act_rx.lock().unwrap();
            assert_eq!(rx.len(), 1);
            assert_eq!(rx[0].0, "W7HUNT");
            assert!((rx[0].2 - 1150.0).abs() < 1e-6);
            let dec = unpack_qso_cbor(&rx[0].1).expect("decode Hunter CBOR QsoMessage");
            assert_eq!(dec, t1_msg);
        }
        let sack1_hz = act
            .core
            .state
            .lock()
            .unwrap()
            .pending_control_tx
            .iter()
            .find(|c| c.frame.ftype == FrameType::Sack)
            .expect("Activator must auto-queue stateless SACK")
            .carrier_hz;
        assert!(
            (sack1_hz - 1150.0).abs() < 1e-6,
            "stateless SACK must reply on caller's exact slot (1150 Hz), got {sack1_hz}"
        );

        // Activator transmits automatic quick SACK on 1150 Hz -> deliver to Hunter!
        clock.advance(Duration::from_millis(500));
        act.core.run_tick(Duration::ZERO);
        let sack1 = act_rig.pop_all();
        assert_eq!(sack1.len(), 1, "Activator must auto-reply with stateless SACK");
        hunt.core.handle_rx_packet(RxBurstPacket::from_baseband(
            sack1[0].clone(),
            sack1_hz,
            ohf_phy::DecodeMode::Narrow,
        ));
        {
            let acks = hunt_acks.lock().unwrap();
            assert_eq!(acks.len(), 1);
            assert!(acks[0].ok);
            assert_eq!(acks[0].ack_seq, t1_seq);
            assert_eq!(acks[0].src, "NT7S");
        }

        // Turn 2: Activator replies with TUNEXT CBOR on 1150 Hz at N1 (default timeout 9.5 s) -> Hunter auto-SACKs!
        let t2_msg = QsoMessage {
            stage: "TUNEXT".into(),
            exchange: "CN85".into(),
            tu_call: "K7OLD".into(),
            reference: "US-1234".into(),
            snr_db: Some(5),
            rec_gear: "N1".into(),
            note: String::new(),
        };
        let t2_wire = pack_qso_cbor(&t2_msg).unwrap();
        let t2_seq = act
            .send_datagram_with_retry(
                "W7HUNT",
                &t2_wire,
                Some(GearId::N1),
                StreamId::Qso as u8,
                None,
                0,
                true,
                Some(1150.0),
                0.0,
                2,
                None,
            )
            .expect("queue Activator Turn 2");
        assert!(
            (act.core.state.lock().unwrap().pending_dgrams_tx[0].retry_timeout_sec - 9.5).abs()
                < 1e-6,
            "N1 default retry timeout must be 9.5 s"
        );
        act.core.run_tick(Duration::ZERO);
        let t2_tx = act_rig.pop_all();
        assert_eq!(t2_tx.len(), 1);
        hunt.core.handle_rx_packet(RxBurstPacket::from_baseband(
            t2_tx[0].clone(),
            1150.0,
            ohf_phy::DecodeMode::Narrow,
        ));
        {
            let rx = hunt_rx.lock().unwrap();
            assert_eq!(rx.len(), 1);
            let dec = unpack_qso_cbor(&rx[0].1).expect("decode Activator TUNEXT CBOR");
            assert_eq!(dec, t2_msg);
        }
        clock.advance(Duration::from_millis(500));
        hunt.core.run_tick(Duration::ZERO);
        let sack2 = hunt_rig.pop_all();
        assert_eq!(sack2.len(), 1);
        act.core.handle_rx_packet(RxBurstPacket::from_baseband(
            sack2[0].clone(),
            1150.0,
            ohf_phy::DecodeMode::Narrow,
        ));
        {
            let acks = act_acks.lock().unwrap();
            assert_eq!(acks.len(), 1);
            assert!(acks[0].ok);
            assert_eq!(acks[0].ack_seq, t2_seq);
            assert_eq!(acks[0].src, "W7HUNT");
        }
    }

    #[test]
    fn abort_and_cancel_emit_terminal_dgram_ack_false_and_history_pr176() {
        use crate::SimClock;
        use num_complex::Complex64;
        // Grok PR #176 P1-1: abort(), cancel_pending_dgrams(), cancel_pending_tx(), and
        // clear_tx_queue() must all emit DgramAckInfo { ok: false } and record a terminal
        // tx_history entry for already-transmitted pending_ack_dgrams so UI never stalls in WaitingAck.
        struct NoopRig;
        impl L2RigBackend for NoopRig {
            fn transmit(&self, _baseband_iq: &[Complex64], _usb_audio: &[f64]) {}
            fn receive(&self, _timeout: Duration) -> Option<RxBurstPacket> {
                None
            }
            fn is_channel_busy(&self) -> bool {
                false
            }
            fn is_tx_active(&self) -> bool {
                false
            }
            fn cached_dial_freq_hz(&self) -> Option<f64> {
                Some(14_145_000.0)
            }
            fn has_live_cat_freq(&self) -> bool {
                true
            }
        }

        let clock = Arc::new(SimClock::new());
        let mut cfg = EngineConfig::new("NT7S");
        cfg.cw_id_enabled = false;
        cfg.narrow_only = true;
        cfg.ignore_busy = true;
        let eng = OpenHFLinkEngine::new_with_clock(
            cfg,
            Arc::new(NoopRig) as Arc<dyn L2RigBackend>,
            None,
            None,
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let acks = Arc::new(Mutex::new(Vec::<DgramAckInfo>::new()));
        let acks_c = Arc::clone(&acks);
        eng.update_callbacks(|cbs| {
            cbs.on_dgram_ack = Some(Arc::new(move |info| {
                acks_c.lock().unwrap().push(info);
            }));
        });

        // Helper: queue + transmit an ACK-REQ datagram so it sits in pending_ack_dgrams (WaitingAck).
        let arm_waiting_ack = |seq: u16| {
            let s = eng
                .send_datagram_with_retry(
                    "W7HUNT",
                    b"EXCH",
                    Some(GearId::N1),
                    10,
                    Some(seq),
                    0,
                    true,
                    Some(1150.0),
                    0.0,
                    2,
                    Some(9.5),
                )
                .unwrap();
            assert_eq!(s, seq);
            eng.core.run_tick(Duration::ZERO);
            assert!(eng.core.state.lock().unwrap().pending_ack_dgrams.contains_key(&seq));
        };

        // 1. abort() while WaitingAck -> ok:false + terminal "aborted" tx_history row.
        arm_waiting_ack(701);
        eng.abort();
        assert!(eng.core.state.lock().unwrap().pending_ack_dgrams.is_empty());
        {
            let got = acks.lock().unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].ack_seq, 701);
            assert!(!got[0].ok);
        }
        assert_eq!(
            eng.get_status()
                .tx_history
                .iter()
                .rev()
                .find(|h| h.seq == 701)
                .map(|h| h.state.as_str()),
            Some("aborted")
        );

        // 2. cancel_pending_dgrams() while WaitingAck -> ok:false + terminal "canceled" tx_history row.
        arm_waiting_ack(702);
        assert_eq!(eng.cancel_pending_dgrams(), 1);
        {
            let got = acks.lock().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(got[1].ack_seq, 702);
            assert!(!got[1].ok);
        }
        assert_eq!(
            eng.get_status()
                .tx_history
                .iter()
                .rev()
                .find(|h| h.seq == 702)
                .map(|h| h.state.as_str()),
            Some("canceled")
        );

        // 3. cancel_pending_tx(Some(seq), Some("DGRAM")) while WaitingAck -> ok:false + terminal "canceled".
        arm_waiting_ack(703);
        assert_eq!(eng.cancel_pending_tx(Some(703), Some("DGRAM")), 1);
        {
            let got = acks.lock().unwrap();
            assert_eq!(got.len(), 3);
            assert_eq!(got[2].ack_seq, 703);
            assert!(!got[2].ok);
        }
        assert_eq!(
            eng.get_status()
                .tx_history
                .iter()
                .rev()
                .find(|h| h.seq == 703)
                .map(|h| h.state.as_str()),
            Some("canceled")
        );

        // 4. clear_tx_queue() while WaitingAck -> ok:false + terminal "canceled".
        arm_waiting_ack(704);
        let _ = eng.clear_tx_queue("qsy");
        {
            let got = acks.lock().unwrap();
            assert_eq!(got.len(), 4);
            assert_eq!(got[3].ack_seq, 704);
            assert!(!got[3].ok);
        }
        assert_eq!(
            eng.get_status()
                .tx_history
                .iter()
                .rev()
                .find(|h| h.seq == 704)
                .map(|h| h.state.as_str()),
            Some("canceled")
        );
    }
}
