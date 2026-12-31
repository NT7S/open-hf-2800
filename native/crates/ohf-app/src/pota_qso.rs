//! Shared Narrow (`OHF500`) POTA / SOTA / Contest Fast-QSO engine with Quick ACKs.
//!
//! All protocol encoding (compact CBOR `QsoMessage` on `StreamId::Qso = 10` matching
//! `ohf-l2/src/qso.rs` and `modem/open_hf_l2/qso.py`, plus transparent legacy UTF-8 fallback),
//! auto narrow-gear selection, 4-slot pileup queue, 2-turn Quick-ACK lifecycle, `TUNEXT`
//! tail-ending, duplicate detection, activation progress counting, and `OHFD30` Schema 5
//! self-spotting live here so `ohf-gui` and `ohf-tui` stay strictly in parity.

use std::collections::{BTreeSet, VecDeque};

use chrono::{DateTime, NaiveDate, Utc};
use ciborium::Value as CborValue;
use ohf_proto::{amateur_band_for_freq_hz, DEFAULT_NARROW_SLOTS_HZ};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::adif::QsoLogEntry;

/// Extract base callsign without `-SSID` suffix (matching `ohf-l2` stateless SACK matching).
pub fn base_callsign(call: &str) -> &str {
    let trimmed = call.trim();
    match trimmed.rsplit_once('-') {
        Some((base, ssid)) if !base.is_empty() && !ssid.is_empty() && ssid.chars().all(|c| c.is_ascii_digit()) => {
            base
        }
        _ => trimmed,
    }
}

/// True when two callsigns share the same base callsign (case-insensitive, ignoring `-SSID` such as `-0` or `-1`).
pub fn same_base_callsign(a: &str, b: &str) -> bool {
    let ba = base_callsign(a);
    let bb = base_callsign(b);
    !ba.is_empty() && ba.eq_ignore_ascii_case(bb)
}

/// Normalize a station callsign matching `CallsignAddress::parse()` / `format_call()`:
/// uppercase, trimming whitespace, stripping `-0`/`-00`, and normalizing leading-zero numeric
/// SSIDs `1..=15` (`NT7S-01` -> `NT7S-1`) while keeping distinct non-zero SSIDs separate so
/// dual-rig SSIDs like `NT7S` and `NT7S-1` are recognized as separate stations.
pub fn normalize_station_callsign(call: &str) -> String {
    let up = call.trim().to_ascii_uppercase();
    if let Some((base, ssid)) = up.rsplit_once('-') {
        if !base.is_empty() && !ssid.is_empty() && ssid.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = ssid.parse::<u8>() {
                if n == 0 {
                    return base.to_owned();
                }
                if n <= 15 {
                    return format!("{base}-{n}");
                }
            }
        }
    }
    up
}

/// True when two callsigns refer to the exact same station (case-insensitive, treating `-0` as
/// bare callsign while keeping distinct non-zero SSIDs like `NT7S` vs `NT7S-1` separate).
pub fn same_station_callsign(a: &str, b: &str) -> bool {
    let na = normalize_station_callsign(a);
    let nb = normalize_station_callsign(b);
    !na.is_empty() && na == nb
}

/// Maximum entries retained in the live multi-slot pileup queue.
pub const MAX_PILEUP_QUEUE: usize = 32;

/// Default automatic Chase `rv=3` retries on Quick-ACK unicast QSO turns.
pub const DEFAULT_FAST_QSO_RETRIES: u8 = 2;

/// Maximum automatic Chase `rv=3` retries supported by `ohf-l2`.
pub const MAX_FAST_QSO_RETRIES: u8 = 3;

/// Hunter post-SACK queue standby cooldown (seconds) before `Call` re-enables for a retry
/// when the Activator has already ACKed our Turn-1 call and placed us in their pileup queue.
pub const HUNTER_QACK_STANDBY_SECS: u64 = 60;

/// Hunter cooldown (seconds) when Quick-ACK is OFF (no automatic L2 SACK).
pub const HUNTER_CLASSIC_COOLDOWN_SECS: u64 = 25;

/// Activator cooldown (seconds) after sending `EXCH` when Quick-ACK is OFF before re-enabling retry.
pub const ACTIVATOR_CLASSIC_COOLDOWN_SECS: u64 = 20;

/// Activity profile for Rapid / Field QSO operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldQsoMode {
    #[default]
    Casual,
    Pota,
    Sota,
    Contest,
}

impl FieldQsoMode {
    pub const ALL: [Self; 4] = [Self::Casual, Self::Pota, Self::Sota, Self::Contest];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Casual => "Casual",
            Self::Pota => "POTA",
            Self::Sota => "SOTA",
            Self::Contest => "Contest",
        }
    }

    /// ADIF `MY_SIG` / `SIG` program tag when applicable.
    pub const fn sig_tag(self) -> &'static str {
        match self {
            Self::Pota => "POTA",
            Self::Sota => "SOTA",
            Self::Casual | Self::Contest => "",
        }
    }

    /// Standard activation threshold (10 unique QSOs for POTA, 4 for SOTA, 0 = none).
    pub const fn activation_target(self) -> usize {
        match self {
            Self::Pota => 10,
            Self::Sota => 4,
            Self::Casual | Self::Contest => 0,
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "casual" | "off" | "none" | "std" => Some(Self::Casual),
            "pota" | "park" => Some(Self::Pota),
            "sota" | "summit" => Some(Self::Sota),
            "contest" | "fd" | "fieldday" => Some(Self::Contest),
            _ => None,
        }
    }
}

/// Station role in Field / POTA / SOTA Fast-QSO mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldQsoRole {
    #[default]
    Activator,
    Hunter,
}

impl FieldQsoRole {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Activator => "Activator",
            Self::Hunter => "Hunter",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "activator" | "act" | "run" | "cq" => Some(Self::Activator),
            "hunter" | "hunt" | "sp" | "s&p" | "chaser" => Some(Self::Hunter),
            _ => None,
        }
    }
}

/// Narrow (`OHF500`) TX gear preference for Fast-QSO exchanges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NarrowQsoGear {
    /// Default: `N1` for broadcast CQ, and auto-selected from peer `rec_gear` / measured RX SNR
    /// (`G0` < -2 dB, `N0` < +4.5 dB, `N1` < +11.5 dB, `N1H` < +16.5 dB, `N2` >= +16.5 dB).
    #[default]
    Auto,
    G0,
    N0,
    N1,
    N1h,
    N2,
}

impl NarrowQsoGear {
    pub const ALL: [Self; 6] = [
        Self::Auto,
        Self::G0,
        Self::N0,
        Self::N1,
        Self::N1h,
        Self::N2,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::G0 => "G0 (100b)",
            Self::N0 => "N0 (200b)",
            Self::N1 => "N1 (300b)",
            Self::N1h => "N1H (450b)",
            Self::N2 => "N2 (600b)",
        }
    }

    pub const fn short_id(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::G0 => "G0",
            Self::N0 => "N0",
            Self::N1 => "N1",
            Self::N1h => "N1H",
            Self::N2 => "N2",
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&g| g == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "AUTO" | "A" => Some(Self::Auto),
            "G0" => Some(Self::G0),
            "N0" => Some(Self::N0),
            "N1" => Some(Self::N1),
            "N1H" => Some(Self::N1h),
            "N2" => Some(Self::N2),
            _ => None,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_fast_qso_retries() -> u8 {
    DEFAULT_FAST_QSO_RETRIES
}

/// Persisted Field / POTA / SOTA Fast-QSO configuration (`ClientConfig.pota_qso`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PotaQsoConfig {
    #[serde(default)]
    pub mode: FieldQsoMode,
    #[serde(default)]
    pub role: FieldQsoRole,
    /// Operator's park / summit / contest exchange reference (e.g., `US-1234`, `W7O/WV-001`).
    #[serde(default)]
    pub my_ref: String,
    /// Narrow TX gear policy (`Auto` default: `N1` for CQ, SNR/rec_gear adaptive on replies).
    #[serde(default)]
    pub narrow_gear: NarrowQsoGear,
    /// Request automatic L2 `SACK` + Chase `rv=3` retry on unicast Fast-QSO turns in Field modes
    /// (`POTA`/`SOTA`/`Contest`).
    #[serde(default = "default_true")]
    pub quick_ack_enabled: bool,
    /// Explicit opt-in for Quick-ACK in `Casual` mode (default `false` so Casual mode preserves
    /// v0.7.0 airtime with no unsolicited reverse SACK bursts).
    #[serde(default)]
    pub casual_quick_ack_opt_in: bool,
    /// Automatic Chase `rv=3` retry count (`0..=3`, default `2`).
    #[serde(default = "default_fast_qso_retries")]
    pub max_retries: u8,
    /// Automatically append confirmed 2-turn QSOs to `ohf_qso_log.adi` (with 1-click Undo).
    #[serde(default = "default_true")]
    pub auto_log_on_ack: bool,
    /// Encode structured `StreamId::Qso` turns in compact CBOR in Field modes (`POTA`/`SOTA`/`Contest`).
    /// `Casual` mode stays UTF-8 for full v0.7.0 interop; RX always decodes both CBOR and UTF-8.
    #[serde(default = "default_true")]
    pub use_cbor_qso: bool,
}

impl Default for PotaQsoConfig {
    fn default() -> Self {
        Self {
            mode: FieldQsoMode::Casual,
            role: FieldQsoRole::Activator,
            my_ref: String::new(),
            narrow_gear: NarrowQsoGear::Auto,
            quick_ack_enabled: true,
            casual_quick_ack_opt_in: false,
            max_retries: DEFAULT_FAST_QSO_RETRIES,
            auto_log_on_ack: true,
            use_cbor_qso: true,
        }
    }
}

impl PotaQsoConfig {
    pub fn sanitize(&mut self) {
        self.my_ref = self.my_ref.trim().to_ascii_uppercase();
        self.max_retries = self.max_retries.min(MAX_FAST_QSO_RETRIES);
    }

    /// Effective Fast-QSO role: `Casual` mode always behaves as `Activator` (neutral CQ/Reply)
    /// so a previously selected `Hunter` role in Field mode never leaks into `Casual` mode.
    pub const fn effective_role(&self) -> FieldQsoRole {
        if matches!(self.mode, FieldQsoMode::Casual) {
            FieldQsoRole::Activator
        } else {
            self.role
        }
    }

    /// Whether outgoing `StreamId::Qso` payloads should use compact CBOR.
    /// Always `false` in `Casual` mode so v0.7.0 peers decode Casual Rapid QSO as clean UTF-8.
    pub const fn effective_use_cbor(&self) -> bool {
        self.use_cbor_qso && !matches!(self.mode, FieldQsoMode::Casual)
    }

    /// Whether outgoing unicast Rapid QSO turns request L2 Quick-ACK + Chase `rv=3` retries.
    /// Enabled by default in Field modes (`POTA`/`SOTA`/`Contest`); opt-in in `Casual` mode.
    pub const fn effective_quick_ack(&self) -> bool {
        if matches!(self.mode, FieldQsoMode::Casual) {
            self.casual_quick_ack_opt_in
        } else {
            self.quick_ack_enabled
        }
    }

    /// Set the Quick-ACK toggle for the currently active mode (`Casual` vs Field modes).
    pub fn set_effective_quick_ack(&mut self, enabled: bool) {
        if matches!(self.mode, FieldQsoMode::Casual) {
            self.casual_quick_ack_opt_in = enabled;
        } else {
            self.quick_ack_enabled = enabled;
        }
    }

