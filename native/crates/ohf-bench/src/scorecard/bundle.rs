//! Dual-station `ohf_session_*.jsonl` parser, UTC burst aligner, and on-air QSO grader.
//!
//! Compatible with logs produced by both Rust `ohf-modemd` / `ohf-l2` and Python `ohf-daemon`
//! (both v0.4.x legacy logs and v0.5.0 P0 logs with `h_profile_db`/`doppler_hz`/`blanked_frac`).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use chrono::{DateTime, Datelike, Utc};
use ohf_phy::doppler_hz_from_coherence;
use ohf_proto::GearId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capacity::{
    build_scorecard, evaluate_genie_ceilings, exact_burst_duration_sec, gear_phy_bps,
    ohf_ppv_ceiling_bps, shannon_from_h_profile_db, QsoScorecard, ScorecardInputs, REF_NOISE_BW_HZ,
};
use crate::prop::{
    predict_propagation_envelope, run_optional_voacapl, NoiseEnvironment, PropagationEnvelope,
    PropagationQuery, SpaceWeatherSnapshot, VoacapClimatology,
};

/// Operator-supplied (optional) QSO metadata TOML for propagation climatology comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoMetadata {
    pub grid_a: String,
    pub grid_b: String,
    pub freq_mhz: f64,
    pub tx_power_a_w: f64,
    pub tx_power_b_w: f64,
    #[serde(default)]
    pub ant_gain_a_dbi: f64,
    #[serde(default)]
    pub ant_gain_b_dbi: f64,
    #[serde(default = "default_env")]
    pub rx_noise_env: String,
    #[serde(default)]
    pub utc_hour: Option<f64>,
    #[serde(default)]
    pub ptt_turnaround_sec: Option<f64>,
    #[serde(default)]
    pub payload_bytes: Option<usize>,
}

fn default_env() -> String {
    "residential".to_owned()
}

/// Default threshold (seconds) of completely silent dead air between consecutive forward bursts
/// (no TX, RX, SACK, HDR_ONLY, or CW ID activity at all) above which a pause is treated as
/// operator/chat idle time rather than active transfer time.
pub const DEFAULT_MAX_IDLE_GAP_SEC: f64 = 30.0;

/// Options controlling on-air session grading (`grade_on_air_sessions`).
#[derive(Debug, Clone, Copy)]
pub struct GradeOptions {
    /// Silent dead-air gap threshold (seconds) excluded as operator idle time. Set `<= 0.0` to
    /// disable idle-gap exclusion and measure raw wall-clock span.
    pub max_idle_gap_sec: f64,
    /// When `true` (default) and grading a single log (`log_b = None`), automatically split
    /// multi-QSO daemon logs into individual sessions before grading.
    pub split_sessions: bool,
}

impl Default for GradeOptions {
    fn default() -> Self {
        Self {
            max_idle_gap_sec: DEFAULT_MAX_IDLE_GAP_SEC,
            split_sessions: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedTxEvent {
    pub ts_sec: f64,
    pub ftype: String,
    #[serde(default)]
    pub dst: String,
    pub seq: u16,
    pub gear: String,
    pub rv: u8,
    pub wire_bytes: usize,
    pub dur_sec: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedAcmStep {
    pub ts_sec: f64,
    pub trigger: String,
    pub peer: String,
    pub seq: u16,
    pub tx_gear: String,
    pub acked: bool,
    pub rv_used: u8,
    pub peer_snr_db: Option<f64>,
    pub peer_evm_db: Option<f64>,
    pub narrow_only: bool,
    #[serde(default)]
    pub acked_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRxEvent {
    pub ts_sec: f64,
    pub hdr_ok: bool,
    pub pay_ok: bool,
    pub ftype: String,
    #[serde(default)]
    pub stream_id: Option<u8>,
    pub src: String,
    pub dst: String,
    pub gear: String,
    pub seq: u16,
    pub rv: u8,
    pub harq_rvs: usize,
    pub payload_bytes: usize,
    pub snr_db: f64,
    pub evm_db: Option<f64>,
    pub delay_spread_ms: f64,
    pub coherence: f64,
    pub doppler_hz: f64,
    pub blanked_frac: f64,
    pub h_profile_db: Vec<f32>,
}

#[derive(Debug, Clone)]
pub struct ParsedSessionLog {
    pub callsign: String,
    pub dial_freq_hz: Option<f64>,
    pub dial_freq_events: Vec<(f64, f64)>,
    pub narrow_only: bool,
    /// True when this `ParsedSessionLog` was synthesized as a receiver view from a sender's
    /// `acm_step` SACK feedback (so wide-mode `G0`/`N1` fallback SNR is already wide-normalized).
    pub is_sack_synthesized: bool,
    pub tx_events: Vec<ParsedTxEvent>,
    pub rx_events: Vec<ParsedRxEvent>,
    pub acm_steps: Vec<ParsedAcmStep>,
    pub cw_id_events: Vec<(f64, f64)>,
    pub cw_id_sec: f64,
    pub start_unix_sec: Option<f64>,
    pub start_utc_hour: Option<f64>,
    /// UTC `(year, month)` of the first timestamped event (selects the VOACAP month).
    pub start_utc_year_month: Option<(i32, u32)>,
}

/// Optional station/rig hints automatically extracted from `report.json` inside an `ohf-report-*.zip` bundle.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleReportHints {
    pub source_entry: String,
    pub callsign: Option<String>,
    pub grid: Option<String>,
    pub rig_model: Option<String>,
    pub band_power: Option<String>,
    pub narrow_only: Option<bool>,
}

/// Combined on-air QSO grade + optional propagation & VOACAP cross-check.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnAirGradeReport {
    pub scorecard: QsoScorecard,
    pub propagation: Option<PropagationEnvelope>,
    pub voacap: Option<VoacapClimatology>,
    pub snr_vs_prop_median_db: Option<f64>,
    /// Silent dead-air operator idle time (seconds) excluded from `transfer_time_sec`.
    #[serde(default)]
    pub idle_pause_sec: f64,
}

/// Parse an RFC 3339 timestamp into `(unix_sec, utc_hour, (utc_year, utc_month))`.
fn parse_ts_unix_sec(ts_str: &str) -> Option<(f64, f64, (i32, u32))> {
    let dt = DateTime::parse_from_rfc3339(ts_str).ok()?;
    let sec = dt.timestamp() as f64 + (dt.timestamp_subsec_nanos() as f64) * 1e-9;
    let utc_hour = ((dt.timestamp().rem_euclid(86_400)) as f64) / 3600.0;
    let utc = dt.with_timezone(&Utc);
    Some((sec, utc_hour, (utc.year(), utc.month())))
}

fn parse_gear_str(s: &str) -> Option<GearId> {
    GearId::from_str_id(s)
}

/// Largest decompressed session log read from an `ohf-report-*.zip` bundle.
pub const MAX_BUNDLE_JSONL_BYTES: u64 = 256 * 1024 * 1024;
/// Largest decompressed `report.json` read from an `ohf-report-*.zip` bundle.
const MAX_BUNDLE_REPORT_JSON_BYTES: u64 = 4 * 1024 * 1024;

/// Read at most `cap` decompressed bytes of UTF-8 text, failing (instead of allocating without
/// bound) when the entry is larger. Bundles are operator-supplied files, so a zip entry's
/// declared size cannot be trusted.
fn read_text_capped<R: Read>(r: R, cap: u64, what: &str) -> Result<String, String> {
    let mut buf = Vec::new();
    r.take(cap + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {what}: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(format!("{what} exceeds the {cap}-byte limit for bundle entries"));
    }
    String::from_utf8(buf).map_err(|e| format!("read {what}: {e}"))
}

/// Load either a raw `ohf_session_*.jsonl` file or an `ohf-report-*.zip` diagnostics bundle.
///
/// When given a `.zip` bundle exported by `ohf-app`, extracts the newest `logs/*.jsonl` (or any
/// `*.jsonl`) session log and parses `report.json` for station/grid hints. Decompressed entries
/// are capped ([`MAX_BUNDLE_JSONL_BYTES`]) so a malformed or hostile bundle cannot exhaust memory.
pub fn load_session_input(
    path: &Path,
) -> Result<(ParsedSessionLog, Option<BundleReportHints>), String> {
    load_session_input_capped(path, MAX_BUNDLE_JSONL_BYTES)
}

fn load_session_input_capped(
    path: &Path,
    max_jsonl_bytes: u64,
) -> Result<(ParsedSessionLog, Option<BundleReportHints>), String> {
    let is_zip = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
    if !is_zip {
        let txt = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        return Ok((parse_session_jsonl_str(&txt)?, None));
    }

    let file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("read zip {}: {e}", path.display()))?;

    let mut jsonl_names: Vec<String> = Vec::new();
    let mut has_report_json = false;
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|e| format!("zip entry #{i} in {}: {e}", path.display()))?;
        let name = entry.name().to_owned();
        if name == "report.json" {
            has_report_json = true;
        } else if name.to_ascii_lowercase().ends_with(".jsonl") && entry.size() > 0 {
            jsonl_names.push(name);
        }
    }
    if jsonl_names.is_empty() {
        return Err(format!(
            "no non-empty .jsonl session log found inside {}",
            path.display()
        ));
    }
    // Prefer `logs/ohf_session_*.jsonl` over other `*.jsonl` (notably `logs/ohfd_decodes_*.jsonl`,
    // which otherwise sorts higher in ASCII because `'d' > '_'`), newest UTC filename first.
    jsonl_names.sort_by(|a, b| {
        let rank = |s: &str| -> u8 {
            let lower = s.to_ascii_lowercase();
            let is_ohfd = lower.contains("ohfd_decodes");
            let is_sess = lower.contains("ohf_session");
            let in_logs = lower.starts_with("logs/");
            match (is_ohfd, is_sess, in_logs) {
                (false, true, true) => 4,
                (false, true, false) => 3,
                (false, false, true) => 2,
                (false, false, false) => 1,
                (true, _, _) => 0,
            }
        };
        rank(b).cmp(&rank(a)).then_with(|| b.cmp(a))
    });