    /// ADIF `MY_SIG` tag — emitted ONLY when paired with a non-empty `MY_SIG_INFO` in POTA/SOTA mode
    /// (or when a POTA/SOTA reference is explicitly provided in `my_ref`).
    pub fn effective_my_sig(&self) -> String {
        let ref_u = self.my_ref.trim().to_ascii_uppercase();
        if ref_u.is_empty() {
            return String::new();
        }
        if let Some(sig) = infer_sig_from_ref(&ref_u) {
            return sig.to_owned();
        }
        self.mode.sig_tag().to_owned()
    }

    /// ADIF `MY_SIG_INFO` tag — emitted ONLY when paired with a valid `MY_SIG` (never orphaned in Contest mode).
    pub fn effective_my_sig_info(&self) -> String {
        if self.effective_my_sig().is_empty() {
            String::new()
        } else {
            self.my_ref.trim().to_ascii_uppercase()
        }
    }

    /// Raw trimmed `my_ref` for OTA exchange / Contest display even when ADIF `MY_SIG` is empty.
    pub fn raw_my_ref(&self) -> String {
        self.my_ref.trim().to_ascii_uppercase()
    }
}

/// Compact structured Rapid QSO message matching `ohf-l2/src/qso.rs` and `modem/open_hf_l2/qso.py`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct QsoMessage {
    pub stage: String,
    pub exchange: String,
    pub tu_call: String,
    pub reference: String,
    pub snr_db: Option<i32>,
    pub rec_gear: String,
    pub note: String,
}

fn stage_name_to_id(stage: &str) -> Option<u8> {
    match stage {
        "CQ" => Some(0),
        "CALL" => Some(1),
        "EXCH" => Some(2),
        "REXCH" => Some(3),
        "TU" => Some(4),
        "TUNEXT" => Some(5),
        "AGN" => Some(6),
        "QRL" => Some(7),
        _ => None,
    }
}

fn stage_id_to_name(id: i64) -> String {
    match id {
        0 => "CQ".to_owned(),
        1 => "CALL".to_owned(),
        2 => "EXCH".to_owned(),
        3 => "REXCH".to_owned(),
        4 => "TU".to_owned(),
        5 => "TUNEXT".to_owned(),
        6 => "AGN".to_owned(),
        7 => "QRL".to_owned(),
        other => format!("ST{other}"),
    }
}

fn cbor_map_get<'a>(entries: &'a [(CborValue, CborValue)], key: &str) -> Option<&'a CborValue> {
    entries.iter().find_map(|(k, v)| match k {
        CborValue::Text(s) if s == key => Some(v),
        _ => None,
    })
}

fn cbor_as_i64(v: &CborValue) -> Option<i64> {
    match v {
        CborValue::Integer(n) => i64::try_from(*n).ok(),
        _ => None,
    }
}

fn cbor_as_str(v: &CborValue) -> Option<&str> {
    match v {
        CborValue::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

impl QsoMessage {
    pub fn pack_cbor(&self) -> Vec<u8> {
        let st = self.stage.trim().to_ascii_uppercase();
        let m_val = match stage_name_to_id(&st) {
            Some(id) => CborValue::Integer(id.into()),
            None => CborValue::Text(st),
        };
        let mut entries: Vec<(CborValue, CborValue)> =
            vec![(CborValue::Text("m".to_owned()), m_val)];
        if !self.exchange.trim().is_empty() {
            entries.push((
                CborValue::Text("x".to_owned()),
                CborValue::Text(self.exchange.trim().to_owned()),
            ));
        }
        if !self.tu_call.trim().is_empty() {
            entries.push((
                CborValue::Text("u".to_owned()),
                CborValue::Text(self.tu_call.trim().to_ascii_uppercase()),
            ));
        }
        if !self.reference.trim().is_empty() {
            entries.push((
                CborValue::Text("r".to_owned()),
                CborValue::Text(self.reference.trim().to_ascii_uppercase()),
            ));
        }
        if let Some(s) = self.snr_db {
            entries.push((
                CborValue::Text("s".to_owned()),
                CborValue::Integer(s.into()),
            ));
        }
        if !self.rec_gear.trim().is_empty() {
            entries.push((
                CborValue::Text("g".to_owned()),
                CborValue::Text(self.rec_gear.trim().to_ascii_uppercase()),
            ));
        }
        if !self.note.trim().is_empty() {
            entries.push((
                CborValue::Text("n".to_owned()),
                CborValue::Text(self.note.trim().to_owned()),
            ));
        }
        let mut out = Vec::new();
        let _ = ciborium::into_writer(&CborValue::Map(entries), &mut out);
        out
    }

    pub fn unpack_cbor(raw: &[u8]) -> Option<Self> {
        let first = *raw.first()?;
        // CBOR map major type 5 has initial byte 0xA0..=0xBF (never collides with ASCII text).
        if !(0xA0..=0xBF).contains(&first) {
            return None;
        }
        let val: CborValue = ciborium::from_reader(raw).ok()?;
        let CborValue::Map(entries) = val else {
            return None;
        };
        // Must contain the canonical `"m"` stage key to distinguish from arbitrary CBOR.
        let m_val = cbor_map_get(&entries, "m")?;
        let stage = if let Some(id) = cbor_as_i64(m_val) {
            stage_id_to_name(id)
        } else {
            let s = cbor_as_str(m_val)?;
            s.trim().to_ascii_uppercase()
        };
        Some(Self {
            stage,
            exchange: cbor_map_get(&entries, "x")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            tu_call: cbor_map_get(&entries, "u")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase(),
            reference: cbor_map_get(&entries, "r")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase(),
            snr_db: cbor_map_get(&entries, "s")
                .and_then(cbor_as_i64)
                .and_then(|v| i32::try_from(v).ok()),
            rec_gear: cbor_map_get(&entries, "g")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase(),
            note: cbor_map_get(&entries, "n")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
        })
    }

    /// Format compact human-readable representation for feed display (matches `ohf-l2::format_qso_human`).
    pub fn format_human(&self, dst: &str) -> String {
        let mut parts = Vec::new();
        if self.stage == "TUNEXT" && !self.tu_call.is_empty() {
            parts.push(format!("TU {} | NOW {}", self.tu_call, dst).trim().to_owned());
        } else if self.stage == "CQ" {
            parts.push("CQ".to_owned());
        } else if self.stage == "CALL" {
            parts.push("DE".to_owned());
        } else {
            parts.push(self.stage.clone());
        }
        if !self.reference.is_empty() {
            parts.push(self.reference.clone());
        }
        if !self.exchange.is_empty() {
            parts.push(self.exchange.clone());
        }
        if let Some(s) = self.snr_db {
            parts.push(format!("{s:+}dB"));
        }
        if !self.rec_gear.is_empty() {
            parts.push(format!("[{}]", self.rec_gear));
        }
        if !self.note.is_empty() {
            parts.push(self.note.clone());
        }
        parts.join(" ").trim().to_owned()
    }
}

/// Decoded `StreamId::Qso` (or `RawCq`) payload — supports both structured CBOR and legacy UTF-8.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodedQsoPayload {
    Structured(QsoMessage),
    PlainText(String),
}

pub fn decode_qso_payload(raw: &[u8]) -> DecodedQsoPayload {
    if let Some(msg) = QsoMessage::unpack_cbor(raw) {
        DecodedQsoPayload::Structured(msg)
    } else {
        DecodedQsoPayload::PlainText(String::from_utf8_lossy(raw).into_owned())
    }
}

/// Infer ADIF `SIG` (`"POTA"` or `"SOTA"`) from a park/summit reference string.
pub fn infer_sig_from_ref(reference: &str) -> Option<&'static str> {
    let up = reference.trim().to_ascii_uppercase();
    if up.is_empty() {
        return None;
    }
    // SOTA format: e.g. `W7O/WV-001`, `G/LD-003`, `SOTA#1234`
    if up.starts_with("SOTA#") {
        return Some("SOTA");
    }
    if let Some((assoc, rest)) = up.split_once('/') {
        if !assoc.is_empty()
            && assoc.len() <= 5
            && assoc.chars().all(|c| c.is_ascii_alphanumeric())
            && rest.contains('-')
        {
            let parts: Vec<&str> = rest.split('-').collect();
            if parts.len() == 2
                && !parts[0].is_empty()
                && parts[0].len() <= 3
                && parts[0].chars().all(|c| c.is_ascii_alphabetic())
                && parts[1].len() == 3
                && parts[1].chars().all(|c| c.is_ascii_digit())
            {
                return Some("SOTA");
            }
        }
    }
    // POTA format: e.g. `US-1234`, `K-1234`, `VE-0123`, `G-0001`, `POTA-1234`, `JA-0042`
    if let Some((prefix, num)) = up.split_once('-') {
        if (prefix == "POTA"
            || (1..=4).contains(&prefix.len())
                && prefix.chars().all(|c| c.is_ascii_alphanumeric())
                && prefix.chars().any(|c| c.is_ascii_alphabetic()))
            && (4..=5).contains(&num.len())
            && num.chars().all(|c| c.is_ascii_digit())
        {
            return Some("POTA");
        }
    }
    None
}

/// Best-effort extraction of a POTA or SOTA reference token from free-form text.
pub fn extract_activity_ref(text: &str) -> Option<(String, String)> {
    for raw_tok in text.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '/' && c != '#');
        if let Some(sig) = infer_sig_from_ref(tok) {
            return Some((sig.to_owned(), tok.to_ascii_uppercase()));
        }
    }
    None
}

/// Select the narrow (`OHF500`) TX gear for a Fast-QSO burst.
///
/// - When `pref != Auto`, honors the explicit operator choice (`G0`, `N0`, `N1`, `N1H`, `N2`).
/// - For `Auto` broadcast `CQ`, defaults to `N1` (`300 bps`, rugged + snappy).
/// - For `Auto` unicast replies/exchanges, prefers a peer's narrow `rec_gear` (capped at `N2`)
///   when valid, otherwise maps measured RX SNR to the narrow ladder (`G0`/`N0`/`N1`/`N1H`/`N2`).
pub fn select_narrow_qso_gear(
    pref: NarrowQsoGear,
    is_cq: bool,
    peer_snr_db: Option<f32>,
    peer_rec_gear: Option<&str>,
) -> String {
    if pref != NarrowQsoGear::Auto {
        return pref.short_id().to_owned();
    }
    if is_cq {
        return "N1".to_owned();
    }
    if let Some(rec) = peer_rec_gear.map(|s| s.trim().to_ascii_uppercase()) {
        match rec.as_str() {
            "G0" | "N0" | "N1" | "N1H" | "N2" => return rec,
            "N2H" | "N3" | "N4" | "N5" => return "N2".to_owned(),
            _ => {}
        }
    }
    match peer_snr_db.filter(|v| v.is_finite()) {
        Some(snr) if snr < -2.0 => "G0".to_owned(),
        Some(snr) if snr < 4.5 => "N0".to_owned(),
        Some(snr) if snr < 11.5 => "N1".to_owned(),
        Some(snr) if snr < 16.5 => "N1H".to_owned(),
        Some(_) => "N2".to_owned(),
        None => "N1".to_owned(),
    }
}