    // Pick the newest session log that actually contains data/session activity; fall back to the
    // first non-empty log if none have traffic (e.g., an idle/startup-only test bundle).
    let mut chosen_name = jsonl_names[0].clone();
    let mut chosen_parsed: Option<ParsedSessionLog> = None;
    let mut first_parsed: Option<ParsedSessionLog> = None;
    for cand_name in &jsonl_names {
        let lower = cand_name.to_ascii_lowercase();
        if lower.contains("ohfd_decodes") && first_parsed.is_some() {
            continue;
        }
        let jsonl_txt = {
            let entry = archive
                .by_name(cand_name)
                .map_err(|e| format!("extract {cand_name} from {}: {e}", path.display()))?;
            read_text_capped(
                entry,
                max_jsonl_bytes,
                &format!("{cand_name} from {}", path.display()),
            )?
        };
        let parsed = parse_session_jsonl_str(&jsonl_txt)?;
        let has_traffic = parsed
            .tx_events
            .iter()
            .any(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST"))
            || parsed
                .rx_events
                .iter()
                .any(|r| r.hdr_ok && (is_data_bearing_ftype(&r.ftype) || !r.pay_ok));
        if first_parsed.is_none() {
            first_parsed = Some(parsed.clone());
            chosen_name = cand_name.clone();
        }
        if has_traffic {
            chosen_name = cand_name.clone();
            chosen_parsed = Some(parsed);
            break;
        }
    }

    let mut hints = BundleReportHints {
        source_entry: chosen_name,
        ..Default::default()
    };
    if has_report_json {
        if let Ok(rentry) = archive.by_name("report.json") {
            if let Ok(rtxt) = read_text_capped(rentry, MAX_BUNDLE_REPORT_JSON_BYTES, "report.json") {
                if let Ok(v) = serde_json::from_str::<Value>(&rtxt) {
                    hints.rig_model = v
                        .get("rig_model")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| {
                            v.get("cat_rig_name")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        })
                        .or_else(|| {
                            v.get("link_status")
                                .and_then(|ls| ls.get("cat_rig_name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                        })
                        .map(|s| s.trim().to_owned());
                    hints.band_power = v
                        .get("band_power")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned);
                    if let Some(st) = v.get("station") {
                        hints.callsign = st
                            .get("callsign")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(ToOwned::to_owned);
                        hints.grid = st
                            .get("grid")
                            .and_then(Value::as_str)
                            .filter(|s| s.trim().len() >= 4)
                            .map(|s| s.trim().to_owned());
                        hints.narrow_only = st.get("narrow_only").and_then(Value::as_bool);
                    }
                }
            }
        }
    }

    let mut parsed = chosen_parsed
        .or(first_parsed)
        .ok_or_else(|| format!("no readable .jsonl session log found inside {}", path.display()))?;
    if parsed.callsign.is_empty() {
        if let Some(cs) = &hints.callsign {
            parsed.callsign = cs.clone();
        }
    }
    if let Some(n) = hints.narrow_only {
        // Only apply hint narrow_only when the log itself has no burst gear evidence; actual
        // session gears take precedence when an operator toggles Wide/Narrow live.
        let has_wide_gear = parsed
            .tx_events
            .iter()
            .filter_map(|t| parse_gear_str(&t.gear))
            .chain(
                parsed
                    .rx_events
                    .iter()
                    .filter(|r| r.hdr_ok)
                    .filter_map(|r| parse_gear_str(&r.gear)),
            )
            .any(|g| !g.is_narrow());
        if !has_wide_gear {
            parsed.narrow_only = parsed.narrow_only || n;
        }
    }
    Ok((parsed, Some(hints)))
}

/// Synthesize default `QsoMetadata` when operator `--meta` is omitted but paired `ohf-report-*.zip`
/// bundles supply both stations' Maidenhead grids and a dial frequency.
pub fn synthesize_metadata_from_hints(
    log_a: &ParsedSessionLog,
    hints_a: Option<&BundleReportHints>,
    log_b: Option<&ParsedSessionLog>,
    hints_b: Option<&BundleReportHints>,
) -> Option<QsoMetadata> {
    let grid_a = hints_a?.grid.clone()?;
    let grid_b = hints_b?.grid.clone()?;
    let freq_hz = log_a
        .dial_freq_hz
        .or_else(|| log_b.and_then(|b| b.dial_freq_hz))?;
    if freq_hz <= 0.0 {
        return None;
    }
    Some(QsoMetadata {
        grid_a,
        grid_b,
        freq_mhz: freq_hz / 1e6,
        tx_power_a_w: 100.0,
        tx_power_b_w: 100.0,
        ant_gain_a_dbi: 0.0,
        ant_gain_b_dbi: 0.0,
        rx_noise_env: "rural".to_owned(),
        // Leave `utc_hour: None` so per-session grading uses each slice's exact UTC hour.
        utc_hour: None,
        ptt_turnaround_sec: Some(0.30),
        payload_bytes: None,
    })
}

pub fn load_session_jsonl(path: &Path) -> Result<ParsedSessionLog, String> {
    Ok(load_session_input(path)?.0)
}

pub fn parse_session_jsonl_str(txt: &str) -> Result<ParsedSessionLog, String> {
    let mut callsign = String::new();
    let mut dial_freq_hz = None;
    let mut dial_freq_events: Vec<(f64, f64)> = Vec::new();
    let mut narrow_only = false;
    let mut tx_events = Vec::new();
    let mut rx_events = Vec::new();
    let mut acm_steps = Vec::new();
    let mut cw_id_events = Vec::new();
    let mut cw_id_sec = 0.0f64;
    let mut start_utc_hour = None;
    let mut start_utc_year_month = None;
    let mut t0_unix: Option<f64> = None;

    for line in txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = v.as_object() else {
            continue;
        };
        let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
        let ts_pair = obj
            .get("ts_utc")
            .and_then(Value::as_str)
            .and_then(parse_ts_unix_sec);
        let ts_sec = match ts_pair {
            Some((u, hr, ym)) => {
                if start_utc_hour.is_none() {
                    start_utc_hour = Some(hr);
                    start_utc_year_month = Some(ym);
                }
                let base = *t0_unix.get_or_insert(u);
                (u - base).max(0.0)
            }
            None => 0.0,
        };

        match kind {
            "startup" => {
                if let Some(cs) = obj.get("callsign").and_then(Value::as_str) {
                    callsign = cs.to_owned();
                }
                if let Some(n) = obj.get("narrow_only").and_then(Value::as_bool) {
                    narrow_only = n;
                }
                if let Some(f) = obj.get("dial_freq_hz").and_then(Value::as_f64).filter(|&f| f > 0.0) {
                    dial_freq_hz = Some(f);
                    dial_freq_events.push((ts_sec, f));
                }
            }
            "qsy" | "dial_changed" => {
                if let Some(f) = obj
                    .get("freq_hz")
                    .or_else(|| obj.get("new_freq_hz"))
                    .or_else(|| obj.get("dial_freq_hz"))
                    .and_then(Value::as_f64)
                    .filter(|&f| f > 0.0)
                {
                    dial_freq_hz = Some(f);
                    dial_freq_events.push((ts_sec, f));
                }
            }
            "cw_id_tx" => {
                let dur = obj.get("duration_sec").and_then(Value::as_f64).unwrap_or(0.0);
                cw_id_sec += dur;
                cw_id_events.push((ts_sec, dur));
            }
            "acm_step" => {
                let trigger = obj
                    .get("trigger")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let peer = obj
                    .get("peer")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let seq = obj.get("seq").and_then(Value::as_u64).unwrap_or(0) as u16;
                let tx_gear = obj
                    .get("tx_gear")
                    .or_else(|| obj.get("prev_gear"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let acked = obj.get("acked").and_then(Value::as_bool).unwrap_or(false);
                let rv_used = obj.get("rv_used").and_then(Value::as_u64).unwrap_or(0) as u8;
                let peer_snr_db = obj
                    .get("rx_snr_db")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite());
                let peer_evm_db = obj
                    .get("rx_evm_db")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v < -0.1);
                let narrow = obj
                    .get("narrow_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(narrow_only);
                if let Some(f) = obj.get("dial_freq_hz").and_then(Value::as_f64).filter(|&f| f > 0.0) {
                    dial_freq_events.push((ts_sec, f));
                    if dial_freq_hz.is_none() {
                        dial_freq_hz = Some(f);
                    }
                }
                let acked_bytes = obj
                    .get("acked_bytes")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                acm_steps.push(ParsedAcmStep {
                    ts_sec,
                    trigger,
                    peer,
                    seq,
                    tx_gear,
                    acked,
                    rv_used,
                    peer_snr_db,
                    peer_evm_db,
                    narrow_only: narrow,
                    acked_bytes,
                });
            }
            "tx" => {
                if let Some(f) = obj.get("dial_freq_hz").and_then(Value::as_f64).filter(|&f| f > 0.0) {
                    dial_freq_events.push((ts_sec, f));
                    if dial_freq_hz.is_none() {
                        dial_freq_hz = Some(f);
                    }
                }
                tx_events.push(ParsedTxEvent {
                    ts_sec,
                    ftype: obj
                        .get("ftype")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    dst: obj
                        .get("dst")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    seq: obj.get("seq").and_then(Value::as_u64).unwrap_or(0) as u16,
                    gear: obj
                        .get("gear")
                        .and_then(Value::as_str)
                        .unwrap_or("G2")
                        .to_owned(),
                    rv: obj.get("rv").and_then(Value::as_u64).unwrap_or(0) as u8,
                    wire_bytes: obj.get("wire_bytes").and_then(Value::as_u64).unwrap_or(0) as usize,
                    dur_sec: obj.get("dur_sec").and_then(Value::as_f64).unwrap_or(0.0),
                });
            }
            "rx" => {
                let hdr_ok = obj.get("hdr_ok").and_then(Value::as_bool).unwrap_or(false);
                let pay_ok = obj.get("pay_ok").and_then(Value::as_bool).unwrap_or(false);
                let gear = obj
                    .get("gear")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let coh = obj.get("coherence").and_then(Value::as_f64).unwrap_or(1.0);
                let is_narrow = parse_gear_str(&gear).is_some_and(|g| g.is_narrow());
                let blk_dur = if is_narrow { 0.100 } else { 128.0 / 2400.0 };
                let doppler_hz = obj
                    .get("doppler_hz")
                    .and_then(Value::as_f64)
                    .unwrap_or_else(|| doppler_hz_from_coherence(coh, blk_dur));
                let h_profile_db: Vec<f32> = obj
                    .get("h_profile_db")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_f64)
                            .map(|x| x as f32)
                            .collect()
                    })
                    .unwrap_or_default();

                if let Some(f) = obj.get("dial_freq_hz").and_then(Value::as_f64).filter(|&f| f > 0.0) {
                    dial_freq_events.push((ts_sec, f));
                    if dial_freq_hz.is_none() {
                        dial_freq_hz = Some(f);
                    }
                }
                rx_events.push(ParsedRxEvent {
                    ts_sec,
                    hdr_ok,
                    pay_ok,
                    ftype: obj
                        .get("ftype")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    stream_id: obj
                        .get("stream_id")
                        .and_then(Value::as_u64)
                        .and_then(|v| u8::try_from(v).ok()),
                    src: obj
                        .get("src")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    dst: obj
                        .get("dst")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    gear,
                    seq: obj.get("seq").and_then(Value::as_u64).unwrap_or(0) as u16,
                    rv: obj.get("rv").and_then(Value::as_u64).unwrap_or(0) as u8,
                    harq_rvs: obj.get("harq_rvs").and_then(Value::as_u64).unwrap_or(1) as usize,
                    payload_bytes: obj
                        .get("payload_bytes")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize,
                    snr_db: obj.get("snr_db").and_then(Value::as_f64).unwrap_or(0.0),
                    evm_db: obj
                        .get("evm_db")
                        .and_then(Value::as_f64)
                        .filter(|&e| e < -0.1),
                    delay_spread_ms: obj
                        .get("delay_spread_ms")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    coherence: coh,
                    doppler_hz,
                    blanked_frac: obj
                        .get("blanked_frac")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0),
                    h_profile_db,
                });
            }
            _ => {}
        }
    }

    Ok(ParsedSessionLog {
        callsign,
        dial_freq_hz,
        dial_freq_events,
        narrow_only,
        is_sack_synthesized: false,
        tx_events,
        rx_events,
        acm_steps,
        cw_id_events,
        cw_id_sec,
        start_unix_sec: t0_unix,
        start_utc_hour,
        start_utc_year_month,
    })
}