/// Recommended Quick-ACK Chase retry timeout (seconds) for a gear.
pub fn recommended_retry_timeout_sec(gear: &str) -> f64 {
    match gear.trim().to_ascii_uppercase().as_str() {
        "G0" | "N0" => 12.5,
        "N1" | "N1H" | "N2" | "N2H" | "N3" | "N4" | "N5" => 9.5,
        _ => 6.0,
    }
}

/// Normalize a slot carrier frequency to the nearest `S1`–`S4` index (`1..=4`) if within ±120 Hz.
pub fn narrow_slot_index(carrier_hz: f32) -> Option<u8> {
    DEFAULT_NARROW_SLOTS_HZ
        .iter()
        .enumerate()
        .find(|(_, &hz)| (carrier_hz - hz).abs() <= 120.0)
        .map(|(i, _)| (i + 1) as u8)
}

/// Canonical 6-bit cleartext alphabet matching `ohf_phy::deep_snr::TEXT6_ALPHABET`.
const OHFD_TEXT6_ALPHABET: &[u8; 64] =
    b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/-+.?!:#@*=_()[]<>,;^$%&'\"~";

/// Canonical 21-segment Schema 5 frequency table matching `ohf_phy::deep_snr::OHFD_SPOT_FREQ_SEGMENTS`.
const OHFD_SPOT_SEGMENTS: &[(u64, u64, u64)] = &[
    (1_800_000, 100, 2_001),    // 160m
    (3_500_000, 100, 5_001),    // 80m
    (5_250_000, 100, 1_601),    // 60m
    (7_000_000, 100, 3_001),    // 40m
    (10_100_000, 100, 501),     // 30m
    (14_000_000, 100, 3_501),   // 20m
    (18_068_000, 100, 1_001),   // 17m
    (21_000_000, 100, 4_501),   // 15m
    (24_890_000, 100, 1_001),   // 12m
    (28_000_000, 100, 2_001),   // 10m CW/Digi
    (28_300_000, 100, 2_001),   // 10m SSB
    (29_500_000, 5_000, 41),    // 10m FM
    (50_000_000, 100, 1_501),   // 6m CW/SSB
    (50_250_000, 100, 1_001),   // 6m Digi/SSB
    (52_500_000, 5_000, 21),    // 6m FM
    (144_000_000, 100, 3_501),  // 2m Weak-Sig
    (145_200_000, 12_500, 33),  // 2m FM R1/R3
    (146_400_000, 5_000, 41),   // 2m FM R2
    (147_420_000, 5_000, 34),   // 2m FM R2
    (433_400_000, 12_500, 17),  // 70cm FM R1
    (446_000_000, 5_000, 21),   // 70cm FM R2
];

/// Snap `rf_hz` to the exact integer grid of `OHFD_SPOT_SEGMENTS` (`None` if outside all segments).
fn snap_ohfd_schema5_freq_hz(rf_hz: f64) -> Option<u64> {
    if !rf_hz.is_finite() || rf_hz < 100_000.0 || rf_hz > 500_000_000.0 {
        return None;
    }
    let f = rf_hz.round() as u64;
    for &(start, step, count) in OHFD_SPOT_SEGMENTS {
        let end = start + step * (count - 1);
        if (start..=end).contains(&f) {
            let idx = (f - start + step / 2) / step;
            let clamped = idx.min(count - 1);
            return Some(start + clamped * step);
        }
    }
    None
}

fn sanitize_ohfd_text6_tag(raw: &str) -> String {
    raw.to_ascii_uppercase()
        .bytes()
        .filter(|b| OHFD_TEXT6_ALPHABET.contains(b))
        .take(5)
        .map(char::from)
        .collect()
}

/// Build an `OHFD30` Schema 5 (`self_spot`) payload (or Schema 0 `beacon` fallback when no
/// Schema 5 frequency segment covers the current dial+slot) for 1-button POTA/SOTA self-spotting.
///
/// Returns `Err(reason)` rather than silently dropping or truncating a non-empty `my_ref` that
/// cannot be faithfully represented in `OHF-002` Schema 5 (for example, SOTA slash refs like
/// `W7O/WV-001` or non-ISO-3166 POTA refs like `VE-0123`).
pub fn build_pota_ohfd_self_spot_payload(
    dial_hz: Option<f64>,
    active_slot_hz: f32,
    is_narrow: bool,
    cfg: &PotaQsoConfig,
) -> Result<(u8, serde_json::Value, String), String> {
    let ref_clean = cfg.my_ref.trim().to_ascii_uppercase();
    let rf_hz = dial_hz
        .filter(|d| d.is_finite() && *d >= 100_000.0)
        .map(|d| d + f64::from(active_slot_hz));

    if !ref_clean.is_empty() && !is_ohfd_schema5_activity_supported(&ref_clean) {
        if ref_clean.contains('/') {
            return Err(format!(
                "OHFD30 Schema 5 cannot encode SOTA ref '{ref_clean}' directly — use SOTA#<numeric_id> (e.g. SOTA#12345), or clear My Ref for a generic slot spot."
            ));
        }
        return Err(format!(
            "OHFD30 Schema 5 cannot encode ref '{ref_clean}' — use an ISO-3166 POTA prefix (US-/K-/CA-/GB-/DE-/AU-/JP-/FR-/IT-/ES-/PL-/NL-/SE-/NZ-<n>), POTA-<n>, WWFF-<n>, or SOTA#<id>, or clear My Ref for a generic slot spot."
        ));
    }

    if let Some(snapped_hz) = rf_hz.and_then(snap_ohfd_schema5_freq_hz) {
        let mode_str = if is_narrow { "OHF500" } else { "OHF2800" };
        let activity = if !ref_clean.is_empty() {
            ref_clean.clone()
        } else if is_narrow {
            if let Some(slot_n) = narrow_slot_index(active_slot_hz) {
                format!("OHF500-S{slot_n}")
            } else {
                "CQ".to_owned()
            }
        } else {
            "OHF2800".to_owned()
        };
        let summary = format!(
            "OHFD30 Self-Spot {:.4} MHz {mode_str} ({activity})",
            snapped_hz as f64 / 1e6
        );
        return Ok((
            5,
            json!({
                "kind": "self_spot",
                "freq_hz": snapped_hz,
                "mode": mode_str,
                "activity": activity,
            }),
            summary,
        ));
    }

    // Fallback when no Schema 5 frequency segment covers the dial: Schema 0 beacon with POTA/SOTA caps.
    let caps: u8 = match cfg.mode {
        FieldQsoMode::Pota => ohf_proto::beacon_caps::POTA,
        FieldQsoMode::Sota => ohf_proto::beacon_caps::SOTA,
        _ => 0,
    };
    let clean_ref_tag = sanitize_ohfd_text6_tag(&ref_clean);
    let tag: String = if !ref_clean.is_empty() && clean_ref_tag == ref_clean {
        clean_ref_tag
    } else if !cfg.mode.sig_tag().is_empty() {
        cfg.mode.sig_tag().to_owned()
    } else {
        "OHF50".to_owned()
    };
    let summary = format!("OHFD30 Beacon ({tag})");
    Ok((
        0,
        json!({
            "kind": "beacon",
            "caps": caps,
            "tag": tag,
        }),
        summary,
    ))
}

/// Mirrors `ohf_phy::deep_snr::OhfdActivityRef::parse_str` (exact ISO-3166 POTA top-12 table)
/// without coupling `ohf-app` to `ohf-phy`.
fn is_ohfd_schema5_activity_supported(up: &str) -> bool {
    if up.is_empty() {
        return false;
    }
    if matches!(up, "CQ" | "OHF2800" | "SEE_TEXT") {
        return true;
    }
    if let Some(n) = up.strip_prefix("OHF500-S").and_then(|s| s.parse::<u8>().ok()) {
        return (1..=4).contains(&n);
    }
    if let Some(n) = up.strip_prefix("SOTA#").and_then(|s| s.parse::<u32>().ok()) {
        return n <= 180_223;
    }
    if let Some(n) = up.strip_prefix("WWFF-").and_then(|s| s.parse::<u16>().ok()) {
        return n <= 12_287;
    }
    if up.strip_prefix("POTA-").and_then(|s| s.parse::<u16>().ok()).is_some() {
        return true;
    }
    // Exact match to `ohf_phy::deep_snr::OHFD_POTA_TOP12_ENTITIES` (ISO-3166 POTA prefixes).
    const TOP12: &[&str] = &[
        "CA", "GB", "DE", "AU", "JP", "FR", "IT", "ES", "PL", "NL", "SE", "NZ",
    ];
    if let Some((prefix, num_s)) = up.split_once('-') {
        if let Ok(_num) = num_s.parse::<u16>() {
            return prefix == "US" || prefix == "K" || TOP12.contains(&prefix);
        }
    }
    false
}

/// One waiting caller (Activator mode) or active activator (Hunter mode) in the 4-slot queue.
#[derive(Debug, Clone, PartialEq)]
pub struct PileupEntry {
    pub call: String,
    pub carrier_hz: f32,
    pub snr_db: f32,
    pub their_snr_db: Option<i32>,
    pub grid: String,
    pub sig: String,
    pub sig_info: String,
    pub stage: String,
    pub rec_gear: String,
    pub last_heard: DateTime<Utc>,
    pub addressed_to_us: bool,
    pub is_dupe: bool,
    pub message_preview: String,
}

/// Live Quick-ACK transmission state for the currently worked station.
#[derive(Debug, Clone, PartialEq)]
pub enum FastQsoAckPhase {
    Idle,
    Submitting,
    Queued {
        seq: u16,
    },
    Transmitting {
        seq: u16,
    },
    WaitingAck {
        seq: u16,
        attempt: u8,
        max_attempts: u8,
    },
    Acked {
        seq: u16,
        snr_db: Option<f32>,
        evm_db: Option<f32>,
        rec_gear: Option<String>,
    },
    NoAck {
        seq: u16,
    },
    Failed {
        reason: String,
    },
}

impl FastQsoAckPhase {
    /// True while a Fast-QSO burst is actively submitting, queued, transmitting, or awaiting an
    /// automatic L2 `SACK` / Chase `rv=3` retry (so starting another TX would abandon it).
    pub const fn is_in_flight(&self) -> bool {
        matches!(
            self,
            Self::Submitting
                | Self::Queued { .. }
                | Self::Transmitting { .. }
                | Self::WaitingAck { .. }
        )
    }

    pub fn short_label(&self) -> String {
        match self {
            Self::Idle => "Idle".to_owned(),
            Self::Submitting => "Sending...".to_owned(),
            Self::Queued { seq } => format!("Queued #{seq}"),
            Self::Transmitting { seq } => format!("TX #{seq}"),
            Self::WaitingAck {
                attempt,
                max_attempts,
                ..
            } => {
                if *attempt > 1 {
                    format!("Chase RV3 {attempt}/{max_attempts}...")
                } else {
                    "Waiting ACK...".to_owned()
                }
            }
            Self::Acked { snr_db, .. } => match snr_db {
                Some(s) => format!("ACKed ({s:+.0} dB)"),
                None => "ACKed".to_owned(),
            },
            Self::NoAck { .. } => "No ACK".to_owned(),
            Self::Failed { reason } => format!("Failed: {reason}"),
        }
    }
}