fn base_callsign(call: &str) -> &str {
    call.split('-').next().unwrap_or(call)
}

fn same_station(a: &str, b: &str) -> bool {
    !a.is_empty() && !b.is_empty() && base_callsign(a).eq_ignore_ascii_case(base_callsign(b))
}

fn recompute_slice_narrow(
    tx_events: &[ParsedTxEvent],
    rx_events: &[ParsedRxEvent],
    acm_steps: &[ParsedAcmStep],
    fallback: bool,
) -> bool {
    if !acm_steps.is_empty() {
        return acm_steps.iter().all(|a| a.narrow_only);
    }
    let mut gears = tx_events
        .iter()
        .filter_map(|t| parse_gear_str(&t.gear))
        .chain(
            rx_events
                .iter()
                .filter(|r| r.hdr_ok)
                .filter_map(|r| parse_gear_str(&r.gear)),
        )
        .peekable();
    if gears.peek().is_some() {
        gears.all(|g| g.is_narrow())
    } else {
        fallback
    }
}

fn utc_hour_and_ym_from_unix(unix_sec: f64) -> Option<(f64, (i32, u32))> {
    if !unix_sec.is_finite() {
        return None;
    }
    let whole = unix_sec.floor() as i64;
    let nanos = ((unix_sec - unix_sec.floor()) * 1e9).round().clamp(0.0, 999_999_999.0) as u32;
    let dt = DateTime::<Utc>::from_timestamp(whole, nanos)?;
    let hr = ((dt.timestamp().rem_euclid(86_400)) as f64) / 3600.0;
    Some((hr, (dt.year(), dt.month())))
}

/// Frame types that carry forward (graded) data: file/stream bursts and unaddressed sounding
/// datagrams. Control frames (`SACK`, `CONNECT`, `CONN_ACK`, ...) are never graded as data.
fn is_data_bearing_ftype(ftype: &str) -> bool {
    matches!(ftype, "DATA" | "DATA_BURST" | "DATA_BURST_PARTIAL" | "DGRAM")
}

/// Split a multi-QSO daemon session log into individual QSO slices at `CONNECT` / `DISCONNECT`
/// boundaries (keeping duplicate `CONNECT` retries within the same session together, preserving
/// pre-`CONNECT` `DGRAM`s, ignoring overheard third-party `CONNECT`s, and resolving per-session
/// `dial_freq_hz`, `narrow_only`, and UTC rollover).
pub fn split_session_log(log: &ParsedSessionLog) -> Vec<ParsedSessionLog> {
    #[derive(Clone, Copy)]
    enum Ev {
        Connect(f64),
        SessionTraffic(f64),
        Disconnect(f64),
    }
    let mut timeline: Vec<Ev> = Vec::new();
    for t in &log.tx_events {
        match t.ftype.as_str() {
            "CONNECT" => timeline.push(Ev::Connect(t.ts_sec)),
            "DISCONNECT" => timeline.push(Ev::Disconnect(t.ts_sec)),
            "CONN_ACK" | "DATA" | "DATA_BURST" | "SACK" | "SHORT_SACK" | "DGRAM" => {
                timeline.push(Ev::SessionTraffic(t.ts_sec));
            }
            _ => {}
        }
    }
    for r in &log.rx_events {
        if !r.hdr_ok {
            continue;
        }
        let involves_us = log.callsign.is_empty()
            || same_station(&r.dst, &log.callsign)
            || same_station(&r.src, &log.callsign);
        match r.ftype.as_str() {
            "CONNECT" if involves_us => timeline.push(Ev::Connect(r.ts_sec)),
            "DISCONNECT" if involves_us => timeline.push(Ev::Disconnect(r.ts_sec)),
            "CONN_ACK" | "DATA" | "DATA_BURST" | "DATA_BURST_PARTIAL" | "SACK" | "SHORT_SACK"
            | "DGRAM"
                if involves_us || r.dst.eq_ignore_ascii_case("CQ") =>
            {
                timeline.push(Ev::SessionTraffic(r.ts_sec));
            }
            _ => {}
        }
    }
    timeline.sort_by(|a, b| {
        let ta = match *a {
            Ev::Connect(t) | Ev::SessionTraffic(t) | Ev::Disconnect(t) => t,
        };
        let tb = match *b {
            Ev::Connect(t) | Ev::SessionTraffic(t) | Ev::Disconnect(t) => t,
        };
        ta.total_cmp(&tb)
    });

    let mut cut_starts: Vec<f64> = Vec::new();
    let mut cut_ends: Vec<Option<f64>> = Vec::new();
    let mut in_session = false;
    let mut active_disc_end: Option<f64> = None;
    let mut had_traffic_or_disconnect = false;
    let mut first_connect_ts = f64::NEG_INFINITY;

    for ev in timeline {
        let ev_ts = match ev {
            Ev::Connect(t) | Ev::SessionTraffic(t) | Ev::Disconnect(t) => t,
        };
        if active_disc_end.is_some_and(|de| ev_ts >= de) {
            in_session = false;
            active_disc_end = None;
        }
        match ev {
            Ev::Connect(t) => {
                let is_dup_retry =
                    in_session && !had_traffic_or_disconnect && (t - first_connect_ts) <= 45.0;
                if !is_dup_retry {
                    cut_starts.push(t);
                    cut_ends.push(None);
                    in_session = true;
                    active_disc_end = None;
                    had_traffic_or_disconnect = false;
                    first_connect_ts = t;
                }
            }
            Ev::SessionTraffic(t) => {
                if !in_session {
                    cut_starts.push(t);
                    cut_ends.push(None);
                    in_session = true;
                    active_disc_end = None;
                }
                had_traffic_or_disconnect = true;
            }
            Ev::Disconnect(t) => {
                if in_session {
                    had_traffic_or_disconnect = true;
                    // Allow up to 15 s after DISCONNECT for a trailing EOT CW ID; once past that
                    // window, `in_session` resets so later connectionless DGRAMs open a new slice.
                    let disc_end = t + 15.0;
                    active_disc_end = Some(disc_end);
                    if let Some(last_end) = cut_ends.last_mut() {
                        *last_end = Some(disc_end);
                    }
                }
            }
        }
    }

    if cut_starts.is_empty() {
        let mut single = log.clone();
        single.narrow_only = recompute_slice_narrow(
            &single.tx_events,
            &single.rx_events,
            &single.acm_steps,
            single.narrow_only,
        );
        return vec![single];
    }

    let mut slices = Vec::with_capacity(cut_starts.len());
    for i in 0..cut_starts.len() {
        let start = cut_starts[i] - 0.001;
        let next_start = if i + 1 < cut_starts.len() {
            cut_starts[i + 1] - 0.001
        } else {
            f64::INFINITY
        };
        let end = match cut_ends[i] {
            Some(disc_end) => disc_end.min(next_start),
            None => next_start,
        };
        let base = cut_starts[i];

        let tx_events: Vec<ParsedTxEvent> = log
            .tx_events
            .iter()
            .filter(|e| e.ts_sec >= start && e.ts_sec < end)
            .map(|e| {
                let mut c = e.clone();
                c.ts_sec = (c.ts_sec - base).max(0.0);
                c
            })
            .collect();
        let rx_events: Vec<ParsedRxEvent> = log
            .rx_events
            .iter()
            .filter(|e| e.ts_sec >= start && e.ts_sec < end)
            .map(|e| {
                let mut c = e.clone();
                c.ts_sec = (c.ts_sec - base).max(0.0);
                c
            })
            .collect();
        let acm_steps: Vec<ParsedAcmStep> = log
            .acm_steps
            .iter()
            .filter(|e| e.ts_sec >= start && e.ts_sec < end)
            .map(|e| {
                let mut c = e.clone();
                c.ts_sec = (c.ts_sec - base).max(0.0);
                c
            })
            .collect();
        let cw_id_events: Vec<(f64, f64)> = log
            .cw_id_events
            .iter()
            .filter(|&&(t, _)| t >= start && t < end)
            .map(|&(t, d)| ((t - base).max(0.0), d))
            .collect();
        let cw_id_sec: f64 = cw_id_events.iter().map(|&(_, d)| d).sum();

        let has_data = tx_events
            .iter()
            .any(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST" | "DGRAM"))
            || rx_events
                .iter()
                .any(|r| r.hdr_ok && is_data_bearing_ftype(&r.ftype));
        if !has_data {
            continue;
        }

        // Resolve the active dial frequency during this slice's actual traffic span (not up to
        // `next_start`, because operators QSY before starting the *next* session's CONNECT).
        let last_traffic_ts = tx_events
            .iter()
            .map(|e| e.ts_sec + base)
            .chain(rx_events.iter().map(|e| e.ts_sec + base))
            .fold(base, f64::max);
        let slice_dial_hz = log
            .dial_freq_events
            .iter()
            .rev()
            .find(|&&(t, _)| t >= start && t <= last_traffic_ts + 0.001)
            .or_else(|| log.dial_freq_events.iter().rev().find(|&&(t, _)| t <= start))
            .map(|&(_, f)| f)
            .or(log.dial_freq_hz);
        let slice_dial_events: Vec<(f64, f64)> = log
            .dial_freq_events
            .iter()
            .filter(|&&(t, _)| t >= start && t <= last_traffic_ts + 0.001)
            .map(|&(t, f)| ((t - base).max(0.0), f))
            .collect();

        let slice_narrow =
            recompute_slice_narrow(&tx_events, &rx_events, &acm_steps, log.narrow_only);

        let slice_unix = log.start_unix_sec.map(|u| u + base);
        let (slice_utc_hour, slice_ym) = match slice_unix.and_then(utc_hour_and_ym_from_unix) {
            Some((hr, ym)) => (Some(hr), Some(ym)),
            None => (
                log.start_utc_hour
                    .map(|h| (h + base / 3600.0).rem_euclid(24.0)),
                log.start_utc_year_month,
            ),
        };

        slices.push(ParsedSessionLog {
            callsign: log.callsign.clone(),
            dial_freq_hz: slice_dial_hz,
            dial_freq_events: slice_dial_events,
            narrow_only: slice_narrow,
            is_sack_synthesized: false,
            tx_events,
            rx_events,
            acm_steps,
            cw_id_events,
            cw_id_sec,
            start_unix_sec: slice_unix,
            start_utc_hour: slice_utc_hour,
            start_utc_year_month: slice_ym,
        });
    }

    if slices.is_empty() {
        let mut single = log.clone();
        single.narrow_only = recompute_slice_narrow(
            &single.tx_events,
            &single.rx_events,
            &single.acm_steps,
            single.narrow_only,
        );
        vec![single]
    } else {
        slices
    }
}

/// Reconstruct a synthetic receiver (`log_b`) view from a sender's own log using its TX
/// `DATA`/`DATA_BURST` events paired chronologically with the peer's SACK SNR/EVM reports logged in
/// `acm_step` (`sack_ack`, `sack_nack`, `sack_partial`, `sack_late_rechunk`).
///
/// Returns `None` if there are no acked TX data bursts backed by peer SNR reports (e.g. a
/// sender-only log without `acm_step` telemetry).
pub fn synthesize_peer_rx_from_tx_log(tx_log: &ParsedSessionLog) -> Option<ParsedSessionLog> {
    let data_tx: Vec<&ParsedTxEvent> = tx_log
        .tx_events
        .iter()
        .filter(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST"))
        .collect();
    if data_tx.is_empty() {
        return None;
    }

    let mut sack_steps: Vec<&ParsedAcmStep> = tx_log
        .acm_steps
        .iter()
        .filter(|a| {
            matches!(
                a.trigger.as_str(),
                "sack_ack" | "sack_nack" | "sack_partial" | "sack_late_rechunk"
            ) && a.peer_snr_db.is_some()
        })
        .collect();
    if sack_steps.is_empty() {
        return None;
    }
    sack_steps.sort_by(|a, b| a.ts_sec.total_cmp(&b.ts_sec));

    let mut peer_call = String::new();
    let mut rx_events: Vec<ParsedRxEvent> = Vec::new();
    let mut narrow_votes = 0usize;
    let mut wide_votes = 0usize;
    let mut acked_count = 0usize;
    let mut consumed_tx_idx: Vec<bool> = vec![false; data_tx.len()];

    for step in sack_steps {
        if peer_call.is_empty() && !step.peer.is_empty() {
            peer_call = step.peer.clone();
        }
        if step.narrow_only {
            narrow_votes += 1;
        } else {
            wide_votes += 1;
        }
        let Some(snr_db) = step.peer_snr_db else {
            continue;
        };

        // Match chronologically: latest unconsumed TX with matching seq at or before step.ts_sec,
        // preferring matching `rv == step.rv_used` (while falling back to any rv for e.g. RV3
        // timeout-retransmit ACKs that log `rv_used = 1`).
        let mut best_idx: Option<usize> = None;
        for (i, t) in data_tx.iter().enumerate() {
            if t.seq == step.seq
                && t.ts_sec <= step.ts_sec + 1.0
                && !consumed_tx_idx[i]
                && (t.rv == step.rv_used
                    || best_idx.is_none_or(|b| data_tx[b].rv != step.rv_used))
            {
                best_idx = Some(i);
            }
        }
        let Some(idx) = best_idx else {
            continue;
        };
        consumed_tx_idx[idx] = true;
        let matched_tx = data_tx[idx];

        // Count attempts for this seq leading up to `step.ts_sec` within the current retry run.
        let attempt_count = data_tx[..=idx]
            .iter()
            .rev()
            .take_while(|t| (matched_tx.ts_sec - t.ts_sec) <= 120.0)
            .filter(|t| t.seq == step.seq)
            .count()
            .max(1);

        let gear = if !matched_tx.gear.is_empty() {
            matched_tx.gear.clone()
        } else {
            step.tx_gear.clone()
        };
        let dst_call = if !matched_tx.dst.is_empty() {
            matched_tx.dst.clone()
        } else {
            peer_call.clone()
        };
        let push_ok = |events: &mut Vec<ParsedRxEvent>, wire_bytes: usize| {
            events.push(ParsedRxEvent {
                ts_sec: matched_tx.ts_sec + matched_tx.dur_sec,
                hdr_ok: true,
                pay_ok: true,
                ftype: matched_tx.ftype.clone(),
                stream_id: None,
                src: tx_log.callsign.clone(),
                dst: dst_call.clone(),
                gear: gear.clone(),
                seq: step.seq,
                rv: matched_tx.rv,
                harq_rvs: attempt_count,
                payload_bytes: wire_bytes,
                snr_db,
                evm_db: step.peer_evm_db,
                delay_spread_ms: 0.0,
                coherence: 0.99,
                doppler_hz: 0.5,
                blanked_frac: 0.0,
                h_profile_db: Vec::new(),
            });
        };
        let push_fail = |events: &mut Vec<ParsedRxEvent>| {
            events.push(ParsedRxEvent {
                ts_sec: matched_tx.ts_sec + matched_tx.dur_sec,
                hdr_ok: true,
                pay_ok: false,
                ftype: String::new(),
                stream_id: None,
                src: tx_log.callsign.clone(),
                dst: peer_call.clone(),
                gear: gear.clone(),
                seq: step.seq,
                rv: matched_tx.rv,
                harq_rvs: attempt_count,
                payload_bytes: matched_tx.wire_bytes,
                snr_db,
                evm_db: step.peer_evm_db,
                delay_spread_ms: 0.0,
                coherence: 0.99,
                doppler_hz: 0.5,
                blanked_frac: 0.0,
                h_profile_db: Vec::new(),
            });
        };

        if step.trigger == "sack_ack"
            || (step.acked && !matches!(step.trigger.as_str(), "sack_partial" | "sack_late_rechunk"))
        {
            acked_count += 1;
            push_ok(&mut rx_events, matched_tx.wire_bytes);
        } else if step.trigger == "sack_partial" {
            // Partial SACK: only a subset of subframes landed and the missing subframes are
            // retransmitted in a *new* frame with a new seq. Never credit the full original burst
            // on top of the selective retry!
            let credited_wire = if let Some(acked_b) = step.acked_bytes {
                (acked_b > 0).then_some(acked_b.saturating_add(24))
            } else {
                let next_rv0 = data_tx[idx + 1..]
                    .iter()
                    .find(|t| t.rv == 0 && t.seq != matched_tx.seq);
                next_rv0.and_then(|nt| {
                    let retry_app = nt.wire_bytes.saturating_sub(24);
                    let orig_app = matched_tx.wire_bytes.saturating_sub(24);
                    if nt.wire_bytes < matched_tx.wire_bytes && orig_app > retry_app {
                        Some((orig_app - retry_app) + 24)
                    } else {
                        None
                    }
                })
            };
            if let Some(wire_b) = credited_wire {
                acked_count += 1;
                push_ok(&mut rx_events, wire_b);
            } else {
                push_fail(&mut rx_events);
            }
        } else if step.trigger == "sack_late_rechunk" {
            // Late full ACK for an older rechunked burst: debit any intermediate rechunk bursts
            // already counted as ACKed so we never double-count the rechunked payload.
            let intermediate_acked_app: usize = rx_events
                .iter()
                .filter(|r| r.pay_ok && r.ts_sec > matched_tx.ts_sec + matched_tx.dur_sec - 0.1)
                .map(|r| r.payload_bytes.saturating_sub(24))
                .sum();
            let orig_app = step
                .acked_bytes
                .unwrap_or_else(|| matched_tx.wire_bytes.saturating_sub(24));
            if orig_app > intermediate_acked_app {
                acked_count += 1;
                push_ok(&mut rx_events, (orig_app - intermediate_acked_app) + 24);
            } else {
                push_fail(&mut rx_events);
            }
        } else {
            push_fail(&mut rx_events);
        }
    }

    if acked_count == 0 {
        return None;
    }
    rx_events.sort_by(|a, b| a.ts_sec.total_cmp(&b.ts_sec));
    if peer_call.is_empty() {
        peer_call = tx_log
            .tx_events
            .iter()
            .find(|t| !t.dst.is_empty())
            .map(|t| t.dst.clone())
            .unwrap_or_else(|| "PEER".to_owned());
    }

    Some(ParsedSessionLog {
        callsign: format!("{peer_call} (SACK)"),
        dial_freq_hz: tx_log.dial_freq_hz,
        dial_freq_events: tx_log.dial_freq_events.clone(),
        narrow_only: narrow_votes > wide_votes,
        is_sack_synthesized: true,
        tx_events: Vec::new(),
        rx_events,
        acm_steps: Vec::new(),
        cw_id_events: Vec::new(),
        cw_id_sec: 0.0,
        start_unix_sec: tx_log.start_unix_sec,
        start_utc_hour: tx_log.start_utc_hour,
        start_utc_year_month: tx_log.start_utc_year_month,
    })
}

/// Compute active transfer time and excluded silent operator idle pauses (`idle_pause_sec`).
///
/// Merges overlapping/nested burst intervals first, then sums all completely silent stretches
/// exceeding `max_idle_gap_sec` (with zero relevant radio activity in `all_activity_ts`) and
/// excludes them as operator idle time. Protocol stalls with active retries, SACKs, or HDR_ONLY
/// failures remain fully counted in `active_sec`.
fn compute_active_transfer_time(
    intervals: &[(f64, f64)],
    all_activity_ts: &[f64],
    max_idle_gap_sec: f64,
) -> (f64, f64) {
    if intervals.is_empty() {
        return (1.0, 0.0);
    }
    let mut sorted: Vec<(f64, f64)> = intervals
        .iter()
        .filter(|&&(s, e)| s.is_finite() && e.is_finite())
        .map(|&(s, e)| (s, e.max(s)))
        .collect();
    if sorted.is_empty() {
        return (1.0, 0.0);
    }
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    // Merge overlapping or nested intervals so `raw_span` and inter-burst gaps stay monotonic.
    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(sorted.len());
    for (s, e) in sorted {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }

    let raw_span = (merged.last().unwrap().1 - merged.first().unwrap().0).max(1.0);
    if !max_idle_gap_sec.is_finite() || max_idle_gap_sec <= 0.0 || merged.len() < 2 {
        return (raw_span, 0.0);
    }

    let mut act: Vec<f64> = all_activity_ts
        .iter()
        .copied()
        .filter(|t| t.is_finite())
        .collect();
    act.sort_by(|a, b| a.total_cmp(b));

    let margin = 2.0_f64.min(max_idle_gap_sec);
    let mut excluded = 0.0f64;
    for w in merged.windows(2) {
        let end_prev = w[0].1;
        let start_next = w[1].0;
        let gap = start_next - end_prev;
        if gap <= max_idle_gap_sec {
            continue;
        }
        // Exclude every completely silent sub-interval inside [end_prev, start_next] exceeding
        // `max_idle_gap_sec`, preserving `margin` seconds of normal turnaround time.
        let mut cursor = end_prev;
        for &t in &act {
            if t <= end_prev {
                continue;
            }
            if t >= start_next {
                break;
            }
            let silent = t - cursor;
            if silent > max_idle_gap_sec {
                excluded += (silent - margin).max(0.0);
            }
            cursor = t;
        }
        let tail_silent = start_next - cursor;
        if tail_silent > max_idle_gap_sec {
            excluded += (tail_silent - margin).max(0.0);
        }
    }

    let active = (raw_span - excluded).max(1.0);
    (active, excluded)
}

/// Extract an isolated bulk-file transfer slice (`stream_id == 2`, plus any `HDR_ONLY` bursts
/// falling inside that file's time span) when a single QSO mixes interactive chat (`stream_id == 1`)
/// and a substantial file transfer (`>= 1000 B` across `>= 2` bursts).
fn extract_mixed_qso_bulk_file_rx(sess: &ParsedSessionLog) -> Option<ParsedSessionLog> {
    let chat_count = sess
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok && r.pay_ok && r.stream_id == Some(1))
        .count();
    if chat_count < 2 {
        return None;
    }
    let file_ok: Vec<&ParsedRxEvent> = sess
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok && r.pay_ok && is_data_bearing_ftype(&r.ftype) && r.stream_id == Some(2))
        .collect();
    let file_bytes: usize = file_ok.iter().map(|r| r.payload_bytes).sum();
    if file_ok.len() < 2 || file_bytes < 1000 {
        return None;
    }
    let t_start = file_ok.first().unwrap().ts_sec - 15.0;
    let t_end = file_ok.last().unwrap().ts_sec + 1.0;

    let rx_events: Vec<ParsedRxEvent> = sess
        .rx_events
        .iter()
        .filter(|r| {
            r.hdr_ok
                && ((r.pay_ok && is_data_bearing_ftype(&r.ftype) && r.stream_id == Some(2))
                    || (!r.pay_ok && r.ts_sec >= t_start && r.ts_sec <= t_end))
        })
        .cloned()
        .collect();
    let mut sub = sess.clone();
    sub.rx_events = rx_events;
    sub.tx_events.clear();
    sub.acm_steps.clear();
    sub.cw_id_events.clear();
    sub.cw_id_sec = 0.0;
    Some(sub)
}