/// Tracks the currently active 2-turn Fast-QSO exchange.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveFastQso {
    pub submit_id: u64,
    pub peer_call: String,
    pub carrier_hz: f32,
    pub gear: String,
    pub stage: String,
    pub tx_seq: Option<u16>,
    pub submit_epoch: u64,
    pub ack_requested: bool,
    pub max_retries: u8,
    pub phase: FastQsoAckPhase,
    pub rst_sent: String,
    pub rst_rcvd: String,
    pub their_grid: String,
    pub their_sig: String,
    pub their_sig_info: String,
    pub tu_prev_call: Option<String>,
    pub auto_logged: bool,
    pub started_utc: DateTime<Utc>,
}

/// Live activation progress summary computed from `qso_log` for the current UTC day.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivationStats {
    pub unique_calls_today: usize,
    pub total_qsos_today: usize,
    pub target_qsos: usize,
    pub activated: bool,
    pub p2p_count: usize,
}

/// Live Fast-QSO state stored inside `AppState`.
#[derive(Debug, Clone, Default)]
pub struct PotaQsoState {
    pub pileup: VecDeque<PileupEntry>,
    pub active: Option<ActiveFastQso>,
    /// Most recent auto-logged QSO entry (supports 1-click Undo across GUI & TUI).
    pub last_auto_logged: Option<QsoLogEntry>,
    /// Last `OHFD30` self-spot timestamp (UTC) for operator feedback.
    pub last_spot_utc: Option<DateTime<Utc>>,
    pub last_spot_summary: String,
    /// Hunter anti-spam queue standby tracking (armed after Turn-1 SACK or classic TX).
    pub hunter_standby_peer: String,
    pub hunter_standby_started: Option<std::time::Instant>,
    pub hunter_standby_until: Option<std::time::Instant>,
    pub hunter_standby_working_other: Option<String>,
    pub hunter_early_unlock_reason: Option<String>,
    /// True in Hunter Quick-ACK OFF (3-turn) mode after receiving Activator's `EXCH` reply,
    /// signaling the UI to highlight `Next -> RR73`.
    pub hunter_awaiting_rr73_for: String,
    /// Activator short cooldown when Quick-ACK is OFF (cleared on any RX from active peer).
    pub activator_cooldown_until: Option<std::time::Instant>,
    /// Callsign of the most recently completed Fast-QSO (for explicit Logged vs Dupe feedback).
    pub last_completed_call: String,
    /// True when the most recently completed Fast-QSO skipped auto-log because it was a dupe.
    pub last_completed_was_dupe: bool,
    /// True when the most recently completed Fast-QSO was auto-logged to ADIF (false when
    /// `auto_log_on_ack` was disabled or skipped as a dupe).
    pub last_completed_auto_logged: bool,
}

impl PotaQsoState {
    /// Returns the peer callsign if a Fast-QSO burst is currently in-flight (`Submitting`,
    /// `Queued`, `Transmitting`, or `WaitingAck`).
    pub fn in_flight_peer(&self) -> Option<&str> {
        self.active
            .as_ref()
            .filter(|a| a.phase.is_in_flight())
            .map(|a| a.peer_call.as_str())
    }

    pub fn clear_completed(&mut self) {
        self.last_completed_call.clear();
        self.last_completed_was_dupe = false;
        self.last_completed_auto_logged = false;
    }

    pub fn clear_hunter_standby(&mut self) {
        self.hunter_standby_peer.clear();
        self.hunter_standby_started = None;
        self.hunter_standby_until = None;
        self.hunter_standby_working_other = None;
        self.hunter_early_unlock_reason = None;
        self.hunter_awaiting_rr73_for.clear();
    }

    pub fn hunter_cooldown_remaining_sec(&self, peer_call: &str, now: std::time::Instant) -> u64 {
        if self.hunter_standby_peer.is_empty()
            || !same_station_callsign(&self.hunter_standby_peer, peer_call)
        {
            return 0;
        }
        let Some(until) = self.hunter_standby_until else {
            return 0;
        };
        if until <= now {
            0
        } else {
            until.saturating_duration_since(now).as_secs().max(1)
        }
    }

    pub fn hunter_standby_elapsed_sec(
        &self,
        peer_call: &str,
        now: std::time::Instant,
    ) -> Option<u64> {
        if self.hunter_standby_peer.is_empty()
            || !same_station_callsign(&self.hunter_standby_peer, peer_call)
        {
            return None;
        }
        self.hunter_standby_started
            .map(|t| now.saturating_duration_since(t).as_secs())
    }

    pub fn activator_cooldown_remaining_sec(&self, now: std::time::Instant) -> u64 {
        let Some(until) = self.activator_cooldown_until else {
            return 0;
        };
        if until <= now {
            0
        } else {
            until.saturating_duration_since(now).as_secs().max(1)
        }
    }

    pub fn upsert_pileup(&mut self, entry: PileupEntry) {
        if let Some(pos) = self
            .pileup
            .iter()
            .position(|e| same_station_callsign(&e.call, &entry.call))
        {
            self.pileup.remove(pos);
        }
        self.pileup.push_front(entry);
        while self.pileup.len() > MAX_PILEUP_QUEUE {
            self.pileup.pop_back();
        }
    }

    pub fn remove_from_pileup(&mut self, call: &str) {
        self.pileup.retain(|e| !same_station_callsign(&e.call, call));
    }

    pub fn next_pileup_excluding(&self, exclude_call: &str) -> Option<&PileupEntry> {
        self.pileup
            .iter()
            .find(|e| !same_station_callsign(&e.call, exclude_call) && !e.is_dupe)
            .or_else(|| {
                self.pileup
                    .iter()
                    .find(|e| !same_station_callsign(&e.call, exclude_call))
            })
    }

    pub fn refresh_dupes(
        &mut self,
        qso_log: &[QsoLogEntry],
        current_band: &str,
        current_my_ref: &str,
        today_utc: NaiveDate,
    ) {
        for item in &mut self.pileup {
            item.is_dupe = is_dupe_qso_with_peer_ref(
                qso_log,
                &item.call,
                current_band,
                current_my_ref,
                &item.sig_info,
                today_utc,
            );
        }
    }
}

/// Visual state for one step in the guided Rapid QSO progression bar (shared across GUI & TUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QsoStepState {
    Done,
    Active,
    Waiting,
    Error,
    Upcoming,
}

/// Single step in the 4-step Rapid QSO progression strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsoProgressStep {
    pub title: &'static str,
    pub subtitle: String,
    pub state: QsoStepState,
}

/// Primary recommended operator action for button highlighting across GUI & TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FastQsoNextAction {
    CallCq,
    PickStation,
    SendExchange,
    SendTuNext,
    SendRr73,
    Wait,
}

/// Snapshot of guided Rapid QSO progression computed purely from shared `ohf-app` state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastQsoGuidance {
    pub steps: [QsoProgressStep; 4],
    pub next_action: FastQsoNextAction,
    pub coach_hint: String,
    pub status_pill: Option<(String, QsoStepState)>,
    pub hunter_cooldown_sec: u64,
    pub activator_cooldown_sec: u64,
    pub preferred_next_call: Option<String>,
}

impl FastQsoGuidance {
    /// Compact, keyboard-oriented summary (`<= 76` chars) for 80x24 TUI rendering so status
    /// and key hints never clip and mouse-only wording ("Click ...") never appears in `ohf-tui`.
    pub fn tui_compact_line(&self, role: FieldQsoRole, qack: bool) -> (String, QsoStepState) {
        if let Some((pill, st)) = &self.status_pill {
            let tail = match self.next_action {
                FastQsoNextAction::SendTuNext => match &self.preferred_next_call {
                    Some(nc) => format!(" | [t] TU+Next {nc}"),
                    None => " | [t] TU+Next".into(),
                },
                FastQsoNextAction::CallCq => " | [c] CQ [a] AutoCQ".into(),
                FastQsoNextAction::SendRr73 => " | [r] RR73".into(),
                FastQsoNextAction::SendExchange => {
                    if role == FieldQsoRole::Hunter {
                        " | [w] Re-Call".into()
                    } else {
                        " | [w] Retry".into()
                    }
                }
                FastQsoNextAction::PickStation => " | [w] Work [x] Dismiss".into(),
                FastQsoNextAction::Wait => {
                    if self.hunter_cooldown_sec > 0 {
                        format!(" | Wait {}s", self.hunter_cooldown_sec)
                    } else if self.activator_cooldown_sec > 0 {
                        format!(" | Wait {}s", self.activator_cooldown_sec)
                    } else {
                        String::new()
                    }
                }
            };
            let max_pill = 76usize.saturating_sub(tail.chars().count());
            let short_pill = if pill.chars().count() > max_pill {
                if max_pill > 1 {
                    let mut s: String = pill.chars().take(max_pill - 1).collect();
                    s.push('…');
                    s
                } else {
                    pill.chars().take(max_pill).collect()
                }
            } else {
                pill.clone()
            };
            return (format!("{short_pill}{tail}"), *st);
        }

        match self.next_action {
            FastQsoNextAction::CallCq => (
                "▶ [c] CQ  [a] AutoCQ  [p] Spot  [g] Gear  [u] Undo".into(),
                QsoStepState::Active,
            ),
            FastQsoNextAction::PickStation => {
                if role == FieldQsoRole::Hunter {
                    (
                        "▶ [w] Call Activator  [x] Dismiss  [g] Gear  [u] Undo".into(),
                        QsoStepState::Active,
                    )
                } else {
                    (
                        "▶ [w] Work caller  [x] Dismiss  [c] CQ  [g] Gear".into(),
                        QsoStepState::Active,
                    )
                }
            }
            FastQsoNextAction::SendExchange => {
                if role == FieldQsoRole::Hunter {
                    (
                        if qack {
                            "▶ [w] Call (EXCH+ACK)  [x] Dismiss  [g] Gear".into()
                        } else {
                            "▶ [w] Call (EXCH)  [x] Dismiss  [g] Gear".into()
                        },
                        QsoStepState::Active,
                    )
                } else {
                    (
                        if qack {
                            "▶ [w] EXCH+73 (ACK)  [t] TU+Next  [x] Dismiss".into()
                        } else {
                            "▶ [w] Send EXCH  [r] RR73  [t] TU+Next".into()
                        },
                        QsoStepState::Active,
                    )
                }
            }
            FastQsoNextAction::SendTuNext => {
                let next_s = self
                    .preferred_next_call
                    .as_deref()
                    .map(|c| format!(" ({c})"))
                    .unwrap_or_default();
                (
                    format!("▶ [t] TU+Next{next_s}  [c] CQ  [u] Undo"),
                    QsoStepState::Active,
                )
            }
            FastQsoNextAction::SendRr73 => (
                "▶ [r] Send RR73 (confirm & log)  [u] Undo".into(),
                QsoStepState::Active,
            ),
            FastQsoNextAction::Wait => (
                "● Waiting...  [a] Stop AutoCQ  [x] Dismiss".into(),
                QsoStepState::Waiting,
            ),
        }
    }
}