/// Extract a `[start, end)` time slice from `log`, rebasing timestamps relative to `base` and
/// adjusting `start_unix_sec` so paired-log clock offsets remain exact.
fn slice_log_window(
    log: &ParsedSessionLog,
    start: f64,
    end: f64,
    base: f64,
) -> ParsedSessionLog {
    let tx_events: Vec<ParsedTxEvent> = log
        .tx_events
        .iter()
        .filter(|e| e.ts_sec >= start && e.ts_sec < end)
        .map(|e| {
            let mut c = e.clone();
            c.ts_sec = (c.ts_sec - base).max(0.0);
            c
        })
        .collect();
    let rx_events: Vec<ParsedRxEvent> = log
        .rx_events
        .iter()
        .filter(|e| e.ts_sec >= start && e.ts_sec < end)
        .map(|e| {
            let mut c = e.clone();
            c.ts_sec = (c.ts_sec - base).max(0.0);
            c
        })
        .collect();
    let acm_steps: Vec<ParsedAcmStep> = log
        .acm_steps
        .iter()
        .filter(|e| e.ts_sec >= start && e.ts_sec < end)
        .map(|e| {
            let mut c = e.clone();
            c.ts_sec = (c.ts_sec - base).max(0.0);
            c
        })
        .collect();
    let cw_id_events: Vec<(f64, f64)> = log
        .cw_id_events
        .iter()
        .filter(|&&(t, _)| t >= start && t < end)
        .map(|&(t, d)| ((t - base).max(0.0), d))
        .collect();
    let cw_id_sec: f64 = cw_id_events.iter().map(|&(_, d)| d).sum();

    let last_traffic_ts = tx_events
        .iter()
        .map(|e| e.ts_sec + base)
        .chain(rx_events.iter().map(|e| e.ts_sec + base))
        .fold(base, f64::max);
    let slice_dial_hz = log
        .dial_freq_events
        .iter()
        .rev()
        .find(|&&(t, _)| t >= start && t <= last_traffic_ts + 0.001)
        .or_else(|| log.dial_freq_events.iter().rev().find(|&&(t, _)| t <= start))
        .map(|&(_, f)| f)
        .or(log.dial_freq_hz);
    let slice_dial_events: Vec<(f64, f64)> = log
        .dial_freq_events
        .iter()
        .filter(|&&(t, _)| t >= start && t <= last_traffic_ts + 0.001)
        .map(|&(t, f)| ((t - base).max(0.0), f))
        .collect();
    let slice_narrow = recompute_slice_narrow(&tx_events, &rx_events, &acm_steps, log.narrow_only);
    let slice_unix = log.start_unix_sec.map(|u| u + base);
    let (slice_utc_hour, slice_ym) = match slice_unix.and_then(utc_hour_and_ym_from_unix) {
        Some((hr, ym)) => (Some(hr), Some(ym)),
        None => (
            log.start_utc_hour
                .map(|h| (h + base / 3600.0).rem_euclid(24.0)),
            log.start_utc_year_month,
        ),
    };

    ParsedSessionLog {
        callsign: log.callsign.clone(),
        dial_freq_hz: slice_dial_hz,
        dial_freq_events: slice_dial_events,
        narrow_only: slice_narrow,
        is_sack_synthesized: log.is_sack_synthesized,
        tx_events,
        rx_events,
        acm_steps,
        cw_id_events,
        cw_id_sec,
        start_unix_sec: slice_unix,
        start_utc_hour: slice_utc_hour,
        start_utc_year_month: slice_ym,
    }
}