/// Compute the guided 4-step Rapid QSO progression, next highlighted button, status pill, and
/// plain-English coach hint for both `ohf-gui` and `ohf-tui` (zero duplicated frontend logic).
#[allow(clippy::too_many_arguments)]
pub fn compute_fast_qso_guidance(
    cfg: &PotaQsoConfig,
    pota: &PotaQsoState,
    selected_call: &str,
    auto_cq_active: bool,
    auto_cq_sent: u32,
    auto_cq_next_sec: u64,
    now: std::time::Instant,
) -> FastQsoGuidance {
    let qack = cfg.effective_quick_ack();
    let sel_trim = selected_call.trim();
    let active_peer = pota
        .active
        .as_ref()
        .map(|a| a.peer_call.as_str())
        .unwrap_or("");
    let eff_peer = if !sel_trim.is_empty() {
        sel_trim
    } else {
        active_peer
    };
    let active_matches_sel = pota
        .active
        .as_ref()
        .is_some_and(|a| eff_peer.is_empty() || same_station_callsign(&a.peer_call, eff_peer));
    let aq = if active_matches_sel {
        pota.active.as_ref()
    } else {
        None
    };

    let eff_role = cfg.effective_role();
    let hunter_cd = if eff_role == FieldQsoRole::Hunter && !eff_peer.is_empty() {
        pota.hunter_cooldown_remaining_sec(eff_peer, now)
    } else {
        0
    };
    let act_cd = if eff_role == FieldQsoRole::Activator && !qack {
        pota.activator_cooldown_remaining_sec(now)
    } else {
        0
    };
    let preferred_next_call = if !eff_peer.is_empty() {
        pota.next_pileup_excluding(eff_peer).map(|e| e.call.clone())
    } else {
        pota.pileup
            .iter()
            .find(|e| !e.is_dupe)
            .or_else(|| pota.pileup.front())
            .map(|e| e.call.clone())
    };

    let completed_matches = !pota.last_completed_call.is_empty()
        && (eff_peer.is_empty()
            || same_station_callsign(&pota.last_completed_call, eff_peer));

    let fmt_mmss = |secs: u64| format!("{}:{:02}", secs / 60, secs % 60);

    match eff_role {
        FieldQsoRole::Activator => {
            let cq_sub = if auto_cq_active {
                format!("Auto-CQ #{auto_cq_sent} · next {auto_cq_next_sec}s")
            } else {
                "Announce park on slot".to_owned()
            };
            let mut steps = if qack {
                [
                    QsoProgressStep {
                        title: "1. Call CQ",
                        subtitle: cq_sub,
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "2. Pick Caller",
                        subtitle: "Report already decoded".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "3. Send EXCH + 73",
                        subtitle: "1 burst + ACK_REQ".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "4. Auto-SACK & Log",
                        subtitle: "TU+Next or CQ again".into(),
                        state: QsoStepState::Upcoming,
                    },
                ]
            } else {
                [
                    QsoProgressStep {
                        title: "1. Call CQ",
                        subtitle: cq_sub,
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "2. Pick Caller",
                        subtitle: "Select from pileup".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "3. Send EXCH",
                        subtitle: "Wait for Hunter RR73".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "4. Copy RR73 & Log",
                        subtitle: "TU+Next or CQ again".into(),
                        state: QsoStepState::Upcoming,
                    },
                ]
            };

            // Determine phase for Activator
            if let Some(a) = aq {
                match &a.phase {
                    FastQsoAckPhase::Submitting
                    | FastQsoAckPhase::Queued { .. }
                    | FastQsoAckPhase::Transmitting { .. }
                    | FastQsoAckPhase::WaitingAck { .. } => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Done;
                        steps[2].state = QsoStepState::Done;
                        steps[3].state = QsoStepState::Waiting;
                        let pill = format!(
                            "{} {} ({}) {}",
                            a.peer_call,
                            a.stage,
                            a.gear,
                            a.phase.short_label()
                        );
                        let hint = if qack {
                            format!(
                                "Waiting for {}'s automatic L2 SACK (auto Chase RV3 retry if faded).",
                                a.peer_call
                            )
                        } else {
                            format!("Transmitting {} to {}...", a.stage, a.peer_call)
                        };
                        return FastQsoGuidance {
                            steps,
                            next_action: FastQsoNextAction::Wait,
                            coach_hint: hint,
                            status_pill: Some((pill, QsoStepState::Waiting)),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: act_cd,
                            preferred_next_call,
                        };
                    }
                    FastQsoAckPhase::NoAck { .. } | FastQsoAckPhase::Failed { .. } => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Done;
                        steps[2].state = QsoStepState::Error;
                        steps[3].state = QsoStepState::Upcoming;
                        let pill = format!(
                            "{} Not copied ({})",
                            a.peer_call,
                            a.phase.short_label()
                        );
                        return FastQsoGuidance {
                            steps,
                            next_action: FastQsoNextAction::SendExchange,
                            coach_hint: format!(
                                "{} did not ACK — click EXCH + 73 to retry, or pick another caller / Clear.",
                                a.peer_call
                            ),
                            status_pill: Some((pill, QsoStepState::Error)),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: 0,
                            preferred_next_call,
                        };
                    }
                    FastQsoAckPhase::Acked { .. } => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Done;
                        steps[2].state = QsoStepState::Done;
                        steps[3].state = QsoStepState::Done;
                        let is_dupe_done = completed_matches && pota.last_completed_was_dupe;
                        let is_auto_logged = a.auto_logged
                            || (completed_matches && pota.last_completed_auto_logged);
                        let pill = if is_dupe_done {
                            format!("✓ {} QSO Complete · Dupe (already logged today)", a.peer_call)
                        } else if is_auto_logged {
                            format!("✓ {} QSO Complete · Auto-Logged!", a.peer_call)
                        } else if completed_matches {
                            format!("✓ {} QSO Complete · click Log ADIF", a.peer_call)
                        } else {
                            format!("✓ {} ACKed ({})", a.peer_call, a.gear)
                        };
                        let (next_action, hint) = if let Some(next_c) = &preferred_next_call {
                            (
                                FastQsoNextAction::SendTuNext,
                                format!(
                                    "QSO Complete! Click TU + Next ({next_c}) to thank {} and answer {next_c} in 1 burst.",
                                    a.peer_call
                                ),
                            )
                        } else {
                            (
                                FastQsoNextAction::CallCq,
                                if qack {
                                    "QSO Complete! Pileup is empty — click CQ (or Auto-CQ) for the next caller.".into()
                                } else {
                                    "QSO Complete! Click optional RR73 or CQ for the next caller.".into()
                                },
                            )
                        };
                        return FastQsoGuidance {
                            steps,
                            next_action,
                            coach_hint: hint,
                            status_pill: Some((pill, QsoStepState::Done)),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: 0,
                            preferred_next_call,
                        };
                    }
                    FastQsoAckPhase::Idle if !qack && act_cd > 0 => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Done;
                        steps[2].state = QsoStepState::Done;
                        steps[3].state = QsoStepState::Waiting;
                        return FastQsoGuidance {
                            steps,
                            next_action: FastQsoNextAction::Wait,
                            coach_hint: format!(
                                "Waiting for {}'s RR73 (retry unlocks in {act_cd}s or on reply).",
                                a.peer_call
                            ),
                            status_pill: Some((
                                format!("Waiting for {} RR73 ({act_cd}s)...", a.peer_call),
                                QsoStepState::Waiting,
                            )),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: act_cd,
                            preferred_next_call,
                        };
                    }
                    FastQsoAckPhase::Idle => {}
                }
            }

            if completed_matches {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Done;
                steps[2].state = QsoStepState::Done;
                steps[3].state = QsoStepState::Done;
                let pill = if pota.last_completed_was_dupe {
                    format!(
                        "✓ {} QSO Complete · Dupe (already logged today)",
                        pota.last_completed_call
                    )
                } else if pota.last_completed_auto_logged {
                    format!("✓ {} QSO Complete · Auto-Logged!", pota.last_completed_call)
                } else {
                    format!(
                        "✓ {} QSO Complete · click Log ADIF",
                        pota.last_completed_call
                    )
                };
                let (next_action, hint) = if let Some(next_c) = &preferred_next_call {
                    (
                        FastQsoNextAction::SendTuNext,
                        format!(
                            "QSO Complete! Click TU + Next ({next_c}) to answer the next caller in 1 burst."
                        ),
                    )
                } else {
                    (
                        FastQsoNextAction::CallCq,
                        "QSO Complete! Pileup is empty — click CQ (or Auto-CQ) for the next caller."
                            .into(),
                    )
                };
                return FastQsoGuidance {
                    steps,
                    next_action,
                    coach_hint: hint,
                    status_pill: Some((pill, QsoStepState::Done)),
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            if !sel_trim.is_empty() {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Done;
                steps[2].state = QsoStepState::Active;
                let hint = if qack {
                    format!(
                        "Next: Click EXCH + 73 (ACK) to answer {sel_trim} (their modem auto-SACKs to complete)."
                    )
                } else {
                    format!("Next: Click EXCH to send your report to {sel_trim}.")
                };
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::SendExchange,
                    coach_hint: hint,
                    status_pill: None,
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: act_cd,
                    preferred_next_call,
                };
            }

            if !pota.pileup.is_empty() {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Active;
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::PickStation,
                    coach_hint: format!(
                        "Next: Click Work on a caller in the Narrow Pileup Queue ({} waiting; × to dismiss dupes).",
                        pota.pileup.len()
                    ),
                    status_pill: None,
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            if auto_cq_active {
                steps[0].state = QsoStepState::Waiting;
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::Wait,
                    coach_hint: format!(
                        "Auto-CQ active (#{auto_cq_sent} sent, next in {auto_cq_next_sec}s) — stops automatically when a Hunter replies."
                    ),
                    status_pill: Some((
                        format!("Auto-CQ #{auto_cq_sent} · next {auto_cq_next_sec}s"),
                        QsoStepState::Waiting,
                    )),
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            steps[0].state = QsoStepState::Active;
            FastQsoGuidance {
                steps,
                next_action: FastQsoNextAction::CallCq,
                coach_hint:
                    "Next: Click CQ (or Auto-CQ) to announce your park on the active slot."
                        .into(),
                status_pill: None,
                hunter_cooldown_sec: 0,
                activator_cooldown_sec: 0,
                preferred_next_call,
            }
        }
        FieldQsoRole::Hunter => {
            let mut steps = if qack {
                [
                    QsoProgressStep {
                        title: "1. Select Activator",
                        subtitle: "Loads slot (no TX)".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "2. Call (EXCH+ACK)",
                        subtitle: "1 click when clear".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "3. Stand By in Queue",
                        subtitle: "Copied — wait turn".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "4. Auto-SACK & Log",
                        subtitle: "QSO Complete — Done!".into(),
                        state: QsoStepState::Upcoming,
                    },
                ]
            } else {
                [
                    QsoProgressStep {
                        title: "1. Select Activator",
                        subtitle: "Loads slot (no TX)".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "2. Call (EXCH)",
                        subtitle: "25s anti-spam guard".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "3. Copy EXCH -> RR73",
                        subtitle: "Confirm & log".into(),
                        state: QsoStepState::Upcoming,
                    },
                    QsoProgressStep {
                        title: "4. Logged ✓",
                        subtitle: "QSO Complete".into(),
                        state: QsoStepState::Upcoming,
                    },
                ]
            };

            // 1. QSO Complete (Auto-Logged or Dupe)
            if completed_matches {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Done;
                steps[2].state = QsoStepState::Done;
                steps[3].state = QsoStepState::Done;
                let pill = if pota.last_completed_was_dupe {
                    format!(
                        "✓ {} QSO Complete · Dupe (already logged today)",
                        pota.last_completed_call
                    )
                } else if pota.last_completed_auto_logged {
                    format!("✓ {} QSO Complete · Auto-Logged!", pota.last_completed_call)
                } else {
                    format!(
                        "✓ {} QSO Complete · click Log ADIF",
                        pota.last_completed_call
                    )
                };
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::PickStation,
                    coach_hint: if !pota.last_completed_was_dupe && !pota.last_completed_auto_logged
                    {
                        "QSO Complete! Auto-Log is off — click Log ADIF to save, or select another Activator.".into()
                    } else if qack {
                        "QSO Complete! Your modem auto-SACKed and logged the contact — no extra RR73 needed.".into()
                    } else {
                        "QSO Complete! Ready to select another Activator.".into()
                    },
                    status_pill: Some((pill, QsoStepState::Done)),
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            // 2. Classic 3-turn Hunter awaiting RR73 after receiving Activator's EXCH
            if !qack
                && !pota.hunter_awaiting_rr73_for.is_empty()
                && (eff_peer.is_empty()
                    || same_station_callsign(&pota.hunter_awaiting_rr73_for, eff_peer))
            {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Done;
                steps[2].state = QsoStepState::Active;
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::SendRr73,
                    coach_hint: format!(
                        "Activator {} sent their report — click RR73 to confirm and log.",
                        pota.hunter_awaiting_rr73_for
                    ),
                    status_pill: Some((
                        format!("{} report received — send RR73", pota.hunter_awaiting_rr73_for),
                        QsoStepState::Active,
                    )),
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            // 3. Active TX / Waiting Turn-1 SACK / No-ACK
            if let Some(a) = aq {
                match &a.phase {
                    FastQsoAckPhase::Submitting
                    | FastQsoAckPhase::Queued { .. }
                    | FastQsoAckPhase::Transmitting { .. }
                    | FastQsoAckPhase::WaitingAck { .. } => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Waiting;
                        return FastQsoGuidance {
                            steps,
                            next_action: FastQsoNextAction::Wait,
                            coach_hint: if qack {
                                format!(
                                    "Calling {} — waiting for their automatic L2 SACK...",
                                    a.peer_call
                                )
                            } else {
                                format!("Transmitting call to {}...", a.peer_call)
                            },
                            status_pill: Some((
                                format!("{} {} ({}) {}", a.peer_call, a.stage, a.gear, a.phase.short_label()),
                                QsoStepState::Waiting,
                            )),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: 0,
                            preferred_next_call,
                        };
                    }
                    FastQsoAckPhase::NoAck { .. } | FastQsoAckPhase::Failed { .. } => {
                        steps[0].state = QsoStepState::Done;
                        steps[1].state = QsoStepState::Error;
                        return FastQsoGuidance {
                            steps,
                            next_action: FastQsoNextAction::SendExchange,
                            coach_hint: format!(
                                "{} did not copy your call (No ACK) — wait for a clear gap or open slot, then click Re-Call.",
                                a.peer_call
                            ),
                            status_pill: Some((
                                format!("✗ {} Not copied ({}) — ready to retry", a.peer_call, a.phase.short_label()),
                                QsoStepState::Error,
                            )),
                            hunter_cooldown_sec: 0,
                            activator_cooldown_sec: 0,
                            preferred_next_call,
                        };
                    }
                    _ => {}
                }
            }

            // 4. Hunter In-Queue Standby (post-SACK 60s or classic 25s)
            if !eff_peer.is_empty()
                && !pota.hunter_standby_peer.is_empty()
                && same_station_callsign(&pota.hunter_standby_peer, eff_peer)
            {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Done;
                if hunter_cd > 0 {
                    steps[2].state = QsoStepState::Waiting;
                    let elapsed = pota
                        .hunter_standby_elapsed_sec(eff_peer, now)
                        .unwrap_or(0);
                    let working_tail = pota
                        .hunter_standby_working_other
                        .as_deref()
                        .map(|other| format!(" · {eff_peer} working {other}"))
                        .unwrap_or_default();
                    let pill = format!(
                        "✓ {} {eff_peer} · Stand by ({}){working_tail}",
                        if qack { "Copied by" } else { "Called" },
                        fmt_mmss(elapsed)
                    );
                    let hint = if let Some(other) = &pota.hunter_standby_working_other {
                        format!(
                            "{eff_peer} is working {other} — stand by, you are already in their queue (re-call unlocks in {hunter_cd}s or on fresh CQ)."
                        )
                    } else if qack {
                        format!(
                            "Stand by — you are in {eff_peer}'s pileup queue. Do not spam Call (re-call unlocks in {hunter_cd}s, or immediately if they call CQ again)."
                        )
                    } else {
                        format!(
                            "Waiting for {eff_peer}'s reply (re-call unlocks in {hunter_cd}s or on fresh CQ)."
                        )
                    };
                    return FastQsoGuidance {
                        steps,
                        next_action: FastQsoNextAction::Wait,
                        coach_hint: hint,
                        status_pill: Some((pill, QsoStepState::Waiting)),
                        hunter_cooldown_sec: hunter_cd,
                        activator_cooldown_sec: 0,
                        preferred_next_call,
                    };
                } else {
                    steps[2].state = QsoStepState::Active;
                    let why = pota
                        .hunter_early_unlock_reason
                        .as_deref()
                        .unwrap_or(if qack {
                            "No reply after 60s"
                        } else {
                            "No reply after 25s"
                        });
                    return FastQsoGuidance {
                        steps,
                        next_action: FastQsoNextAction::SendExchange,
                        coach_hint: format!(
                            "{why} — Re-Call is unlocked if you want to try {eff_peer} again."
                        ),
                        status_pill: Some((
                            format!("↻ {why} — Re-Call unlocked"),
                            QsoStepState::Active,
                        )),
                        hunter_cooldown_sec: 0,
                        activator_cooldown_sec: 0,
                        preferred_next_call,
                    };
                }
            }

            // 5. Activator selected — ready to Call
            if !sel_trim.is_empty() {
                steps[0].state = QsoStepState::Done;
                steps[1].state = QsoStepState::Active;
                return FastQsoGuidance {
                    steps,
                    next_action: FastQsoNextAction::SendExchange,
                    coach_hint: format!(
                        "Next: Click Call ({}) when ready to call {sel_trim}.",
                        if qack { "EXCH + ACK" } else { "EXCH" }
                    ),
                    status_pill: None,
                    hunter_cooldown_sec: 0,
                    activator_cooldown_sec: 0,
                    preferred_next_call,
                };
            }

            // 6. Idle — waiting to pick an Activator
            steps[0].state = QsoStepState::Active;
            FastQsoGuidance {
                steps,
                next_action: FastQsoNextAction::PickStation,
                coach_hint: if pota.pileup.is_empty() {
                    "Listening across S1–S4 for Activator CQs...".into()
                } else {
                    "Next: Click Select on an Activator below (loads call, ref, SNR & slot without TX).".into()
                },
                status_pill: None,
                hunter_cooldown_sec: 0,
                activator_cooldown_sec: 0,
                preferred_next_call,
            }
        }
    }
}

/// POTA/SOTA standard duplicate check: same base callsign, same band (when known), same UTC date,
/// same `my_sig_info` park/summit ref (when set, so rovers moving parks never see false dupes),
/// and P2P/S2S peer-rover aware (when both logged and incoming `their_sig_info` are non-empty and
/// differ, a rover calling from a new park/summit is a fresh valid P2P/S2S QSO, not a dupe).
pub fn is_dupe_qso_with_peer_ref(
    qso_log: &[QsoLogEntry],
    call: &str,
    current_band: &str,
    current_my_ref: &str,
    their_sig_info: &str,
    today_utc: NaiveDate,
) -> bool {
    if base_callsign(call).is_empty() {
        return false;
    }
    let my_ref = current_my_ref.trim();
    let peer_ref = their_sig_info.trim();
    qso_log.iter().any(|e| {
        if !same_base_callsign(&e.call, call) || e.utc.date_naive() != today_utc {
            return false;
        }
        if !my_ref.is_empty() && !e.my_sig_info.trim().eq_ignore_ascii_case(my_ref) {
            return false;
        }
        let logged_peer_ref = e.sig_info.trim();
        if !peer_ref.is_empty()
            && !logged_peer_ref.is_empty()
            && !logged_peer_ref.eq_ignore_ascii_case(peer_ref)
        {
            return false;
        }
        if current_band.is_empty() {
            return true;
        }
        match e.freq_hz.and_then(amateur_band_for_freq_hz) {
            Some(b) => b.eq_ignore_ascii_case(current_band),
            None => true,
        }
    })
}

/// POTA/SOTA standard duplicate check without a peer park/summit ref.
pub fn is_dupe_qso(
    qso_log: &[QsoLogEntry],
    call: &str,
    current_band: &str,
    current_my_ref: &str,
    today_utc: NaiveDate,
) -> bool {
    is_dupe_qso_with_peer_ref(qso_log, call, current_band, current_my_ref, "", today_utc)
}

/// Compute today's UTC activation progress.
///
/// - When `my_ref` is non-empty, ONLY QSOs logged with matching `my_sig_info` count (earlier
///   home/casual QSOs with empty `my_sig_info` never inflate a park or summit count).
/// - POTA counts unique `(base_call, band, submode)` (matching POTA multi-band credit rules);
///   SOTA counts unique `base_call`.
/// - `p2p_count` counts same-program park-to-park / summit-to-summit QSOs (`my_sig == sig`).
pub fn compute_activation_stats(
    qso_log: &[QsoLogEntry],
    cfg: &PotaQsoConfig,
    today_utc: NaiveDate,
) -> ActivationStats {
    let eff_role = cfg.effective_role();
    let target = if eff_role == FieldQsoRole::Activator {
        cfg.mode.activation_target()
    } else {
        0
    };
    let my_ref = cfg.effective_my_sig_info();
    // An Activator in POTA/SOTA must configure My Ref before home/casual QSOs count toward a
    // park or summit activation target.
    if eff_role == FieldQsoRole::Activator && target > 0 && my_ref.is_empty() {
        return ActivationStats {
            unique_calls_today: 0,
            total_qsos_today: 0,
            target_qsos: target,
            activated: false,
            p2p_count: 0,
        };
    }
    let mut unique_keys = BTreeSet::<String>::new();
    let mut total = 0usize;
    let mut p2p = 0usize;
    for e in qso_log {
        if e.utc.date_naive() != today_utc {
            continue;
        }
        if !my_ref.is_empty() && !e.my_sig_info.trim().eq_ignore_ascii_case(&my_ref) {
            continue;
        }
        total += 1;
        let base = base_callsign(&e.call).to_ascii_uppercase();
        let key = if cfg.mode == FieldQsoMode::Pota {
            let band = e
                .freq_hz
                .and_then(amateur_band_for_freq_hz)
                .unwrap_or("");
            format!("{base}|{band}|{}", e.submode.trim().to_ascii_uppercase())
        } else {
            base
        };
        unique_keys.insert(key);
        if !e.my_sig.trim().is_empty()
            && !e.my_sig_info.trim().is_empty()
            && !e.sig.trim().is_empty()
            && !e.sig_info.trim().is_empty()
            && e.my_sig.trim().eq_ignore_ascii_case(e.sig.trim())
        {
            p2p += 1;
        }
    }
    let unique_calls_today = unique_keys.len();
    ActivationStats {
        unique_calls_today,
        total_qsos_today: total,
        target_qsos: target,
        activated: target > 0 && unique_calls_today >= target,
        p2p_count: p2p,
    }
}

/// Format an operator-friendly CQ preview for Field / POTA / SOTA / Contest mode.
pub fn format_field_cq_text(
    cfg: &PotaQsoConfig,
    casual_cq_template: &str,
    my_call: &str,
    my_grid: &str,
) -> String {
    let call = my_call.trim().to_ascii_uppercase();
    let grid = my_grid.trim().to_ascii_uppercase();
    let my_ref = cfg.my_ref.trim().to_ascii_uppercase();
    match cfg.mode {
        FieldQsoMode::Casual => crate::format_rapid_qso_cq(casual_cq_template, &call, &grid),
        FieldQsoMode::Pota => {
            let mut parts = vec!["CQ POTA".to_owned()];
            if !my_ref.is_empty() {
                parts.push(my_ref);
            }
            if !call.is_empty() {
                parts.push(format!("DE {call}"));
            }
            if !grid.is_empty() {
                parts.push(grid);
            }
            parts.join(" ")
        }
        FieldQsoMode::Sota => {
            let mut parts = vec!["CQ SOTA".to_owned()];
            if !my_ref.is_empty() {
                parts.push(my_ref);
            }
            if !call.is_empty() {
                parts.push(format!("DE {call}"));
            }
            if !grid.is_empty() {
                parts.push(grid);
            }
            parts.join(" ")
        }
        FieldQsoMode::Contest => {
            let mut parts = vec!["CQ TEST".to_owned()];
            if !call.is_empty() {
                parts.push(format!("DE {call}"));
            }
            if !my_ref.is_empty() {
                parts.push(my_ref);
            } else if !grid.is_empty() {
                parts.push(grid);
            }
            parts.join(" ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qso_cbor_round_trips_compactly_and_detects_legacy_utf8() {
        let msg = QsoMessage {
            stage: "TUNEXT".into(),
            exchange: "599 CN85".into(),
            tu_call: "k7abc".into(),
            reference: "us-1234".into(),
            snr_db: Some(-4),
            rec_gear: "n0".into(),
            note: String::new(),
        };
        let wire = msg.pack_cbor();
        assert!(
            (0xA0..=0xBF).contains(&wire[0]),
            "CBOR map must start with major type 5"
        );
        assert!(
            wire.len() <= 48,
            "compact TUNEXT QSO payload should stay small, got {} B",
            wire.len()
        );
        match decode_qso_payload(&wire) {
            DecodedQsoPayload::Structured(dec) => {
                assert_eq!(dec.stage, "TUNEXT");
                assert_eq!(dec.exchange, "599 CN85");
                assert_eq!(dec.tu_call, "K7ABC");
                assert_eq!(dec.reference, "US-1234");
                assert_eq!(dec.snr_db, Some(-4));
                assert_eq!(dec.rec_gear, "N0");
            }
            other => panic!("expected Structured CBOR, got {other:?}"),
        }

        // Legacy UTF-8 text from v0.5/v0.6 clients must fall back cleanly to PlainText.
        let legacy = b"CQ POTA US-1234 DE NT7S CN85";
        assert_eq!(
            decode_qso_payload(legacy),
            DecodedQsoPayload::PlainText("CQ POTA US-1234 DE NT7S CN85".into())
        );
        assert_eq!(
            extract_activity_ref("CQ POTA US-1234 DE NT7S CN85"),
            Some(("POTA".into(), "US-1234".into()))
        );
        assert_eq!(
            extract_activity_ref("CQ SOTA W7O/WV-001 DE NT7S"),
            Some(("SOTA".into(), "W7O/WV-001".into()))
        );
    }

    #[test]
    fn auto_narrow_gear_adapts_to_peer_snr_and_rec_gear() {
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, true, Some(-5.0), None), "N1");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(-5.0), None), "G0");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(1.0), None), "N0");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(8.0), None), "N1");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(14.0), None), "N1H");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(20.0), None), "N2");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(20.0), Some("N0")), "N0");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::Auto, false, Some(20.0), Some("N5")), "N2");
        assert_eq!(select_narrow_qso_gear(NarrowQsoGear::G0, false, Some(25.0), Some("N2")), "G0");
    }

    #[test]
    fn activation_stats_and_dupe_detection_follow_pota_rules() {
        let today = Utc::now().date_naive();
        let mut cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "US-1234".into(),
            ..Default::default()
        };
        cfg.sanitize();
        let mut log = Vec::new();
        for i in 1..=10 {
            log.push(QsoLogEntry {
                call: format!("W7TST{i}"),
                utc: Utc::now(),
                freq_hz: Some(14_145_000.0),
                submode: "OHF500".into(),
                my_sig: "POTA".into(),
                my_sig_info: "US-1234".into(),
                sig: if i == 3 { "POTA".into() } else { String::new() },
                sig_info: if i == 3 { "US-9999".into() } else { String::new() },
                ..Default::default()
            });
        }
        // Home/casual QSO with empty my_sig_info must NOT count toward US-1234 activation!
        log.push(QsoLogEntry {
            call: "K7HOME".into(),
            utc: Utc::now(),
            freq_hz: Some(14_145_000.0),
            submode: "OHF500".into(),
            ..Default::default()
        });
        // Dupe on 20m at US-1234 today, NOT dupe on 40m, NOT dupe when rover moves to US-5678.
        assert!(is_dupe_qso(&log, "w7tst1", "20m", "US-1234", today));
        assert!(is_dupe_qso(&log, "W7TST1-0", "20m", "US-1234", today));
        assert!(!is_dupe_qso(&log, "w7tst1", "40m", "US-1234", today));
        assert!(!is_dupe_qso(&log, "w7tst1", "20m", "US-5678", today));
        assert!(!is_dupe_qso(&log, "K7NEW", "20m", "US-1234", today));

        let stats = compute_activation_stats(&log, &cfg, today);
        assert_eq!(stats.unique_calls_today, 10);
        assert_eq!(stats.target_qsos, 10);
        assert!(stats.activated);
        assert_eq!(stats.p2p_count, 1);

        // Grok PR #176 P2-6: Activator with blank My Ref must report 0 toward activation target
        // even when 10+ QSOs exist today (home/casual QSOs must not fake a park activation).
        let blank_ref_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: String::new(),
            ..Default::default()
        };
        let blank_stats = compute_activation_stats(&log, &blank_ref_cfg, today);
        assert_eq!(blank_stats.unique_calls_today, 0);
        assert_eq!(blank_stats.target_qsos, 10);
        assert!(!blank_stats.activated);

        // PR #179: Pileup upsert/remove keys by normalized station callsign (`-0`/`-00` stripped,
        // non-zero SSIDs `-1..=15` kept distinct so dual-rig/multi-op SSIDs coexist cleanly).
        let mut pstate = PotaQsoState::default();
        let mk_entry = |call: &str| PileupEntry {
            call: call.into(),
            carrier_hz: 1150.0,
            snr_db: 5.0,
            their_snr_db: Some(5),
            grid: "CN85".into(),
            sig: "POTA".into(),
            sig_info: "US-5678".into(),
            stage: "CALL".into(),
            rec_gear: "N1".into(),
            last_heard: Utc::now(),
            addressed_to_us: true,
            is_dupe: false,
            message_preview: String::new(),
        };
        pstate.upsert_pileup(mk_entry("K7POTA"));
        pstate.upsert_pileup(mk_entry("K7POTA-0"));
        assert_eq!(pstate.pileup.len(), 1, "bare call and -0 must deduplicate to one pileup row");
        pstate.upsert_pileup(mk_entry("K7POTA-1"));
        assert_eq!(pstate.pileup.len(), 2, "distinct non-zero SSID must keep its own pileup row");
        assert_eq!(pstate.pileup[0].call, "K7POTA-1", "latest call must be at front");
        pstate.remove_from_pileup("K7POTA");
        assert_eq!(pstate.pileup.len(), 1, "removing bare call must leave distinct -1 SSID row");
        assert_eq!(pstate.pileup[0].call, "K7POTA-1");
        pstate.remove_from_pileup("K7POTA-01");
        assert!(pstate.pileup.is_empty(), "removing normalized -01 must clear -1 row");

        // Grok PR #176 P1-2 & P3-4: Default Casual mode uses UTF-8 and Quick-ACK OFF; POTA enables both.
        let def_cfg = PotaQsoConfig::default();
        assert!(!def_cfg.effective_use_cbor());
        assert!(!def_cfg.effective_quick_ack());
        let pota_def = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            ..Default::default()
        };
        assert!(pota_def.effective_use_cbor());
        assert!(pota_def.effective_quick_ack());
    }

    #[test]
    fn ohfd_self_spot_builds_schema5_for_pota_and_refuses_unencodable_refs() {
        let cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "US-1234".into(),
            ..Default::default()
        };
        let (schema, payload, summary) =
            build_pota_ohfd_self_spot_payload(Some(14_145_000.0), 1150.0, true, &cfg)
                .expect("US-1234 Schema 5");
        assert_eq!(schema, 5);
        assert_eq!(payload["mode"], "OHF500");
        assert_eq!(payload["activity"], "US-1234");
        assert_eq!(payload["freq_hz"].as_u64(), Some(14_146_200));
        assert!(summary.contains("US-1234"));

        // Non-US ISO-3166 Top-12 POTA entity (`CA-0123`) is accepted on Schema 5.
        let ca_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "CA-0123".into(),
            ..Default::default()
        };
        let (s_ca, p_ca, _) =
            build_pota_ohfd_self_spot_payload(Some(14_145_000.0), 1150.0, true, &ca_cfg)
                .expect("CA-0123 Schema 5");
        assert_eq!(s_ca, 5);
        assert_eq!(p_ca["activity"], "CA-0123");

        // Grok PR #176 P2-5: Non-ISO-3166 POTA ref (`VE-0123`) and SOTA slash ref (`W7O/WV-001`)
        // MUST be refused with an actionable error instead of silently dropping the ref!
        let ve_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "VE-0123".into(),
            ..Default::default()
        };
        let ve_err = build_pota_ohfd_self_spot_payload(Some(14_145_000.0), 1150.0, true, &ve_cfg)
            .expect_err("VE-0123 must be refused rather than silently dropped");
        assert!(ve_err.contains("VE-0123"));

        let sota_slash = PotaQsoConfig {
            mode: FieldQsoMode::Sota,
            role: FieldQsoRole::Activator,
            my_ref: "W7O/WV-001".into(),
            ..Default::default()
        };
        let sota_err = build_pota_ohfd_self_spot_payload(Some(7_088_000.0), 1150.0, true, &sota_slash)
            .expect_err("W7O/WV-001 must be refused rather than silently dropped");
        assert!(sota_err.contains("W7O/WV-001") && sota_err.contains("SOTA#"));

        // Numeric SOTA#<id> is accepted on Schema 5.
        let sota_num = PotaQsoConfig {
            mode: FieldQsoMode::Sota,
            role: FieldQsoRole::Activator,
            my_ref: "SOTA#12345".into(),
            ..Default::default()
        };
        let (s_sn, p_sn, _) =
            build_pota_ohfd_self_spot_payload(Some(7_088_000.0), 1150.0, true, &sota_num)
                .expect("SOTA#12345 Schema 5");
        assert_eq!(s_sn, 5);
        assert_eq!(p_sn["activity"], "SOTA#12345");

        // Blank my_ref uses OHF500-S2 slot rendezvous on Schema 5, and off-grid falls back to Schema 0.
        let blank_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: String::new(),
            ..Default::default()
        };
        let (s_slot, p_slot, _) =
            build_pota_ohfd_self_spot_payload(Some(7_088_000.0), 1150.0, true, &blank_cfg)
                .expect("blank ref slot spot");
        assert_eq!(s_slot, 5);
        assert_eq!(p_slot["activity"], "OHF500-S2");

        // Out-of-segment 10m frequency with empty/Schema-5 ref falls back cleanly to Schema 0 beacon.
        let (s_oob, p_oob, _) =
            build_pota_ohfd_self_spot_payload(Some(28_250_000.0), 1150.0, true, &blank_cfg)
                .expect("off-grid Schema 0 fallback");
        assert_eq!(s_oob, 0);
        assert_eq!(p_oob["kind"], "beacon");
        assert_eq!(p_oob["tag"], "POTA");

        // No dial frequency falls back to Schema 0 beacon.
        let (s3, p3, _) = build_pota_ohfd_self_spot_payload(None, 1150.0, true, &cfg)
            .expect("no-dial Schema 0 fallback");
        assert_eq!(s3, 0);
        assert_eq!(p3["kind"], "beacon");
    }

    #[test]
    fn station_callsign_normalization_and_ssid_pileup_isolation() {
        assert_eq!(normalize_station_callsign(" nt7s-0 "), "NT7S");
        assert_eq!(normalize_station_callsign("NT7S-00"), "NT7S");
        assert_eq!(normalize_station_callsign("nt7s-01"), "NT7S-1");
        assert_eq!(normalize_station_callsign("NT7S-10"), "NT7S-10");
        assert_eq!(normalize_station_callsign("w1aw/p"), "W1AW/P");
        assert_eq!(normalize_station_callsign("ve3/nt7s-01"), "VE3/NT7S-1");
        assert!(same_station_callsign("NT7S", "nt7s-00"));
        assert!(same_station_callsign("NT7S-1", "NT7S-01"));
        assert!(!same_station_callsign("NT7S", "NT7S-1"));
        assert!(!same_station_callsign("W1AW-1", "W1AW-2"));

        let mk = |call: &str| PileupEntry {
            call: call.to_owned(),
            grid: "CN85".to_owned(),
            sig: String::new(),
            sig_info: String::new(),
            carrier_hz: 1150.0,
            snr_db: 10.0,
            their_snr_db: None,
            stage: "CQ".to_owned(),
            rec_gear: String::new(),
            last_heard: Utc::now(),
            addressed_to_us: false,
            is_dupe: false,
            message_preview: "CQ".to_owned(),
        };
        let mut st = PotaQsoState::default();
        st.upsert_pileup(mk("W1AW-1"));
        st.upsert_pileup(mk("W1AW-2"));
        assert_eq!(st.pileup.len(), 2, "distinct SSIDs must coexist in pileup");
        assert_eq!(
            st.next_pileup_excluding("W1AW-1").map(|e| e.call.as_str()),
            Some("W1AW-2")
        );
        st.upsert_pileup(mk("W1AW-01"));
        assert_eq!(st.pileup.len(), 2, "W1AW-01 deduplicates against W1AW-1");
        st.remove_from_pileup("W1AW-1");
        assert_eq!(st.pileup.len(), 1);
        assert_eq!(st.pileup[0].call, "W1AW-2");
    }

    #[test]
    fn rover_p2p_dupe_check_and_guided_qso_progression_issue_181() {
        let today = Utc::now().date_naive();
        let log = vec![QsoLogEntry {
            call: "K7ROV".into(),
            utc: Utc::now(),
            freq_hz: Some(7_046_250.0),
            submode: "OHF500".into(),
            my_sig: "POTA".into(),
            my_sig_info: "US-1234".into(),
            sig: "POTA".into(),
            sig_info: "US-5678".into(),
            ..Default::default()
        }];
        // Same park -> dupe; moved to US-9999 -> fresh valid P2P!
        assert!(is_dupe_qso_with_peer_ref(
            &log,
            "K7ROV",
            "40m",
            "US-1234",
            "US-5678",
            today
        ));
        assert!(!is_dupe_qso_with_peer_ref(
            &log,
            "K7ROV",
            "40m",
            "US-1234",
            "US-9999",
            today
        ));

        // Activator guidance: idle -> CQ, Auto-CQ -> Wait, pileup -> PickStation, done + pileup -> SendTuNext
        let now = std::time::Instant::now();
        let act_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Activator,
            my_ref: "US-1234".into(),
            ..Default::default()
        };
        let mut pota = PotaQsoState::default();
        let g0 = compute_fast_qso_guidance(&act_cfg, &pota, "", false, 0, 0, now);
        assert_eq!(g0.next_action, FastQsoNextAction::CallCq);
        assert_eq!(g0.steps[0].state, QsoStepState::Active);

        let g_acq = compute_fast_qso_guidance(&act_cfg, &pota, "", true, 2, 18, now);
        assert_eq!(g_acq.next_action, FastQsoNextAction::Wait);
        assert_eq!(g_acq.steps[0].state, QsoStepState::Waiting);

        // Hunter guidance: 60s standby -> Wait (cooldown active), early CQ unlock -> SendExchange
        let hun_cfg = PotaQsoConfig {
            mode: FieldQsoMode::Pota,
            role: FieldQsoRole::Hunter,
            ..Default::default()
        };
        pota.hunter_standby_peer = "K7POTA".into();
        pota.hunter_standby_started = Some(now);
        pota.hunter_standby_until = Some(now + std::time::Duration::from_secs(45));
        pota.hunter_standby_working_other = Some("N7XYZ".into());
        let gh_wait = compute_fast_qso_guidance(&hun_cfg, &pota, "K7POTA", false, 0, 0, now);
        assert_eq!(gh_wait.next_action, FastQsoNextAction::Wait);
        assert!(gh_wait.hunter_cooldown_sec >= 44);
        assert!(gh_wait.coach_hint.contains("N7XYZ"));

        // Early unlock on fresh CQ
        pota.hunter_standby_until = None;
        pota.hunter_early_unlock_reason = Some("K7POTA called CQ again".into());
        let gh_unlock = compute_fast_qso_guidance(&hun_cfg, &pota, "K7POTA", false, 0, 0, now);
        assert_eq!(gh_unlock.next_action, FastQsoNextAction::SendExchange);
        assert_eq!(gh_unlock.hunter_cooldown_sec, 0);
        assert!(gh_unlock.coach_hint.contains("called CQ again"));

        // Dupe completion feedback
        pota.clear_hunter_standby();
        pota.last_completed_call = "K7POTA".into();
        pota.last_completed_was_dupe = true;
        let gh_dupe = compute_fast_qso_guidance(&hun_cfg, &pota, "K7POTA", false, 0, 0, now);
        assert!(gh_dupe
            .status_pill
            .as_ref()
            .is_some_and(|(txt, st)| txt.contains("Dupe") && *st == QsoStepState::Done));

        // Auto-Log OFF completion must NOT falsely claim "Auto-Logged!"
        pota.last_completed_was_dupe = false;
        pota.last_completed_auto_logged = false;
        let gh_nolog = compute_fast_qso_guidance(&hun_cfg, &pota, "K7POTA", false, 0, 0, now);
        assert!(gh_nolog
            .status_pill
            .as_ref()
            .is_some_and(|(txt, _)| txt.contains("Log ADIF") && !txt.contains("Auto-Logged")));

        // Casual mode must never leak hidden Hunter role
        let casual_hidden_hunter = PotaQsoConfig {
            mode: FieldQsoMode::Casual,
            role: FieldQsoRole::Hunter,
            ..Default::default()
        };
        assert_eq!(casual_hidden_hunter.effective_role(), FieldQsoRole::Activator);
        let g_cas = compute_fast_qso_guidance(
            &casual_hidden_hunter,
            &PotaQsoState::default(),
            "",
            false,
            0,
            0,
            now,
        );
        assert_eq!(g_cas.next_action, FastQsoNextAction::CallCq);

        // TUI compact line stays <= 76 chars, never contains mouse-only "Click", and uses full
        // 76-char budget instead of chopping 50+ char pills at 48 chars (Grok PR #185 Low #2).
        let (tui_line, _) = g0.tui_compact_line(FieldQsoRole::Activator, true);
        assert!(tui_line.chars().count() <= 76, "too long: {tui_line}");
        assert!(!tui_line.to_ascii_lowercase().contains("click"));
        let long_pill_g = FastQsoGuidance {
            steps: g0.steps.clone(),
            next_action: FastQsoNextAction::Wait,
            coach_hint: String::new(),
            status_pill: Some((
                "✓ Copied by K7POTA · Stand by (0:15) · K7POTA working N7XYZ".into(),
                QsoStepState::Waiting,
            )),
            hunter_cooldown_sec: 0,
            activator_cooldown_sec: 0,
            preferred_next_call: None,
        };
        let (tui_long, _) = long_pill_g.tui_compact_line(FieldQsoRole::Hunter, true);
        assert!(
            tui_long.contains("working N7XYZ") && tui_long.chars().count() <= 76,
            "59-char pill with empty tail must not be truncated at 48 chars: {tui_long}"
        );

        // Grok PR #185 Medium #2: empty sig_info -> park ref IS a dupe (prevents double-count),
        // while park A -> park B rover IS a fresh P2P QSO, and POTA activation unique count stays
        // strictly unique by (call, band, submode).
        let rover_log = vec![
            QsoLogEntry {
                call: "K7ROV".into(),
                utc: Utc::now(),
                freq_hz: Some(7_046_250.0),
                submode: "OHF500".into(),
                my_sig: "POTA".into(),
                my_sig_info: "US-1234".into(),
                sig: String::new(),
                sig_info: String::new(),
                ..Default::default()
            },
            QsoLogEntry {
                call: "K7ROV".into(),
                utc: Utc::now(),
                freq_hz: Some(7_046_250.0),
                submode: "OHF500".into(),
                my_sig: "POTA".into(),
                my_sig_info: "US-1234".into(),
                sig: "POTA".into(),
                sig_info: "US-5678".into(),
                ..Default::default()
            },
            QsoLogEntry {
                call: "K7ROV".into(),
                utc: Utc::now(),
                freq_hz: Some(7_046_250.0),
                submode: "OHF500".into(),
                my_sig: "POTA".into(),
                my_sig_info: "US-1234".into(),
                sig: "POTA".into(),
                sig_info: "US-9999".into(),
                ..Default::default()
            },
        ];
        assert!(
            is_dupe_qso_with_peer_ref(&rover_log[..1], "K7ROV", "40m", "US-1234", "US-5678", today),
            "earlier QSO with empty sig_info followed by same call with park ref must be treated as dupe"
        );
        assert!(
            !is_dupe_qso_with_peer_ref(&rover_log[1..2], "K7ROV", "40m", "US-1234", "US-9999", today),
            "rover moving from US-5678 to US-9999 is a fresh non-dupe P2P QSO"
        );
        let stats = compute_activation_stats(&rover_log, &act_cfg, today);
        assert_eq!(stats.unique_calls_today, 1);
        assert_eq!(stats.p2p_count, 2);
    }
}