/// Grade a single on-air QSO leg directly from sender log A (`log_a`) and optional receiver log B
/// (`log_b`).
///
/// This low-level entry point does not auto-split multi-QSO logs or synthesize peer RX views from
/// native `acm_step` records; when `log_b` is `None`, `log_a` must contain received data bursts.
/// For automatic multi-QSO splitting, single-sided native TX grading via peer SACK reports,
/// bidirectional `_tx`/`_rx` grading, and bulk-file isolation, call [`grade_on_air_sessions`].
pub fn grade_on_air_qso(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    space_weather: Option<&SpaceWeatherSnapshot>,
    enable_voacap: bool,
) -> Result<OnAirGradeReport, String> {
    grade_on_air_qso_with_options(
        name,
        log_a,
        log_b,
        meta,
        space_weather,
        enable_voacap,
        GradeOptions {
            max_idle_gap_sec: DEFAULT_MAX_IDLE_GAP_SEC,
            split_sessions: false,
        },
    )
}

/// Grade one or more on-air QSOs from `log_a` (and optional `log_b`), auto-splitting multi-QSO
/// daemon logs (both single-station and paired `--log-b` logs), grading single-sided native TX
/// sessions from peer SACK feedback, grading both legs of bidirectional single-station sessions,
/// and isolating bulk file transfers inside mixed chat+file QSOs.
pub fn grade_on_air_sessions(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    space_weather: Option<&SpaceWeatherSnapshot>,
    enable_voacap: bool,
    opts: GradeOptions,
) -> Result<Vec<OnAirGradeReport>, String> {
    if let Some(lb) = log_b {
        if !opts.split_sessions {
            let rep = grade_on_air_qso_with_options(
                name,
                log_a,
                Some(lb),
                meta,
                space_weather,
                enable_voacap,
                opts,
            )?;
            return Ok(vec![rep]);
        }
        let sessions_a = split_session_log(log_a);
        if sessions_a.len() <= 1 {
            let rep = grade_on_air_qso_with_options(
                name,
                log_a,
                Some(lb),
                meta,
                space_weather,
                enable_voacap,
                opts,
            )?;
            return Ok(vec![rep]);
        }

        // Split `log_b` onto the same UTC session windows as `log_a` (with a 5 s clock-skew pad).
        let sessions_b: Vec<ParsedSessionLog> = match (log_a.start_unix_sec, lb.start_unix_sec) {
            (Some(_), Some(tb)) => (0..sessions_a.len())
                .map(|i| {
                    let ta_i = sessions_a[i].start_unix_sec.unwrap_or(tb);
                    let b_start = (ta_i - tb) - 5.0;
                    let b_end = if i + 1 < sessions_a.len() {
                        sessions_a[i + 1]
                            .start_unix_sec
                            .map(|ta_next| (ta_next - tb) - 5.0)
                            .unwrap_or(f64::INFINITY)
                    } else {
                        f64::INFINITY
                    };
                    slice_log_window(lb, b_start, b_end, b_start)
                })
                .collect(),
            _ => {
                let sb = split_session_log(lb);
                if sb.len() == sessions_a.len() {
                    sb
                } else {
                    return Err(format!(
                        "paired multi-QSO logs ({} sessions in A vs {} in B) lack UTC timestamps \
                         for alignment; pass --no-split or split the logs manually",
                        sessions_a.len(),
                        sb.len()
                    ));
                }
            }
        };

        let mut reports = Vec::new();
        let mut last_err = None;
        for (idx, (sa, sb)) in sessions_a.iter().zip(sessions_b.iter()).enumerate() {
            let tag = format!("{name}_s{}", idx + 1);
            let slice_meta = meta.map(|m| {
                let mut cm = m.clone();
                if let Some(f) = sa.dial_freq_hz.or(sb.dial_freq_hz).filter(|&f| f > 0.0) {
                    cm.freq_mhz = f / 1e6;
                }
                cm
            });
            match grade_on_air_qso_with_options(
                &tag,
                sa,
                Some(sb),
                slice_meta.as_ref(),
                space_weather,
                enable_voacap,
                opts,
            ) {
                Ok(r) => reports.push(r),
                Err(e) => last_err = Some(e),
            }
        }
        if reports.is_empty() {
            return Err(last_err.unwrap_or_else(|| {
                "no gradable paired QSO data transfers found in the session logs".to_owned()
            }));
        }
        return Ok(reports);
    }

    let sessions = if opts.split_sessions {
        split_session_log(log_a)
    } else {
        let mut single = log_a.clone();
        single.narrow_only = recompute_slice_narrow(
            &single.tx_events,
            &single.rx_events,
            &single.acm_steps,
            single.narrow_only,
        );
        vec![single]
    };
    let multi = sessions.len() > 1;
    let mut reports: Vec<OnAirGradeReport> = Vec::new();
    let mut last_err: Option<String> = None;

    for (idx, sess) in sessions.iter().enumerate() {
        let tag = if multi {
            format!("{name}_s{}", idx + 1)
        } else {
            name.to_owned()
        };
        let slice_meta = meta.map(|m| {
            let mut cm = m.clone();
            if let Some(f) = sess.dial_freq_hz.filter(|&f| f > 0.0) {
                cm.freq_mhz = f / 1e6;
            }
            cm
        });

        let tx_bytes: usize = sess
            .tx_events
            .iter()
            .filter(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST") && t.rv == 0)
            .map(|t| t.wire_bytes)
            .sum();
        let rx_bytes: usize = sess
            .rx_events
            .iter()
            .filter(|r| r.hdr_ok && r.pay_ok && is_data_bearing_ftype(&r.ftype))
            .map(|r| r.payload_bytes)
            .sum();
        let synth_tx = synthesize_peer_rx_from_tx_log(sess);

        if tx_bytes >= 500 && rx_bytes >= 500 && synth_tx.is_some() {
            match grade_on_air_qso_with_options(
                &format!("{tag}_tx"),
                sess,
                synth_tx.as_ref(),
                slice_meta.as_ref(),
                space_weather,
                enable_voacap,
                opts,
            ) {
                Ok(r) => reports.push(r),
                Err(e) => last_err = Some(e),
            }
            match grade_on_air_qso_with_options(
                &format!("{tag}_rx"),
                sess,
                None,
                slice_meta.as_ref(),
                space_weather,
                enable_voacap,
                opts,
            ) {
                Ok(r) => reports.push(r),
                Err(e) => last_err = Some(e),
            }
        } else {
            match grade_single_leg_or_auto_tx(
                &tag,
                sess,
                None,
                slice_meta.as_ref(),
                space_weather,
                enable_voacap,
                opts,
            ) {
                Ok(r) => reports.push(r),
                Err(e) => last_err = Some(e),
            }
        }

        // If this QSO mixed interactive keyboard chat (stream 1) with a bulk file transfer
        // (stream 2), also emit an isolated `<tag>_file` row so typing pauses don't obscure the
        // file transfer's true link efficiency.
        if let Some(file_sub) = extract_mixed_qso_bulk_file_rx(sess) {
            if let Ok(r_file) = grade_on_air_qso_with_options(
                &format!("{tag}_file"),
                &file_sub,
                None,
                slice_meta.as_ref(),
                space_weather,
                enable_voacap,
                opts,
            ) {
                reports.push(r_file);
            }
        }
    }

    if reports.is_empty() {
        return Err(last_err.unwrap_or_else(|| {
            "no gradable QSO data transfers found in the session log".to_owned()
        }));
    }

    // Drop zero-byte failed/handshake-only slices when at least one real data QSO was graded,
    // without discarding genuine short QSOs (e.g. a 180 B chat exchange).
    let has_data_qso = reports.iter().any(|r| r.scorecard.bytes_delivered > 0);
    let out: Vec<OnAirGradeReport> = reports
        .into_iter()
        .filter(|r| !has_data_qso || r.scorecard.bytes_delivered > 0)
        .collect();
    Ok(out)
}

fn grade_single_leg_or_auto_tx(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    space_weather: Option<&SpaceWeatherSnapshot>,
    enable_voacap: bool,
    opts: GradeOptions,
) -> Result<OnAirGradeReport, String> {
    if log_b.is_some() {
        return grade_on_air_qso_with_options(
            name,
            log_a,
            log_b,
            meta,
            space_weather,
            enable_voacap,
            opts,
        );
    }
    let tx_bytes: usize = log_a
        .tx_events
        .iter()
        .filter(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST") && t.rv == 0)
        .map(|t| t.wire_bytes)
        .sum();
    let rx_bytes: usize = log_a
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok && r.pay_ok && is_data_bearing_ftype(&r.ftype))
        .map(|r| r.payload_bytes)
        .sum();
    if tx_bytes > 0 && (rx_bytes == 0 || tx_bytes > rx_bytes) {
        if let Some(synth_b) = synthesize_peer_rx_from_tx_log(log_a) {
            return grade_on_air_qso_with_options(
                name,
                log_a,
                Some(&synth_b),
                meta,
                space_weather,
                enable_voacap,
                opts,
            );
        }
    }
    grade_on_air_qso_with_options(name, log_a, None, meta, space_weather, enable_voacap, opts)
}

/// Extract excess hardware/PA/IF distortion floor (dB) from a logged total post-EQ RX EVM.
///
/// On-air session logs store total post-EQ EVM (`10^(evm/10) ~= 1/SNR_thermal + 1/SINR_excess`),
/// whereas `evaluate_genie_ceilings` adds `pa_evm_db` on top of `1/SNR`. Subtracting the thermal
/// component prevents double-counting thermal noise (which previously understated on-air Genie-L2
/// by up to 3 dB on clean links).
fn excess_hardware_evm_db(rx_snr_db: f64, total_evm_db: Option<f64>) -> Option<f64> {
    let evm_db = total_evm_db?;
    if !rx_snr_db.is_finite() || !evm_db.is_finite() || evm_db >= -1.0 {
        return None;
    }
    let inv_total = 10.0_f64.powf(evm_db / 10.0);
    let inv_thermal = 10.0_f64.powf(-rx_snr_db / 10.0);
    let inv_excess = inv_total - inv_thermal;
    if inv_excess > 1e-6 {
        Some(10.0 * inv_excess.log10())
    } else {
        None
    }
}

/// Distinguish static transceiver SSB DSP filter group delay (`0.25..0.68 ms` measured on real
/// IC-705 / IC-7300 groundwave bench links) and finite-UW coherence noise floor (`coh = 0.997..0.999`
/// -> `0.07..0.15 Hz` apparent Doppler) from true time-varying multipath/Doppler fading when
/// evaluating on-air Genie-L2 ceilings.
fn effective_on_air_fading_params(r: &ParsedRxEvent) -> (f64, f64) {
    let passband_flat = if r.h_profile_db.len() >= 13 {
        let mid = &r.h_profile_db[3..13];
        let lo = mid.iter().copied().fold(f32::INFINITY, f32::min);
        let hi = mid.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        (hi - lo) <= 3.2
    } else {
        true
    };
    if r.delay_spread_ms < 0.75 && r.doppler_hz <= 0.25 && passband_flat {
        (0.0, 0.0)
    } else {
        (r.delay_spread_ms, r.doppler_hz)
    }
}

pub(crate) fn grade_on_air_qso_with_options(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    space_weather: Option<&SpaceWeatherSnapshot>,
    enable_voacap: bool,
    opts: GradeOptions,
) -> Result<OnAirGradeReport, String> {
    let rx_log = log_b.unwrap_or(log_a);
    let tx_log = log_a;
    let paired_tx = log_b.is_some();

    // Identify data-bearing RX events on the receiver. Header-only bursts (payload CRC failed)
    // have no frame type and count as failed data bursts.
    let rx_cs = if rx_log.callsign.is_empty() { "this station" } else { rx_log.callsign.as_str() };
    let data_decoded = rx_log
        .rx_events
        .iter()
        .any(|r| r.hdr_ok && r.pay_ok && is_data_bearing_ftype(&r.ftype));
    let sacks_decoded = rx_log
        .rx_events
        .iter()
        .any(|r| r.pay_ok && matches!(r.ftype.as_str(), "SACK" | "SHORT_SACK"));
    if !data_decoded && sacks_decoded {
        return Err(format!(
            "the receiving-side log ({rx_cs}) holds only SACK/control frames and no received data \
             bursts: it is the sending station's log. Pass the receiving station's log or \
             ohf-report bundle (as --log-b, or as --log-a when grading one log)"
        ));
    }
    let eval_rx: Vec<&ParsedRxEvent> = rx_log
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok && (is_data_bearing_ftype(&r.ftype) || !r.pay_ok))
        .collect();
    if eval_rx.is_empty() {
        return Err(format!(
            "the receiving-side log ({rx_cs}) has no received data bursts to grade"
        ));
    }

    // For SACK-synthesized TX logs, wide sessions normalize G0/N1 fallback SNR onto the 2500 Hz
    // wide scale (`-7.8 dB`), so keep `rx_log.narrow_only` authoritative rather than switching a
    // wide G0/N1 fallback session onto the 400 Hz narrow reference bandwidth.
    let narrow_only = if rx_log.is_sack_synthesized {
        rx_log.narrow_only
    } else {
        rx_log.narrow_only
            || (!eval_rx.is_empty()
                && eval_rx
                    .iter()
                    .all(|r| parse_gear_str(&r.gear).is_some_and(|g| g.is_narrow())))
    };

    let occ_bw_hz = if narrow_only { 400.0 } else { 2400.0 };
    let snr_ref_bw_hz = if narrow_only { 400.0 } else { REF_NOISE_BW_HZ };
    let turnaround = meta.and_then(|m| m.ptt_turnaround_sec).unwrap_or(0.30);
    let mean_eval_snr = eval_rx.iter().map(|r| r.snr_db).sum::<f64>() / (eval_rx.len() as f64);
    let rev_ctrl = if narrow_only {
        // On-air narrow `rx` logs record `est_snr_db` directly on the 400 Hz scale (`snr_ref_bw_hz = 400.0`).
        // Match `runner.rs` and live Short-SACK switching: use Robust BPSK (`G0`) below 6.5 dB, else Fast QPSK (`N1`).
        if mean_eval_snr < 6.5 {
            GearId::G0
        } else {
            GearId::N1
        }
    } else if mean_eval_snr >= 8.0 {
        GearId::G2
    } else {
        GearId::G1
    };

    let mut sh_sum = 0.0f64;
    let mut ppv_sum = 0.0f64;
    let mut g_phy_sum = 0.0f64;
    let mut g_l2_sum = 0.0f64;
    let mut snr_sum = 0.0f64;
    let mut tau_sum = 0.0f64;
    let mut dop_sum = 0.0f64;
    let mut evms = Vec::new();
    let mut gear_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut rv_hist: BTreeMap<u8, usize> = BTreeMap::new();
    let mut undergear_n = 0usize;
    let mut rx_ok_n = 0usize;
    let mut bytes_rx_wire = 0usize;

    for r in &eval_rx {
        let sh = shannon_from_h_profile_db(occ_bw_hz, r.snr_db, snr_ref_bw_hz, &r.h_profile_db);
        let h_lin: Vec<f64> = r
            .h_profile_db
            .iter()
            .map(|&d| 10.0_f64.powf((d as f64) / 10.0))
            .collect();
        let bw_shift = 10.0 * (snr_ref_bw_hz / occ_bw_hz).log10();
        let ppv = ohf_ppv_ceiling_bps(narrow_only, r.snr_db + bw_shift, &h_lin);
        // Note: `r.snr_db` for narrow-only on-air logs is already the receiver's 400-baud `est_snr_db`
        // (`snr_ref_bw_hz = 400.0`), matching `evaluate_genie_ceilings(..., narrow_only=true)` directly
        // without the `+7.8 dB` 2500->400 Hz conversion that `runner.rs` applies to `post_blanker_snr_db`.
        // Subtract thermal noise from logged total post-EQ EVM so we only pass the excess PA/IF
        // distortion floor, and avoid treating static SSB DSP filter group delay as Rayleigh fading.
        let excess_pa_evm = excess_hardware_evm_db(r.snr_db, r.evm_db);
        let (eff_tau_ms, eff_dop_hz) = effective_on_air_fading_params(r);
        let ge = evaluate_genie_ceilings(
            r.snr_db,
            excess_pa_evm,
            eff_tau_ms,
            eff_dop_hz,
            narrow_only,
            turnaround,
            0.015,
            rev_ctrl,
        );

        sh_sum += sh;
        ppv_sum += ppv;
        g_phy_sum += ge.genie_phy_bps;
        g_l2_sum += ge.genie_l2_bps;
        snr_sum += r.snr_db;
        tau_sum += r.delay_spread_ms;
        dop_sum += r.doppler_hz;
        if let Some(e) = r.evm_db {
            evms.push(e);
        }
        *gear_hist.entry(r.gear.clone()).or_insert(0) += 1;
        *rv_hist.entry(r.rv).or_insert(0) += 1;
        if r.pay_ok {
            rx_ok_n += 1;
            bytes_rx_wire += r.payload_bytes;
        }
        if let Some(actual_g) = parse_gear_str(&r.gear) {
            if gear_phy_bps(actual_g) < gear_phy_bps(ge.optimal_gear) * 0.95 {
                undergear_n += 1;
            }
        }
    }

    let n_eval = eval_rx.len().max(1) as f64;
    let mean_snr = snr_sum / n_eval;
    let mean_evm = if evms.is_empty() {
        None
    } else {
        Some(evms.iter().sum::<f64>() / (evms.len() as f64))
    };

    // Compute active transfer duration & payload bytes from paired logs (or RX bursts when grading
    // a single receiver log — never mixing the receiver's own reverse-direction Winlink TX prompts
    // into forward transfer timing!).
    let data_tx: Vec<&ParsedTxEvent> = if paired_tx {
        tx_log
            .tx_events
            .iter()
            .filter(|t| matches!(t.ftype.as_str(), "DATA" | "DATA_BURST"))
            .collect()
    } else {
        Vec::new()
    };

    let mut all_activity_ts: Vec<f64> = Vec::new();
    for t in &tx_log.tx_events {
        all_activity_ts.push(t.ts_sec);
        if t.dur_sec > 0.0 {
            all_activity_ts.push(t.ts_sec + t.dur_sec);
        }
    }
    let rx_peer_hint = eval_rx
        .iter()
        .find(|r| r.pay_ok && !r.src.is_empty())
        .map(|r| r.src.as_str())
        .unwrap_or("");
    for r in &tx_log.rx_events {
        // Ignore non-header QRN false triggers, beacons, and unrelated third-party traffic so a
        // busy band doesn't mask a genuine silent operator pause; keep HDR_ONLY (may be our peer).
        if !r.hdr_ok || r.ftype == "BEACON" {
            continue;
        }
        let relevant = !r.pay_ok
            || tx_log.callsign.is_empty()
            || same_station(&r.dst, &tx_log.callsign)
            || same_station(&r.src, &tx_log.callsign)
            || (!rx_peer_hint.is_empty() && same_station(&r.src, rx_peer_hint));
        if relevant {
            all_activity_ts.push(r.ts_sec);
        }
    }
    for &(t, d) in &tx_log.cw_id_events {
        all_activity_ts.push(t);
        if d > 0.0 {
            all_activity_ts.push(t + d);
        }
    }
    if let Some(b) = log_b {
        // Only merge `log_b` activity when it shares `tx_log`'s clock (SACK-synthesized) or both
        // logs have absolute UTC origins so we can align `log_b` onto `tx_log`'s clock.
        let b_offset = if b.is_sack_synthesized {
            Some(0.0)
        } else {
            tx_log
                .start_unix_sec
                .zip(b.start_unix_sec)
                .map(|(ta, tb)| tb - ta)
        };
        if let Some(off) = b_offset {
            for t in &b.tx_events {
                all_activity_ts.push(t.ts_sec + off);
                if t.dur_sec > 0.0 {
                    all_activity_ts.push(t.ts_sec + t.dur_sec + off);
                }
            }
            for r in &b.rx_events {
                if r.hdr_ok && r.ftype != "BEACON" {
                    all_activity_ts.push(r.ts_sec + off);
                }
            }
            for &(t, d) in &b.cw_id_events {
                all_activity_ts.push(t + off);
                if d > 0.0 {
                    all_activity_ts.push(t + d + off);
                }
            }
        }
    }

    let fwd_intervals: Vec<(f64, f64)> = if !data_tx.is_empty() {
        data_tx
            .iter()
            .map(|t| (t.ts_sec, t.ts_sec + t.dur_sec.max(0.5)))
            .collect()
    } else {
        eval_rx
            .iter()
            .map(|r| {
                let dur = parse_gear_str(&r.gear)
                    .map(|g| exact_burst_duration_sec(g, r.payload_bytes.max(32), r.rv))
                    .unwrap_or(2.0);
                // Do not clamp start to 0.0: rebased sessions start at ts_sec = 0.0 and
                // `compute_active_transfer_time` uses differences only.
                (r.ts_sec - dur, r.ts_sec)
            })
            .collect()
    };
    let (transfer_time_sec, idle_pause_sec) =
        compute_active_transfer_time(&fwd_intervals, &all_activity_ts, opts.max_idle_gap_sec);

    let est_app_bytes = meta
        .and_then(|m| m.payload_bytes)
        .unwrap_or_else(|| bytes_rx_wire.saturating_sub(rx_ok_n * 24));
    let tx_fwd_count = if !data_tx.is_empty() {
        data_tx.len()
    } else {
        eval_rx.len()
    };

    // Compute extra HARQ / retransmission airtime without double-counting:
    //  - Every `rv > 0` burst is incremental redundancy repair airtime beyond the initial RV0.
    //  - For `rv == 0` bursts of a given `seq`: if that `seq` was eventually decoded (either at
    //    RV0 or after RV>0 soft-combining), one RV0 contributed to the delivery and any extra
    //    duplicate RV0s were wasted retries; if `seq` was never decoded, all its RV0s were wasted.
    let acked_seqs: std::collections::HashSet<u16> = eval_rx
        .iter()
        .filter(|r| r.pay_ok)
        .map(|r| r.seq)
        .collect();
    let harq_retry_air_sec: f64 = if !data_tx.is_empty() {
        let mut rv0_kept: std::collections::HashSet<u16> = std::collections::HashSet::new();
        data_tx
            .iter()
            .filter(|t| {
                if t.rv > 0 {
                    true
                } else if acked_seqs.contains(&t.seq) {
                    // First RV0 for an eventually-delivered seq is useful; any extra RV0 is a retry.
                    !rv0_kept.insert(t.seq)
                } else {
                    true
                }
            })
            .map(|t| t.dur_sec)
            .sum::<f64>()
    } else {
        let mut rv0_failed_kept_for_repair: std::collections::HashSet<u16> =
            std::collections::HashSet::new();
        let rv_repaired_seqs: std::collections::HashSet<u16> = eval_rx
            .iter()
            .filter(|r| r.pay_ok && r.rv > 0)
            .map(|r| r.seq)
            .collect();
        eval_rx
            .iter()
            .filter(|r| {
                if r.rv > 0 {
                    true
                } else if !r.pay_ok {
                    // If this failed RV0 soft-combined into a later RV>0 decode, only the RV>0
                    // burst is extra airtime; count additional failed RV0s or unrepaired failures.
                    !(rv_repaired_seqs.contains(&r.seq) && rv0_failed_kept_for_repair.insert(r.seq))
                } else {
                    false
                }
            })
            .map(|r| {
                parse_gear_str(&r.gear)
                    .map(|g| exact_burst_duration_sec(g, r.payload_bytes.max(32), r.rv))
                    .unwrap_or(2.0)
            })
            .sum::<f64>()
    };

    // Separate real ACK timeouts from immediate HARQ NACK -> RV1..3 repairs so an immediate
    // HARQ repair is never billed as a 5 s timeout.
    let timeout_count = if !tx_log.acm_steps.is_empty() && paired_tx {
        tx_log
            .acm_steps
            .iter()
            .filter(|a| a.trigger == "timeout")
            .count()
    } else if !data_tx.is_empty() {
        let harq_repairs = data_tx.iter().filter(|t| t.rv > 0).count();
        tx_fwd_count
            .saturating_sub(rx_ok_n)
            .saturating_sub(harq_repairs)
    } else {
        let harq_repairs = eval_rx.iter().filter(|r| !r.pay_ok || r.rv > 0).count();
        tx_fwd_count
            .saturating_sub(rx_ok_n)
            .saturating_sub(harq_repairs)
    };

    let inferred_src = if !paired_tx {
        eval_rx
            .iter()
            .find(|r| r.pay_ok && !r.src.is_empty())
            .or_else(|| eval_rx.iter().find(|r| !r.src.is_empty()))
            .map(|r| r.src.as_str())
    } else {
        None
    };
    let dir_label = format!(
        "{} -> {}",
        inferred_src.unwrap_or(if tx_log.callsign.is_empty() {
            "A"
        } else {
            &tx_log.callsign
        }),
        if rx_log.callsign.is_empty() { "B" } else { &rx_log.callsign }
    );

    let scorecard = build_scorecard(ScorecardInputs {
        scenario_name: name.to_owned(),
        narrow_only,
        data_direction: dir_label,
        shannon_rx_bps: sh_sum / n_eval,
        // On-air RX observes received average power; PEP reference is ~+7 dB higher on Class AB
        shannon_pep_bps: (sh_sum / n_eval) * 1.15,
        ppv_finite_block_bps: ppv_sum / n_eval,
        genie_phy_bps: g_phy_sum / n_eval,
        genie_l2_bps: g_l2_sum / n_eval,
        mean_rx_snr_db: mean_snr,
        mean_pep_snr_db: mean_snr + 7.0,
        mean_evm_db: mean_evm,
        mean_delay_spread_ms: tau_sum / n_eval,
        mean_doppler_hz: dop_sum / n_eval,
        connected: !eval_rx.is_empty(),
        completed: rx_ok_n > 0,
        sha256_ok: rx_ok_n > 0,
        bytes_target: est_app_bytes,
        bytes_delivered: est_app_bytes,
        connect_time_sec: None,
        transfer_time_sec,
        total_qso_time_sec: transfer_time_sec,
        tx_bursts_fwd: tx_fwd_count,
        rx_ok_fwd: rx_ok_n,
        tx_bursts_rev: log_b.map_or(0, |b| b.tx_events.len()),
        rx_ok_rev: tx_log
            .rx_events
            .iter()
            .filter(|r| r.pay_ok && matches!(r.ftype.as_str(), "SACK" | "SHORT_SACK"))
            .count(),
        harq_rv_hist: rv_hist,
        gear_hist,
        timeout_count,
        ack_timeout_sec: 5.0,
        busy_hold_sec: 0.0,
        cw_id_sec: tx_log.cw_id_sec + log_b.map_or(0.0, |b| b.cw_id_sec),
        harq_retry_air_sec,
        acm_undergear_frac: (undergear_n as f64) / n_eval,
    });

    // Optional climatological propagation envelope + optional voacapl cross-check
    let (propagation, voacap, snr_vs_prop_median_db) = if let Some(m) = meta {
        let sw = space_weather.cloned().unwrap_or_default();
        let q = PropagationQuery {
            grid_tx: m.grid_a.clone(),
            grid_rx: m.grid_b.clone(),
            freq_mhz: m.freq_mhz,
            tx_power_w: m.tx_power_a_w,
            tx_ant_gain_dbi: m.ant_gain_a_dbi,
            rx_ant_gain_dbi: m.ant_gain_b_dbi,
            rx_noise_env: NoiseEnvironment::from_str_loose(&m.rx_noise_env),
            utc_hour: m.utc_hour.or(rx_log.start_utc_hour).unwrap_or(18.0),
            utc_year_month: rx_log.start_utc_year_month.or(tx_log.start_utc_year_month),
            space_weather: sw,
        };
        let env = predict_propagation_envelope(&q);
        let delta = (mean_snr + 7.0) - env.snr_50_db;
        let v_opt = if enable_voacap {
            run_optional_voacapl(&q).ok()
        } else {
            None
        };
        (Some(env), v_opt, Some(delta))
    } else {
        (None, None, None)
    };

    Ok(OnAirGradeReport {
        scorecard,
        propagation,
        voacap,
        snr_vs_prop_median_db,
        idle_pause_sec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[test]
    fn oversized_bundle_session_log_is_refused_not_read_whole() {
        let line = r#"{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S"}"#;
        // Highly compressible (zip-bomb-like) entry: ~1.4 MB decompressed, a few KB on disk.
        let body = format!("{line}\n").repeat(20_000);
        let p = std::env::temp_dir().join(format!("ohf_zip_cap_test_{}.zip", std::process::id()));
        {
            let mut zw = ZipWriter::new(File::create(&p).unwrap());
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("logs/ohf_session_20261210_180000Z.jsonl", opts).unwrap();
            zw.write_all(body.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        assert!(fs::metadata(&p).unwrap().len() < 64 * 1024);

        let err = load_session_input_capped(&p, 64 * 1024).unwrap_err();
        let ok = load_session_input_capped(&p, body.len() as u64);
        let _ = fs::remove_file(&p);
        assert!(err.contains("exceeds"), "{err}");
        assert_eq!(ok.unwrap().0.callsign, "NT7S");
    }
}
