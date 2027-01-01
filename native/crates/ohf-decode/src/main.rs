//! `ohfd-decode` — Standalone headless OHFD30 / OHFD60 / OHFD120 weak-signal decoder CLI.
//!
//! Designed for SDR skimmers and automated monitors (KiwiSDR `kiwirecorder.py`, OpenWebRX+,
//! KA9Q-radio `radiod`, `rtl_fm`, `wsprdaemon`, GQRX/SDR++ UDP, or offline WAV files).
//! Zero soundcard, GUI, ALSA, or serial-port dependencies.

mod audio;
mod ka9q;
mod pskreporter;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};
use num_complex::Complex64;
use ohf_igate::{
    DialsFreqSourceFn, DirectoryConfig, IgateConfig, OhfIgate, OhfdDecodeEvent,
    OhfdDirectoryClient, PskForwardFn,
};
use ohf_phy::{
    decode_ohfd_baseband, ohfd_checkin_status_label, ohfd_emcomm_net_mode_label,
    ohfd_idx_to_band_freq_hz, ohfd_page_ack_reason_label, pack_ohfd_frame, OhfdBalloonGpsTime,
    OhfdControlPayload, OhfdDecodeResult, OhfdDecoderStage, OhfdPayload, OhfdRxConfig, OhfdTier,
    OHFD_BASEBAND_FS_HZ, OHFD_DEFAULT_CENTER_HZ,
};
use ohf_proto::pskreporter::{extract_base_call, is_valid_callsign};
use serde_json::{json, Value};

use crate::audio::{
    is_l16_rtp_payload_type, parse_rtp_packet, read_wav_file, validate_cf32_rate,
    validate_real_rate, BasebandFrontend, SampleByteAccumulator, SampleFormat,
};
use crate::ka9q::{
    parse_ka9q_status_packet, resolve_udp_addr, Ka9qChannelStatus, KA9Q_DEFAULT_RTP_PORT,
    KA9Q_DEFAULT_STAT_PORT, KA9Q_DEMOD_LINEAR,
};
use crate::pskreporter::{PskConfig, PskReporterClient};

const DEDUP_TTL_SEC: f64 = 180.0;
const DEDUP_FREQ_TOL_HZ: f64 = 3.0;
/// Maximum start-sample jitter (4.0 s @ 800 Hz) tolerated when recognizing the exact same
/// physical burst across overlapping rescans of a `StreamScanner` ring buffer.
const DEDUP_SAMPLE_TOL_SAMPLES: u64 = 4 * (OHFD_BASEBAND_FS_HZ as u64);
/// Upper retention bound for entries belonging to a different/expired SSRC scanner.
const DEDUP_MAX_STALE_SCANNER_SEC: f64 = 3600.0;

static NEXT_SCANNER_ID: AtomicU64 = AtomicU64::new(1);
/// Covers one SondeHub `curl` timeout (15 s) + one APRS-IS connect timeout (10 s) + margin.
const IGATE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle duration after which auto-locked RTP SSRC unlocks to follow a `radiod` restart.
const RTP_SSRC_IDLE_UNLOCK: Duration = Duration::from_secs(5);
/// Default OS `SO_RCVBUF` request for `--udp` sockets (1 MiB; Linux doubles up to `2 * rmem_max`).
const DEFAULT_UDP_RCVBUF_BYTES: usize = 1_048_576;
const MIN_UDP_RCVBUF_BYTES: usize = 4_096;
const MAX_UDP_RCVBUF_BYTES: usize = 64 * 1024 * 1024;
/// Default bounded application queue depth between the UDP reader thread and the scan worker.
const DEFAULT_UDP_QUEUE_SEC: f64 = 30.0;
const MIN_UDP_QUEUE_SEC: f64 = 2.0;
const MAX_UDP_QUEUE_SEC: f64 = 300.0;
/// Hard cap on application UDP queue memory so extreme rates/durations cannot exhaust RAM.
const MAX_UDP_APP_QUEUE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum gap duration to zero-fill through the resampler/decimator before resetting the ring.
/// Keeps short drops phase- and timing-continuous without burning seconds of CPU on huge gaps.
const MAX_ZERO_FILL_SEC: u64 = 15;
/// Number of consecutive out-of-order RTP packets before treating the stream as restarted/resynced.
const RTP_OOO_RESYNC_THRESHOLD: u32 = 16;
/// Maximum future RTP packets buffered while waiting for a swapped/reordered packet.
const RTP_REORDER_MAX_PACKETS: usize = 8;
/// Maximum time to hold future RTP packets before declaring the missing sequence lost.
const RTP_REORDER_HOLD_TIMEOUT: Duration = Duration::from_millis(100);
/// Default idle timeout before expiring an inactive SSRC from `--ka9q` workers and status map.
const KA9Q_DEFAULT_IDLE_SSRC_TIMEOUT: Duration = Duration::from_secs(180);
/// Default hard cap on concurrent per-SSRC decode workers in `--ka9q` mode.
const KA9Q_DEFAULT_MAX_WORKERS: usize = 32;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliFormat {
    S16le,
    S16be,
    F32le,
    Cf32,
}

impl From<CliFormat> for SampleFormat {
    fn from(v: CliFormat) -> Self {
        match v {
            CliFormat::S16le => SampleFormat::S16Le,
            CliFormat::S16be => SampleFormat::S16Be,
            CliFormat::F32le => SampleFormat::F32Le,
            CliFormat::Cf32 => SampleFormat::Cf32,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "ohfd-decode",
    version,
    about = "Standalone headless OHFD30/OHFD60/OHFD120 decoder for KiwiSDR, OpenWebRX+, KA9Q-radio, RTL-SDR, and WAV files"
)]
struct Cli {
    /// Offline WAV file to decode in batch mode (same as --wav).
    #[arg(value_name = "WAV_FILE")]
    positional_wav: Option<PathBuf>,

    /// Offline WAV file to decode in batch mode.
    #[arg(long = "wav", value_name = "PATH")]
    wav: Option<PathBuf>,

    /// Listen for raw PCM (or RTP with --rtp) on a UDP unicast or IPv4 multicast address or hostname
    /// (e.g. 0.0.0.0:7355, 239.1.2.3:5004, or ohfd-pcm.local; port defaults to 5004 when --rtp is set).
    #[arg(long = "udp", value_name = "HOST[:PORT]")]
    udp: Option<String>,

    /// Native KA9Q-radio (`radiod`) mode: subscribe to a multicast group hostname or IP (e.g. ohfd-pcm.local),
    /// auto-discovering dial frequency, sample rate, and PCM encoding from `radiod` status packets (port 5006).
    /// Decodes all mono linear SSRCs in the group simultaneously unless filtered with --rtp-ssrc.
    #[arg(long = "ka9q", value_name = "GROUP[:PORT]")]
    ka9q: Option<String>,

    /// UDP port for KA9Q-radio `radiod` TLV status packets in --ka9q mode (default: 5006).
    #[arg(long = "ka9q-status-port", default_value_t = KA9Q_DEFAULT_STAT_PORT, value_name = "PORT")]
    ka9q_status_port: u16,

    /// Local IPv4 interface address for joining a multicast --udp/--ka9q group (default: 0.0.0.0).
    #[arg(long = "multicast-iface", default_value = "0.0.0.0")]
    multicast_iface: Ipv4Addr,

    /// Strip RFC 3550 RTP headers on --udp packets (for KA9Q-radio `radiod`; defaults format to s16be L16).
    #[arg(long = "rtp")]
    rtp: bool,

    /// Optional RTP SSRC filter (decimal or 0x hex) when --rtp is set; if omitted, locks to first audio SSRC seen.
    #[arg(long = "rtp-ssrc", value_name = "SSRC")]
    rtp_ssrc: Option<String>,

    /// Requested OS UDP receive buffer (`SO_RCVBUF`) in bytes for --udp mode (0 keeps OS default, default 1048576).
    #[arg(long = "udp-rcvbuf", default_value_t = DEFAULT_UDP_RCVBUF_BYTES, value_name = "BYTES")]
    udp_rcvbuf: usize,

    /// Bounded application queue capacity in seconds of audio between UDP reader and scan worker (2..=300, default 30).
    #[arg(long = "udp-queue-sec", default_value_t = DEFAULT_UDP_QUEUE_SEC, value_name = "SEC")]
    udp_queue_sec: f64,

    /// Input sample rate in Hz for stdin/UDP streams (8000..=384000, default 12000; or 800 for --format cf32).
    #[arg(long = "rate")]
    rate: Option<u32>,

    /// Input sample format for stdin/UDP streams (default: s16le, or s16be when --rtp is set).
    #[arg(long = "format", value_enum)]
    format: Option<CliFormat>,

    /// USB dial frequency (Hz, or k/M suffix: e.g. 14085000, 14085k, 14.085M) for RF spot frequencies & reporting.
    #[arg(long = "dial", value_name = "FREQ")]
    dial: Option<String>,

    /// OHFD sub-band center frequency in USB audio passband (Hz, 400..=3200).
    #[arg(long = "center-hz", default_value_t = OHFD_DEFAULT_CENTER_HZ)]
    center_hz: f64,

    /// Frequency search span around --center-hz (Hz).
    #[arg(long = "search-bw-hz", default_value_t = 220.0)]
    search_bw_hz: f64,

    /// Comma-separated OHFD tiers to search: 30, 60, 120.
    #[arg(long = "tiers", default_value = "30,60,120")]
    tiers: String,

    /// Maximum linear frequency drift to search (Hz/min).
    #[arg(long = "max-drift", default_value_t = 4.0)]
    max_drift: f64,

    /// Maximum OSD order (0..=3).
    #[arg(long = "osd-order", default_value_t = 3)]
    osd_order: u8,

    /// Rolling baseband ring length in seconds for streaming stdin/UDP mode (35..=600, default 130).
    #[arg(long = "ring-sec", default_value_t = 130)]
    ring_sec: usize,

    /// Scan interval in seconds of incoming audio for streaming stdin/UDP mode.
    #[arg(long = "scan-interval", default_value_t = 15.0)]
    scan_interval: f64,

    /// Receiver callsign (required for --pskreporter, --aprs, or --sondehub; placeholder N0CALL rejected).
    #[arg(long = "rx-call", default_value = "")]
    rx_call: String,

    /// Receiver 4- or 6-char Maidenhead grid (required for --pskreporter; optional for --sondehub uploader location).
    #[arg(long = "rx-grid", default_value = "")]
    rx_grid: String,

    /// Receiver antenna description reported to PSKReporter.
    #[arg(long = "antenna", default_value = "")]
    antenna: String,

    /// Receiver/rig description reported to PSKReporter (e.g. "KiwiSDR", "RX888").
    #[arg(long = "rig", default_value = "")]
    rig: String,

    /// Append canonical UTC daily JSONL logs (`ohfd_decodes_YYYY-MM-DD.jsonl`) into this directory.
    #[arg(long = "log-dir", value_name = "DIR")]
    log_dir: Option<PathBuf>,

    /// Print compact human-readable decode summaries to stderr alongside stdout JSONL.
    #[arg(long = "pretty")]
    pretty: bool,

    /// Suppress JSONL output on stdout (useful when only logging/reporting).
    #[arg(long = "quiet")]
    quiet: bool,

    /// Opt-in: report OHFD spots to PSKReporter (requires --dial, --rx-call, --rx-grid).
    #[arg(long = "pskreporter")]
    pskreporter: bool,

    /// Opt-in: gate OHFD telemetry frames to APRS-IS (requires --rx-call and OHF_APRS_PASSCODE env var).
    #[arg(long = "aprs")]
    aprs: bool,

    /// Opt-in (experimental): upload OHFD Schema 1 balloon telemetry to SondeHub Amateur (requires --rx-call).
    /// Note: experimental until Schema 1 carries a payload-originated UTC timestamp for multi-receiver deduplication (#169).
    #[arg(long = "sondehub")]
    sondehub: bool,

    /// Opt-in: report live skimmer heartbeats & OHFD spots to an OHFD directory (e.g. https://ohfd.org).
    /// Requires --dial, valid --rx-call, and --rx-grid. Optional OHF_DIRECTORY_TOKEN env var claims ownership.
    #[arg(long = "directory-url", value_name = "URL")]
    directory_url: Option<String>,

    /// Optional public HTTPS station page URL reported in directory heartbeats (e.g. IonoSpotter / KiwiSDR link).
    #[arg(long = "directory-web-url", default_value = "")]
    directory_web_url: String,

    /// When --directory-url is set, send skimmer presence heartbeats only (do not POST decoded spots).
    #[arg(long = "directory-no-spots")]
    directory_no_spots: bool,
}

fn parse_freq_hz(raw: &str) -> Result<f64, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty frequency".to_owned());
    }
    let (num_str, mult) = if let Some(prefix) = s.strip_suffix(['M', 'm']) {
        (prefix.trim(), 1_000_000.0)
    } else if let Some(prefix) = s.strip_suffix(['k', 'K']) {
        (prefix.trim(), 1_000.0)
    } else {
        (s, 1.0)
    };
    let val: f64 = num_str
        .parse()
        .map_err(|_| format!("invalid --dial frequency '{raw}'"))?;
    let hz = val * mult;
    if !hz.is_finite() || hz <= 0.0 || hz >= 1.0e12 {
        return Err(format!("invalid --dial frequency '{raw}'"));
    }
    Ok(hz)
}

fn parse_ssrc(raw: &str) -> Result<u32, String> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).map_err(|_| format!("invalid --rtp-ssrc '{raw}'"))
    } else {
        s.parse::<u32>()
            .map_err(|_| format!("invalid --rtp-ssrc '{raw}'"))
    }
}

fn parse_tiers(raw: &str) -> Result<Vec<OhfdTier>, String> {
    let mut out = Vec::new();
    for tok in raw.split(',') {
        let t = tok.trim().to_ascii_uppercase();
        let tier = match t.as_str() {
            "30" | "OHFD30" | "D30" => OhfdTier::Ohfd30,
            "60" | "OHFD60" | "D60" => OhfdTier::Ohfd60,
            "120" | "OHFD120" | "D120" => OhfdTier::Ohfd120,
            "" => continue,
            _ => return Err(format!("unknown OHFD tier '{tok}' (use 30, 60, 120)")),
        };
        if !out.contains(&tier) {
            out.push(tier);
        }
    }
    if out.is_empty() {
        return Err("at least one OHFD tier must be enabled".to_owned());
    }
    Ok(out)
}

fn validate_center_hz(center_hz: f64, fs_in: Option<u32>) -> Result<(), String> {
    if !center_hz.is_finite() || !(400.0..=3_200.0).contains(&center_hz) {
        return Err(format!(
            "invalid --center-hz {center_hz} (must be finite and in 400..=3200 Hz)"
        ));
    }
    if let Some(fs) = fs_in {
        let max_center = (fs as f64) * 0.5 - 150.0;
        if center_hz > max_center {
            return Err(format!(
                "--center-hz {center_hz} Hz exceeds Nyquist margin for --rate {fs} Hz (max {max_center:.0} Hz)"
            ));
        }
    }
    Ok(())
}

fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year as i32, m as u32, d as u32)
}

fn utc_parts_at(t: SystemTime) -> (i32, u32, u32, u32, u32, u32, u32) {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let (y, mo, d) = civil_from_days(days);
    (y, mo, d, sod / 3600, (sod % 3600) / 60, sod % 60, dur.subsec_millis())
}

fn utc_rfc3339_ms(t: SystemTime) -> String {
    let (y, mo, d, hh, mm, ss, ms) = utc_parts_at(t);
    format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

fn utc_day_string(t: SystemTime) -> String {
    let (y, mo, d, _, _, _, _) = utc_parts_at(t);
    format!("{y:04}-{mo:02}-{d:02}")
}

fn frame_start_utc(window_end: SystemTime, window_sec: f64, start_sec: f64) -> Option<String> {
    let back = window_sec - start_sec;
    if !back.is_finite() || back < 0.0 {
        return None;
    }
    let t = window_end.checked_sub(Duration::from_secs_f64(back))?;
    let rounded = t.checked_add(Duration::from_millis(500))?;
    let (y, mo, d, hh, mm, ss, _) = utc_parts_at(rounded);
    Some(format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
}

/// Matches `ohf-modemd/src/ohfd.rs::stage_label` (`"BP"`, `"OSD1"`, `"OSD2"`, `"OSD3"`).
fn stage_label(stage: OhfdDecoderStage) -> String {
    match stage {
        OhfdDecoderStage::Bp => "BP".to_owned(),
        OhfdDecoderStage::Osd(ord) => format!("OSD{ord}"),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Canonical payload JSON matching `ohf-modemd/src/ohfd.rs::ohfd_payload_to_json`.
fn ohfd_payload_to_json(payload: &OhfdPayload) -> (u8, Value) {
    match payload {
        OhfdPayload::Beacon { caps, tag } => {
            (0, json!({ "kind": "beacon", "caps": caps, "tag": tag }))
        }
        OhfdPayload::Balloon {
            gps_time,
            grid8_suffix,
            altitude_m,
            temp_c,
            voltage_mv,
            speed_kt,
        } => (
            1,
            json!({
                "kind": "balloon",
                "gps_even_sec": gps_time.even_sec(),
                "gps_live": gps_time.is_live(),
                "gps_stale": matches!(gps_time, OhfdBalloonGpsTime::Stale),
                "grid8_suffix": grid8_suffix,
                "altitude_m": altitude_m,
                "temp_c": temp_c,
                "voltage_mv": voltage_mv,
                "speed_kt": speed_kt,
            }),
        ),
        OhfdPayload::Weather {
            voltage_dv,
            temp_tenths_c,
            pressure_hpa,
            humidity_pct,
            wind_kt,
            alarm_flags,
        } => (
            2,
            json!({
                "kind": "weather",
                "voltage_v": voltage_dv.map(|d| (d as f64) / 10.0),
                "temp_c": temp_tenths_c.map(|t| (t as f64) / 10.0),
                "pressure_hpa": pressure_hpa,
                "humidity_pct": humidity_pct,
                "wind_kt": wind_kt,
                "alarm_flags": alarm_flags,
            }),
        ),
        OhfdPayload::AprsTelemetry { ch, digital_bits } => (
            3,
            json!({ "kind": "aprs_telemetry", "ch": ch, "digital_bits": digital_bits }),
        ),
        OhfdPayload::ShortText { category, text } => (
            4,
            json!({ "kind": "short_text", "category": category, "text": text }),
        ),
        OhfdPayload::SelfSpot {
            freq_idx,
            mode,
            activity,
        } => {
            let (band, freq_hz) = match freq_idx.and_then(ohfd_idx_to_band_freq_hz) {
                Some((b, f)) => (Some(b), Some(f)),
                None => (None, None),
            };
            (
                5,
                json!({
                    "kind": "self_spot",
                    "freq_idx": freq_idx,
                    "freq_hz": freq_hz,
                    "band": band,
                    "mode_id": mode.as_u8(),
                    "mode": mode.label(),
                    "activity_ref": activity.pack_19().unwrap_or(0x7FFFF),
                    "activity": activity.display_ref(),
                }),
            )
        }
        OhfdPayload::PrecisionPos {
            lat_sub7,
            lon_sub7,
            course_deg,
            speed_kt,
            voltage_dv,
            temp_c,
            check_in_status,
        } => (
            6,
            json!({
                "kind": "precision_pos",
                "lat_sub7": lat_sub7,
                "lon_sub7": lon_sub7,
                "course_deg": course_deg,
                "speed_kt": speed_kt,
                "voltage_v": voltage_dv.map(|d| (d as f64) / 10.0),
                "temp_c": temp_c,
                "check_in_status": check_in_status,
                "check_in_status_label": ohfd_checkin_status_label(*check_in_status),
            }),
        ),
        OhfdPayload::Control(ctrl) => {
            let val = match ctrl {
                OhfdControlPayload::PageAck {
                    target_call,
                    reason,
                } => json!({
                    "kind": "page_ack",
                    "sub_id": 0,
                    "target_call": target_call,
                    "reason": reason,
                    "reason_label": ohfd_page_ack_reason_label(*reason),
                }),
                OhfdControlPayload::EmcommSitrep {
                    severity,
                    needs_mask,
                    headcount_bucket,
                    battery_dv,
                    net_freq_idx,
                    net_mode,
                } => {
                    let (net_band, net_freq_hz) =
                        match net_freq_idx.and_then(ohfd_idx_to_band_freq_hz) {
                            Some((b, f)) => (Some(b), Some(f)),
                            None => (None, None),
                        };
                    json!({
                        "kind": "emcomm_sitrep",
                        "sub_id": 1,
                        "severity": severity,
                        "needs_mask": needs_mask,
                        "headcount_bucket": headcount_bucket,
                        "battery_v": battery_dv.map(|d| (d as f64) / 10.0),
                        "net_freq_idx": net_freq_idx,
                        "net_freq_hz": net_freq_hz,
                        "net_band": net_band,
                        "net_mode": net_mode,
                        "net_mode_label": ohfd_emcomm_net_mode_label(*net_mode),
                    })
                }
                OhfdControlPayload::ExtendedCall {
                    call_suffix,
                    caps,
                    aux11,
                } => json!({
                    "kind": "extended_call",
                    "sub_id": 2,
                    "call_suffix": call_suffix,
                    "caps": caps,
                    "aux11": aux11,
                }),
                OhfdControlPayload::Reserved { sub_id, bits35 } => json!({
                    "kind": "control_reserved",
                    "sub_id": sub_id,
                    "bits35_hex": format!("0x{bits35:09X}"),
                }),
                OhfdControlPayload::Raw { bits35 } => json!({
                    "kind": "raw",
                    "sub_id": 7,
                    "bits35_hex": format!("0x{bits35:09X}"),
                }),
            };
            (7, val)
        }
    }
}

struct DedupEntry {
    full_call: String,
    seq: u8,
    tier: OhfdTier,
    carrier_hz: f64,
    wall_ts: Instant,
    /// Optional `(scanner_id, abs_start_sample)` pinning this decode to its physical position in
    /// the originating `StreamScanner` ring buffer so stalled/slow streams can never re-emit the
    /// exact same audio samples after `DEDUP_TTL_SEC` expires.
    ring_pos: Option<(u64, u64)>,
}

struct DedupCache {
    seen: Vec<DedupEntry>,
}

impl DedupCache {
    fn new() -> Self {
        Self { seen: Vec::new() }
    }

    fn is_new(
        &mut self,
        full_call: &str,
        seq: u8,
        tier: OhfdTier,
        carrier_hz: f64,
        now: Instant,
        ring_ctx: Option<(u64, u64, u64)>,
    ) -> bool {
        let ttl = Duration::from_secs_f64(DEDUP_TTL_SEC);
        let max_stale = Duration::from_secs_f64(DEDUP_MAX_STALE_SCANNER_SEC);
        self.seen.retain(|entry| {
            let elapsed = now.saturating_duration_since(entry.wall_ts);
            if elapsed <= ttl {
                return true;
            }
            match (entry.ring_pos, ring_ctx) {
                (Some((e_sid, e_abs)), Some((cur_sid, cur_win_start, _))) if e_sid == cur_sid => {
                    e_abs.saturating_add(DEDUP_SAMPLE_TOL_SAMPLES) >= cur_win_start
                }
                (Some(_), _) => elapsed <= max_stale,
                (None, _) => false,
            }
        });
        if self.seen.iter().any(|e| {
            if e.full_call != full_call
                || e.seq != seq
                || e.tier != tier
                || (e.carrier_hz - carrier_hz).abs() > DEDUP_FREQ_TOL_HZ
            {
                return false;
            }
            let same_ring_burst = match (e.ring_pos, ring_ctx) {
                (Some((e_sid, e_abs)), Some((cur_sid, _, cur_abs))) if e_sid == cur_sid => {
                    e_abs.abs_diff(cur_abs) <= DEDUP_SAMPLE_TOL_SAMPLES
                }
                _ => false,
            };
            let within_ttl = now.saturating_duration_since(e.wall_ts) <= ttl;
            same_ring_burst || within_ttl
        }) {
            return false;
        }
        self.seen.push(DedupEntry {
            full_call: full_call.to_owned(),
            seq,
            tier,
            carrier_hz,
            wall_ts: now,
            ring_pos: ring_ctx.map(|(sid, _, abs_s)| (sid, abs_s)),
        });
        true
    }
}

struct OutputPipeline {
    dial_hz: Option<f64>,
    center_hz: f64,
    rx_call: String,
    rx_grid: String,
    pretty: bool,
    quiet: bool,
    log_dir: Option<PathBuf>,
    psk: Option<Arc<PskReporterClient>>,
    igate: Option<OhfIgate>,
    directory: Option<OhfdDirectoryClient>,
    dedup: DedupCache,
    total_decodes: u64,
}

impl OutputPipeline {
    fn emit(
        &mut self,
        res: &OhfdDecodeResult,
        window_end: Option<SystemTime>,
        window_sec: f64,
        deduplicate: bool,
        ring_ctx: Option<(u64, u64, u64)>,
    ) {
        let carrier_hz = self.center_hz + res.carrier_offset_hz;
        let dedup_freq_hz = self.dial_hz.map_or(carrier_hz, |d| d + carrier_hz);
        let full_call = res.frame.full_callsign();
        if deduplicate
            && !self.dedup.is_new(
                &full_call,
                res.frame.seq,
                res.tier,
                dedup_freq_hz,
                Instant::now(),
                ring_ctx,
            )
        {
            return;
        }
        self.total_decodes += 1;

        let now_sys = window_end.unwrap_or_else(SystemTime::now);
        let ts_utc = utc_rfc3339_ms(now_sys);
        let fstart = window_end.and_then(|end| frame_start_utc(end, window_sec, res.start_sec));
        let rf_freq_hz = self.dial_hz.map(|d| d + carrier_hz);
        let (schema, payload_json) = ohfd_payload_to_json(&res.frame.payload);
        let raw_hex = pack_ohfd_frame(&res.frame)
            .map(|b| hex_encode(&b))
            .unwrap_or_default();
        let stage = stage_label(res.decoder_stage);

        let event = OhfdDecodeEvent {
            ts_utc,
            frame_start_utc: fstart,
            reporter_callsign: self.rx_call.clone(),
            reporter_grid: self.rx_grid.clone(),
            mode: res.tier.mode_name().to_owned(),
            rf_freq_hz,
            carrier_hz: (carrier_hz * 100.0).round() / 100.0,
            snr_2500_db: (res.snr_2500_db * 10.0).round() / 10.0,
            drift_hz_per_min: (res.drift_hz_per_min * 100.0).round() / 100.0,
            decoder_stage: stage,
            full_callsign: full_call.clone(),
            grid: res.frame.grid.clone(),
            power_dbm: res.frame.power_dbm,
            seq: res.frame.seq,
            schema,
            payload: payload_json,
            raw_hex,
        };

        let line = serde_json::to_string(&event).unwrap_or_default();
        if !self.quiet {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "{line}");
            let _ = stdout.flush();
        }
        if self.pretty {
            let rf_str = rf_freq_hz
                .map(|f| format!("{:.6} MHz", f / 1e6))
                .unwrap_or_else(|| format!("{:.1} Hz", carrier_hz));
            let pwr_str = event
                .power_dbm
                .map(|p| format!("{p:+} dBm"))
                .unwrap_or_else(|| "N/A".to_owned());
            let grid_str = event.grid.as_deref().unwrap_or("NO_FIX");
            eprintln!(
                "[{}] {:7} {:10} {:6} {:>7} snr={:+5.1} dB drift={:+4.2} Hz/m {} ({}) {}",
                event.ts_utc,
                event.mode,
                event.full_callsign,
                grid_str,
                pwr_str,
                event.snr_2500_db,
                event.drift_hz_per_min,
                rf_str,
                event.decoder_stage,
                event.payload
            );
        }
        if let Some(ref dir) = self.log_dir {
            append_daily_jsonl(dir, now_sys, &line);
        }
        if let Some(ref dir_client) = self.directory {
            dir_client.submit_spot(event.clone());
        }
        if let Some(ref ig) = self.igate {
            ig.submit_ohfd(event);
        } else if let Some(ref psk) = self.psk {
            psk.submit_ohfd(&event);
        }
    }

    fn shutdown(&mut self) {
        // Drain OhfIgate first so any forwarded PSKReporter spots reach PskReporterClient
        // before we explicitly flush and stop PskReporterClient.
        if let Some(ig) = self.igate.take() {
            ig.drain_and_stop(IGATE_DRAIN_TIMEOUT);
        }
        if let Some(dir_client) = self.directory.take() {
            dir_client.drain_and_stop(Duration::from_secs(20));
        }
        if let Some(psk) = self.psk.take() {
            psk.stop();
        }
        if self.pretty {
            eprintln!("[ohfd-decode] total decodes: {}", self.total_decodes);
        }
    }
}

fn append_daily_jsonl(dir: &Path, now: SystemTime, line: &str) {
    if let Err(e) = fs::create_dir_all(dir) {
        eprintln!("[ohfd-decode] create log dir {}: {e}", dir.display());
        return;
    }
    let path = dir.join(format!("ohfd_decodes_{}.jsonl", utc_day_string(now)));
    match OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut f) => {
            let _ = writeln!(f, "{line}");
        }
        Err(e) => {
            eprintln!("[ohfd-decode] open {}: {e}", path.display());
        }
    }
}

struct StreamScanner {
    scanner_id: u64,
    ring: VecDeque<Complex64>,
    total_ring_samples: u64,
    ring_cap: usize,
    scan_every_samples: usize,
    since_scan: usize,
    rx_cfg: OhfdRxConfig,
}

impl StreamScanner {
    fn new(ring_sec: usize, scan_interval_sec: f64, rx_cfg: OhfdRxConfig) -> Self {
        let clamped_ring = ring_sec.clamp(35, 600);
        let ring_cap = clamped_ring * (OHFD_BASEBAND_FS_HZ as usize);
        let scan_every_samples =
            ((scan_interval_sec.clamp(2.0, 120.0)) * OHFD_BASEBAND_FS_HZ).round() as usize;
        Self {
            scanner_id: NEXT_SCANNER_ID.fetch_add(1, Ordering::Relaxed),
            ring: VecDeque::with_capacity(ring_cap + 2048),
            total_ring_samples: 0,
            ring_cap,
            scan_every_samples,
            since_scan: 0,
            rx_cfg,
        }
    }

    fn push_samples(&mut self, bb: &[Complex64]) {
        for &s in bb {
            if self.ring.len() >= self.ring_cap {
                self.ring.pop_front();
            }
            self.ring.push_back(s);
        }
        self.total_ring_samples = self.total_ring_samples.saturating_add(bb.len() as u64);
        self.since_scan += bb.len();
    }

    fn should_scan(&self) -> bool {
        self.since_scan >= self.scan_every_samples
    }

    fn should_scan_mid_drain(&self) -> bool {
        let half_ring = (self.ring_cap / 2).max(self.scan_every_samples);
        self.since_scan >= half_ring
    }

    fn ring_cap(&self) -> usize {
        self.ring_cap
    }

    fn has_eligible_tier(&self) -> bool {
        self.rx_cfg
            .tiers
            .iter()
            .any(|t| self.ring.len() >= t.frame_samples_800hz())
    }

    fn reset(&mut self) {
        self.ring.clear();
        self.total_ring_samples = self
            .total_ring_samples
            .saturating_add(self.ring_cap as u64);
        self.since_scan = 0;
    }

    fn push_and_maybe_scan(&mut self, bb: &[Complex64], out: &mut OutputPipeline) {
        self.push_samples(bb);
        if self.should_scan() {
            self.since_scan = 0;
            self.run_scan_at(out, SystemTime::now());
        }
    }

    fn run_scan(&mut self, out: &mut OutputPipeline) {
        self.run_scan_at(out, SystemTime::now());
    }

    fn run_scan_at(&mut self, out: &mut OutputPipeline, window_end: SystemTime) {
        self.since_scan = 0;
        // Gate each configured tier on having enough buffered samples to hold a full frame.
        let eligible_tiers: Vec<OhfdTier> = self
            .rx_cfg
            .tiers
            .iter()
            .copied()
            .filter(|t| self.ring.len() >= t.frame_samples_800hz())
            .collect();
        if eligible_tiers.is_empty() {
            return;
        }
        let mut scan_cfg = self.rx_cfg.clone();
        scan_cfg.tiers = eligible_tiers;

        let buf: Vec<Complex64> = self.ring.iter().copied().collect();
        let window_sec = (buf.len() as f64) / OHFD_BASEBAND_FS_HZ;
        let window_start_sample = self.total_ring_samples.saturating_sub(buf.len() as u64);
        let results = decode_ohfd_baseband(&buf, &scan_cfg);
        for res in &results {
            let start_off_samples = if res.start_sec.is_finite() {
                (res.start_sec.clamp(0.0, window_sec) * OHFD_BASEBAND_FS_HZ).round() as u64
            } else {
                0
            };
            let frame_abs_sample = window_start_sample.saturating_add(start_off_samples);
            out.emit(
                res,
                Some(window_end),
                window_sec,
                true,
                Some((self.scanner_id, window_start_sample, frame_abs_sample)),
            );
        }
    }
}

fn run_wav_mode(path: &Path, rx_cfg: &OhfdRxConfig, out: &mut OutputPipeline) -> Result<(), String> {
    let wav = read_wav_file(path)?;
    validate_center_hz(out.center_hz, Some(wav.sample_rate))?;
    let mut fe = BasebandFrontend::new(wav.sample_rate, out.center_hz);
    let mut bb = fe.push_real(&wav.samples);
    bb.extend(fe.flush());
    let window_sec = (bb.len() as f64) / OHFD_BASEBAND_FS_HZ;
    let results = decode_ohfd_baseband(&bb, rx_cfg);
    for res in &results {
        out.emit(res, None, window_sec, false, None);
    }
    Ok(())
}

/// Streaming `stdin` mode using a dedicated reader thread so `SIGTERM`/`SIGINT` wakes up
/// cleanly within 200 ms even if `stdin` is completely idle (`SA_RESTART` safe).
fn run_stdin_mode(
    rate: u32,
    fmt: SampleFormat,
    scanner: &mut StreamScanner,
    out: &mut OutputPipeline,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    if fmt == SampleFormat::Cf32 {
        validate_cf32_rate(rate)?;
    } else {
        validate_real_rate(rate)?;
        validate_center_hz(out.center_hz, Some(rate))?;
    }
    let mut acc = SampleByteAccumulator::new(rate, out.center_hz, fmt);

    let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, String>>(32);
    let stop_reader = Arc::clone(stop);
    let _reader_thread = thread::Builder::new()
        .name("ohfd-stdin-reader".to_owned())
        .spawn(move || {
            let mut stdin = io::stdin().lock();
            let mut buf = vec![0u8; 16_384];
            while !stop_reader.load(Ordering::Relaxed) {
                match stdin.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.send(Err(format!("stdin read error: {e}")));
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("spawn stdin reader: {e}"))?;

    let mut read_err: Option<String> = None;
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(Ok(chunk)) => {
                let bb = acc.push_bytes(&chunk);
                if !bb.is_empty() {
                    scanner.push_and_maybe_scan(&bb, out);
                }
            }
            Ok(Err(e)) => {
                read_err = Some(e);
                break;
            }
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let tail = acc.flush();
    if !tail.is_empty() {
        scanner.push_and_maybe_scan(&tail, out);
    }
    scanner.run_scan(out);
    if let Some(e) = read_err {
        return Err(e);
    }
    Ok(())
}

/// Bind a multicast IPv4 UDP socket with `SO_REUSEADDR` (+ `SO_REUSEPORT` on Unix) bound to
/// the multicast group address itself so multiple `ohfd-decode` instances on port `5004`
/// (`ka9q-radio` `radiod`) never collide (`EADDRINUSE`) or mix bands across groups.
#[cfg(unix)]
fn bind_multicast_v4(mcast: SocketAddrV4, iface: Ipv4Addr) -> Result<UdpSocket, String> {
    use std::os::unix::io::FromRawFd;

    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
    if fd < 0 {
        return Err(format!("socket() failed: {}", io::Error::last_os_error()));
    }
    let one: libc::c_int = 1;
    unsafe {
        if libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_REUSEADDR,
            (&one as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        ) != 0
        {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(format!("setsockopt(SO_REUSEADDR) failed: {err}"));
        }
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd"
        ))]
        {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEPORT,
                (&one as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
        let mut sin: libc::sockaddr_in = std::mem::zeroed();
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = mcast.port().to_be();
        sin.sin_addr = libc::in_addr {
            s_addr: u32::from_ne_bytes(mcast.ip().octets()),
        };
        if libc::bind(
            fd,
            (&sin as *const libc::sockaddr_in).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        ) != 0
        {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(format!("bind({mcast}) failed: {err}"));
        }
    }
    let socket = unsafe { UdpSocket::from_raw_fd(fd) };
    socket
        .join_multicast_v4(mcast.ip(), &iface)
        .map_err(|e| format!("join multicast {} on {}: {e}", mcast.ip(), iface))?;
    Ok(socket)
}

/// On Windows Winsock2, binding directly to a multicast group IP fails with `WSAEADDRNOTAVAIL`;
/// setting `SO_REUSEADDR` before binding `iface:port` (or `0.0.0.0:port`) allows simultaneous
/// band instances on port 5004, and Winsock filters incoming multicast per socket to the
/// joined group(s).
#[cfg(windows)]
fn bind_multicast_v4(mcast: SocketAddrV4, iface: Ipv4Addr) -> Result<UdpSocket, String> {
    use std::os::windows::io::{FromRawSocket, RawSocket};

    const AF_INET: i32 = 2;
    const SOCK_DGRAM: i32 = 2;
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_REUSEADDR: i32 = 0x0004;
    const INVALID_SOCKET: usize = !0;

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[link(name = "ws2_32")]
    extern "system" {
        fn socket(af: i32, sock_type: i32, protocol: i32) -> usize;
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn bind(s: usize, name: *const SockAddrIn, namelen: i32) -> i32;
        fn closesocket(s: usize) -> i32;
        fn WSAGetLastError() -> i32;
    }

    // Ensure Winsock (`WSAStartup`) is initialized via std::net.
    let _init = UdpSocket::bind("0.0.0.0:0")
        .map_err(|e| format!("Winsock init failed: {e}"))?;

    let raw = unsafe { socket(AF_INET, SOCK_DGRAM, 0) };
    if raw == INVALID_SOCKET {
        return Err(format!("Winsock socket() failed: {}", unsafe { WSAGetLastError() }));
    }
    let one: i32 = 1;
    unsafe {
        if setsockopt(
            raw,
            SOL_SOCKET,
            SO_REUSEADDR,
            (&one as *const i32).cast(),
            std::mem::size_of::<i32>() as i32,
        ) != 0
        {
            let err = WSAGetLastError();
            closesocket(raw);
            return Err(format!("setsockopt(SO_REUSEADDR) failed: WSA {err}"));
        }
        let sin = SockAddrIn {
            sin_family: AF_INET as u16,
            sin_port: mcast.port().to_be(),
            sin_addr: u32::from_ne_bytes(iface.octets()),
            sin_zero: [0; 8],
        };
        if bind(
            raw,
            &sin as *const SockAddrIn,
            std::mem::size_of::<SockAddrIn>() as i32,
        ) != 0
        {
            let err = WSAGetLastError();
            closesocket(raw);
            return Err(format!("bind({iface}:{}) failed: WSA {err}", mcast.port()));
        }
    }
    let sock = unsafe { UdpSocket::from_raw_socket(raw as RawSocket) };
    sock.join_multicast_v4(mcast.ip(), &iface)
        .map_err(|e| format!("join multicast {} on {}: {e}", mcast.ip(), iface))?;
    Ok(sock)
}

#[cfg(all(not(unix), not(windows)))]
fn bind_multicast_v4(mcast: SocketAddrV4, iface: Ipv4Addr) -> Result<UdpSocket, String> {
    let s = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, mcast.port())))
        .map_err(|e| format!("UDP multicast bind :{}: {e}", mcast.port()))?;
    s.join_multicast_v4(mcast.ip(), &iface)
        .map_err(|e| format!("join multicast {} on {}: {e}", mcast.ip(), iface))?;
    Ok(s)
}

/// Request `SO_RCVBUF` (when `requested > 0`) and return `(effective_bytes, warning)`.
/// Setting `SO_RCVBUF` is best-effort so restricted environments still run with OS defaults.
/// On BSD/macOS where values above `kern.ipc.maxsockbuf` fail with `ENOBUFS`/`EINVAL` instead of
/// clamping silently like Linux, retries halving the request down to `MIN_UDP_RCVBUF_BYTES`.
#[cfg(unix)]
fn configure_udp_rcvbuf(socket: &UdpSocket, requested: usize) -> (Option<usize>, Option<String>) {
    use std::os::unix::io::AsRawFd;

    let fd = socket.as_raw_fd();
    let mut warning = None;
    if requested > 0 {
        let mut try_req = requested.min(libc::c_int::MAX as usize);
        let mut first_err: Option<io::Error> = None;
        loop {
            let req = try_req as libc::c_int;
            let rc = unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&req as *const libc::c_int).cast(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                )
            };
            if rc == 0 {
                if let Some(ref e) = first_err {
                    warning = Some(format!(
                        "setsockopt(SO_RCVBUF={requested}) failed ({e}); fell back to {try_req} B"
                    ));
                }
                break;
            }
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            let retryable = raw == Some(libc::ENOBUFS) || raw == Some(libc::EINVAL);
            if first_err.is_none() {
                first_err = Some(err);
            }
            if retryable && try_req > MIN_UDP_RCVBUF_BYTES {
                try_req = (try_req / 2).max(MIN_UDP_RCVBUF_BYTES);
                continue;
            }
            if let Some(e) = first_err {
                warning = Some(format!("setsockopt(SO_RCVBUF={requested}) failed: {e}"));
            }
            break;
        }
    }
    let mut eff: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&mut eff as *mut libc::c_int).cast(),
            &mut len,
        )
    };
    let effective = if rc == 0 && eff > 0 {
        Some(eff as usize)
    } else {
        None
    };
    (effective, warning)
}

#[cfg(windows)]
fn configure_udp_rcvbuf(socket: &UdpSocket, requested: usize) -> (Option<usize>, Option<String>) {
    use std::os::windows::io::AsRawSocket;

    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_RCVBUF: i32 = 0x1002;

    #[link(name = "ws2_32")]
    extern "system" {
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn getsockopt(s: usize, level: i32, optname: i32, optval: *mut u8, optlen: *mut i32) -> i32;
        fn WSAGetLastError() -> i32;
    }

    let raw = socket.as_raw_socket() as usize;
    let mut warning = None;
    if requested > 0 {
        let req = requested.min(i32::MAX as usize) as i32;
        let rc = unsafe {
            setsockopt(
                raw,
                SOL_SOCKET,
                SO_RCVBUF,
                (&req as *const i32).cast(),
                std::mem::size_of::<i32>() as i32,
            )
        };
        if rc != 0 {
            warning = Some(format!(
                "setsockopt(SO_RCVBUF={requested}) failed: WSA {}",
                unsafe { WSAGetLastError() }
            ));
        }
    }
    let mut eff: i32 = 0;
    let mut len = std::mem::size_of::<i32>() as i32;
    let rc = unsafe {
        getsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF,
            (&mut eff as *mut i32).cast(),
            &mut len,
        )
    };
    let effective = if rc == 0 && eff > 0 {
        Some(eff as usize)
    } else {
        None
    };
    (effective, warning)
}

#[cfg(all(not(unix), not(windows)))]
fn configure_udp_rcvbuf(_socket: &UdpSocket, _requested: usize) -> (Option<usize>, Option<String>) {
    (None, None)
}

/// Tracks RTP SSRC locking with automatic unlock after `RTP_SSRC_IDLE_UNLOCK` silence
/// (so a `radiod` restart picks up the new SSRC without restarting `ohfd-decode`),
/// and filters non-L16 static payload types when default L16 format is active.
struct RtpStreamLock {
    pinned_ssrc: Option<u32>,
    locked_ssrc: Option<u32>,
    last_pkt: Option<Instant>,
    enforce_l16_pt: bool,
}

impl RtpStreamLock {
    fn new(pinned_ssrc: Option<u32>, enforce_l16_pt: bool) -> Self {
        Self {
            pinned_ssrc,
            locked_ssrc: pinned_ssrc,
            last_pkt: None,
            enforce_l16_pt,
        }
    }

    /// Returns `true` if the stream is already locked onto `ssrc` (with valid L16 PT if enforced).
    fn is_locked_to(&self, payload_type: u8, ssrc: u32) -> bool {
        if self.enforce_l16_pt && !is_l16_rtp_payload_type(payload_type) {
            return false;
        }
        self.last_pkt.is_some() && self.locked_ssrc == Some(ssrc)
    }

    /// Refresh last-packet timestamp for an already-locked SSRC (e.g. post-lock empty RTP packet).
    fn touch(&mut self, now: Instant) {
        self.last_pkt = Some(now);
    }

    /// Returns `(accepted, switched_to_new_ssrc, had_prior_packets)`.
    fn accept(&mut self, payload_type: u8, ssrc: u32, now: Instant) -> (bool, bool, bool) {
        if self.enforce_l16_pt && !is_l16_rtp_payload_type(payload_type) {
            return (false, false, false);
        }
        let had_prior = self.last_pkt.is_some();
        if let Some(want) = self.pinned_ssrc {
            if ssrc == want {
                self.last_pkt = Some(now);
                return (true, false, had_prior);
            }
            return (false, false, false);
        }
        if let Some(cur) = self.locked_ssrc {
            if ssrc == cur {
                self.last_pkt = Some(now);
                return (true, false, had_prior);
            }
            if self
                .last_pkt
                .is_some_and(|t| now.duration_since(t) < RTP_SSRC_IDLE_UNLOCK)
            {
                return (false, false, false);
            }
        }
        self.locked_ssrc = Some(ssrc);
        self.last_pkt = Some(now);
        (true, true, had_prior)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RtpContinuityEvent {
    Contiguous,
    Duplicate,
    OutOfOrder,
    Gap {
        lost_packets: u64,
        missing_samples: usize,
        prev_seq: u16,
        curr_seq: u16,
        ts_delta: i32,
    },
    Resync {
        prev_seq: u16,
        curr_seq: u16,
    },
}

/// Tracks RFC 3550 RTP 16-bit sequence numbers and 32-bit timestamps for a single locked SSRC,
/// detecting missing packets, duplicates, out-of-order arrivals, and timestamp discontinuities.
struct RtpContinuityTracker {
    rate_hz: u32,
    last_seq: Option<u16>,
    last_ts: u32,
    last_pkt_samples: usize,
    /// `Some(true)` once a 1-tick-per-sample RTP clock is observed; `Some(false)` once 2
    /// consecutive identical non-1:1 timestamp steps confirm a non-sample-rate RTP clock.
    ts_matches_samples: Option<bool>,
    last_non1to1_step: Option<u32>,
    last_rx_at: Option<Instant>,
    consecutive_ooo: u32,
}

impl RtpContinuityTracker {
    fn new(rate_hz: u32) -> Self {
        Self {
            rate_hz,
            last_seq: None,
            last_ts: 0,
            last_pkt_samples: 0,
            ts_matches_samples: None,
            last_non1to1_step: None,
            last_rx_at: None,
            consecutive_ooo: 0,
        }
    }

    fn reset(&mut self) {
        self.last_seq = None;
        self.last_ts = 0;
        self.last_pkt_samples = 0;
        self.ts_matches_samples = None;
        self.last_non1to1_step = None;
        self.last_rx_at = None;
        self.consecutive_ooo = 0;
    }

    fn resync_to(&mut self, prev_seq: u16, seq: u16, ts: u32, pkt_samples: usize, now: Instant) -> RtpContinuityEvent {
        self.last_seq = Some(seq);
        self.last_ts = ts;
        self.last_pkt_samples = pkt_samples;
        self.ts_matches_samples = None;
        self.last_non1to1_step = None;
        self.last_rx_at = Some(now);
        self.consecutive_ooo = 0;
        RtpContinuityEvent::Resync {
            prev_seq,
            curr_seq: seq,
        }
    }

    fn observe(
        &mut self,
        seq: u16,
        ts: u32,
        pkt_samples: usize,
        now: Instant,
    ) -> RtpContinuityEvent {
        let Some(prev_seq) = self.last_seq else {
            self.last_seq = Some(seq);
            self.last_ts = ts;
            self.last_pkt_samples = pkt_samples;
            self.last_rx_at = Some(now);
            self.consecutive_ooo = 0;
            return RtpContinuityEvent::Contiguous;
        };

        let idle_elapsed = self
            .last_rx_at
            .is_some_and(|t| now.duration_since(t) >= RTP_SSRC_IDLE_UNLOCK);
        let seq_diff = seq.wrapping_sub(prev_seq) as i16;

        if seq_diff == 0 {
            if idle_elapsed {
                return self.resync_to(prev_seq, seq, ts, pkt_samples, now);
            }
            return RtpContinuityEvent::Duplicate;
        }

        if seq_diff < 0 {
            self.consecutive_ooo = self.consecutive_ooo.saturating_add(1);
            if idle_elapsed || self.consecutive_ooo >= RTP_OOO_RESYNC_THRESHOLD {
                return self.resync_to(prev_seq, seq, ts, pkt_samples, now);
            }
            return RtpContinuityEvent::OutOfOrder;
        }

        self.consecutive_ooo = 0;
        let expected_ts = self.last_ts.wrapping_add(self.last_pkt_samples as u32);
        let ts_delta = ts.wrapping_sub(expected_ts) as i32;
        let prev_pkt_samples = self.last_pkt_samples;
        let prev_ts = self.last_ts;
        let max_sane_gap = (self.rate_hz as usize).saturating_mul(600);

        if seq_diff == 1 {
            // Post-lock empty-payload RTP packet: advance sequence without treating a repeated
            // timestamp (`ts == prev_ts`) as a backward resync or injecting a phantom gap.
            if pkt_samples == 0 && (ts_delta == 0 || ts == prev_ts) {
                self.last_seq = Some(seq);
                if ts_delta == 0 {
                    self.last_ts = ts;
                    self.last_pkt_samples = 0;
                    self.ts_matches_samples = Some(true);
                    self.last_non1to1_step = None;
                }
                self.last_rx_at = Some(now);
                return RtpContinuityEvent::Contiguous;
            }

            self.last_seq = Some(seq);
            self.last_ts = ts;
            self.last_pkt_samples = pkt_samples;
            self.last_rx_at = Some(now);

            if ts_delta == 0 {
                self.ts_matches_samples = Some(true);
                self.last_non1to1_step = None;
                return RtpContinuityEvent::Contiguous;
            }
            if self.ts_matches_samples == Some(false) {
                return RtpContinuityEvent::Contiguous;
            }
            // Before 1:1 clock is confirmed, require two consecutive identical non-1:1 timestamp
            // steps (e.g., 48 kHz or 90 kHz RTP clock on 12 kHz PCM) to latch non-1:1 clock mode,
            // so a single startup pause/DTX jump doesn't disable future gap detection.
            if self.ts_matches_samples.is_none() && prev_pkt_samples > 0 {
                let raw_step = ts.wrapping_sub(prev_ts);
                if raw_step > 0 && raw_step != prev_pkt_samples as u32 {
                    if self.last_non1to1_step == Some(raw_step) {
                        self.ts_matches_samples = Some(false);
                        return RtpContinuityEvent::Contiguous;
                    }
                    self.last_non1to1_step = Some(raw_step);
                    return RtpContinuityEvent::Contiguous;
                }
            }
            if ts_delta > 0 && (ts_delta as usize) <= max_sane_gap {
                return RtpContinuityEvent::Gap {
                    lost_packets: 0,
                    missing_samples: ts_delta as usize,
                    prev_seq,
                    curr_seq: seq,
                    ts_delta,
                };
            }
            return self.resync_to(prev_seq, seq, ts, pkt_samples, now);
        }

        // seq_diff > 1: after >= RTP_SSRC_IDLE_UNLOCK silence, an implausible timestamp delta
        // indicates a restarted same-SSRC stream rather than a bounded packet drop.
        if idle_elapsed
            && self.ts_matches_samples != Some(false)
            && (ts_delta <= 0 || (ts_delta as usize) > max_sane_gap)
        {
            return self.resync_to(prev_seq, seq, ts, pkt_samples, now);
        }

        self.last_seq = Some(seq);
        self.last_ts = ts;
        self.last_pkt_samples = pkt_samples;
        self.last_rx_at = Some(now);
        self.last_non1to1_step = None;

        let lost_packets = (seq_diff as u64) - 1;
        let fallback_samples =
            (lost_packets as usize).saturating_mul(prev_pkt_samples.max(pkt_samples));
        let missing_samples = if self.ts_matches_samples == Some(true) && ts_delta == 0 {
            // Sequence number skipped (e.g. non-audio/metadata packet) with zero missing audio.
            0
        } else if self.ts_matches_samples != Some(false)
            && ts_delta > 0
            && (ts_delta as usize) <= max_sane_gap
        {
            ts_delta as usize
        } else {
            fallback_samples
        };
        RtpContinuityEvent::Gap {
            lost_packets,
            missing_samples,
            prev_seq,
            curr_seq: seq,
            ts_delta,
        }
    }
}

#[derive(Debug, Clone)]
struct BufferedRtpPacket {
    seq: u16,
    timestamp: u32,
    ssrc: u32,
    payload_type: u8,
    payload: Vec<u8>,
    received_at: SystemTime,
    rx_inst: Instant,
}

/// Small bounded RTP sequence reorder buffer (`RTP_REORDER_MAX_PACKETS`, `RTP_REORDER_HOLD_TIMEOUT`).
///
/// In-order packets pass through with zero added delay. When a forward sequence jump within the
/// reorder window occurs (e.g. `10, 12, 11, 13` across a LAN/Wi-Fi hop), future packets are held
/// briefly so the late swapped packet can be reassembled in order without declaring a false gap.
/// Backward packets (older than `next_expected`) pass straight through to `RtpContinuityTracker`
/// for duplicate / late out-of-order / stream-resync handling.
struct RtpReorderBuffer {
    next_expected: Option<u16>,
    pending: Vec<BufferedRtpPacket>,
    wait_started_at: Option<Instant>,
}

impl RtpReorderBuffer {
    fn new() -> Self {
        Self {
            next_expected: None,
            pending: Vec::with_capacity(RTP_REORDER_MAX_PACKETS),
            wait_started_at: None,
        }
    }

    fn reset(&mut self) {
        self.next_expected = None;
        self.pending.clear();
        self.wait_started_at = None;
    }

    fn sync_after_resync(&mut self, curr_seq: u16) {
        self.pending.clear();
        self.wait_started_at = None;
        self.next_expected = Some(curr_seq.wrapping_add(1));
    }

    fn drain_contiguous(&mut self, mut expected: u16, out: &mut Vec<BufferedRtpPacket>) {
        while let Some(pos) = self.pending.iter().position(|p| p.seq == expected) {
            let p = self.pending.swap_remove(pos);
            out.push(p);
            expected = expected.wrapping_add(1);
        }
        self.next_expected = Some(expected);
        self.wait_started_at = self.pending.iter().map(|p| p.rx_inst).min();
    }

    fn flush_earliest_contiguous(&mut self, out: &mut Vec<BufferedRtpPacket>) {
        let Some(expected) = self.next_expected else {
            return;
        };
        let Some(min_pos) = self
            .pending
            .iter()
            .enumerate()
            .min_by_key(|(_, p)| p.seq.wrapping_sub(expected) as i16)
            .map(|(i, _)| i)
        else {
            self.wait_started_at = None;
            return;
        };
        let earliest = self.pending.swap_remove(min_pos);
        let next = earliest.seq.wrapping_add(1);
        out.push(earliest);
        self.drain_contiguous(next, out);
    }

    /// Returns `(packets_ready_in_order, dropped_buffered_duplicate)`.
    fn push(&mut self, pkt: BufferedRtpPacket) -> (Vec<BufferedRtpPacket>, bool) {
        let mut ready = Vec::new();
        let Some(expected) = self.next_expected else {
            self.next_expected = Some(pkt.seq.wrapping_add(1));
            ready.push(pkt);
            return (ready, false);
        };

        let diff = pkt.seq.wrapping_sub(expected) as i16;
        if diff < 0 {
            // Older than `next_expected`: pass directly to `RtpContinuityTracker` for
            // Duplicate / OutOfOrder / Resync classification.
            ready.push(pkt);
            return (ready, false);
        }

        if diff == 0 {
            let next = expected.wrapping_add(1);
            ready.push(pkt);
            self.drain_contiguous(next, &mut ready);
            return (ready, false);
        }

        // Future packet (diff > 0).
        if (diff as usize) > RTP_REORDER_MAX_PACKETS {
            // Jump exceeds reorder window: flush any buffered packets in order, then release `pkt`.
            self.flush_all_into(&mut ready);
            self.next_expected = Some(pkt.seq.wrapping_add(1));
            ready.push(pkt);
            return (ready, false);
        }

        if self.pending.iter().any(|p| p.seq == pkt.seq) {
            return (ready, true);
        }

        let now = pkt.rx_inst;
        if self.wait_started_at.is_none() {
            self.wait_started_at = Some(now);
        }
        self.pending.push(pkt);

        if self.pending.len() >= RTP_REORDER_MAX_PACKETS
            || self
                .wait_started_at
                .is_some_and(|t| now.duration_since(t) >= RTP_REORDER_HOLD_TIMEOUT)
        {
            self.flush_earliest_contiguous(&mut ready);
        }
        (ready, false)
    }

    fn flush_expired(&mut self, now: Instant) -> Vec<BufferedRtpPacket> {
        let mut ready = Vec::new();
        while self
            .wait_started_at
            .is_some_and(|t| now.duration_since(t) >= RTP_REORDER_HOLD_TIMEOUT)
        {
            self.flush_earliest_contiguous(&mut ready);
        }
        ready
    }

    fn flush_all_into(&mut self, out: &mut Vec<BufferedRtpPacket>) {
        if let Some(expected) = self.next_expected {
            self.pending
                .sort_by_key(|p| p.seq.wrapping_sub(expected) as i16);
        }
        if let Some(last) = self.pending.last() {
            self.next_expected = Some(last.seq.wrapping_add(1));
        }
        out.append(&mut self.pending);
        self.wait_started_at = None;
    }

    fn flush_all(&mut self) -> Vec<BufferedRtpPacket> {
        let mut out = Vec::new();
        self.flush_all_into(&mut out);
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RtpPacketMeta {
    ssrc: u32,
    payload_type: u8,
    sequence_number: u16,
    timestamp: u32,
}

#[derive(Debug, Clone)]
enum ReaderEvent {
    RtpGap {
        ssrc: u32,
        lost_packets: u64,
        missing_samples: usize,
        prev_seq: u16,
        curr_seq: u16,
        ts_delta: i32,
    },
    RtpResync {
        ssrc: u32,
        prev_seq: u16,
        curr_seq: u16,
    },
    SsrcSwitch {
        new_ssrc: u32,
        payload_type: u8,
    },
}

#[derive(Debug, Clone)]
struct UdpPacketItem {
    payload: Vec<u8>,
    received_at: SystemTime,
    #[allow(dead_code)]
    rtp_meta: Option<RtpPacketMeta>,
    preceding_events: Vec<ReaderEvent>,
    /// Overrun attached specifically before this item (e.g. an oversized datagram dropped at the
    /// tail while older valid packets remained ahead of it in the queue).
    preceding_overrun: Option<PendingOverrun>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PendingOverrun {
    dropped_packets: u64,
    dropped_bytes: u64,
    carried_gap_samples: usize,
    carried_force_reset: bool,
}

impl PendingOverrun {
    fn merge_from(&mut self, other: PendingOverrun) {
        self.dropped_packets = self.dropped_packets.saturating_add(other.dropped_packets);
        self.dropped_bytes = self.dropped_bytes.saturating_add(other.dropped_bytes);
        self.carried_gap_samples = self
            .carried_gap_samples
            .saturating_add(other.carried_gap_samples);
        self.carried_force_reset |= other.carried_force_reset;
    }

    fn absorb_dropped(&mut self, dropped: &UdpPacketItem) {
        if let Some(ref pre) = dropped.preceding_overrun {
            self.merge_from(pre.clone());
        }
        self.dropped_packets = self.dropped_packets.saturating_add(1);
        self.dropped_bytes = self.dropped_bytes.saturating_add(dropped.payload.len() as u64);
        for ev in &dropped.preceding_events {
            match ev {
                ReaderEvent::RtpGap {
                    missing_samples, ..
                } => {
                    self.carried_gap_samples =
                        self.carried_gap_samples.saturating_add(*missing_samples);
                }
                ReaderEvent::RtpResync { .. } | ReaderEvent::SsrcSwitch { .. } => {
                    self.carried_force_reset = true;
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct UdpRxStats {
    rx_packets: u64,
    ingested_packets: u64,
    rtp_gaps: u64,
    rtp_lost_packets: u64,
    rtp_lost_samples: u64,
    rtp_duplicates: u64,
    rtp_out_of_order: u64,
    rtp_resyncs: u64,
    ssrc_switches: u64,
    queue_overruns: u64,
    queue_dropped_packets: u64,
    queue_dropped_bytes: u64,
    queue_dropped_samples: u64,
    discontinuities: u64,
    zero_filled_samples: u64,
    ring_resets: u64,
    peak_queue_bytes: usize,
    peak_queue_packets: usize,
    effective_rcvbuf_bytes: Option<usize>,
}

struct UdpQueueInner {
    items: VecDeque<UdpPacketItem>,
    queued_bytes: usize,
    max_bytes: usize,
    max_packets: usize,
    pending_overrun: Option<PendingOverrun>,
    tail_overrun: Option<PendingOverrun>,
    closed: bool,
    fatal_err: Option<String>,
    stats: UdpRxStats,
}

struct UdpAudioQueue {
    inner: Mutex<UdpQueueInner>,
    cvar: Condvar,
}

impl UdpAudioQueue {
    fn new(max_bytes: usize, max_packets: usize, effective_rcvbuf: Option<usize>) -> Self {
        let stats = UdpRxStats {
            effective_rcvbuf_bytes: effective_rcvbuf,
            ..Default::default()
        };
        Self {
            inner: Mutex::new(UdpQueueInner {
                items: VecDeque::new(),
                queued_bytes: 0,
                max_bytes: max_bytes.max(1024),
                max_packets: max_packets.max(16),
                pending_overrun: None,
                tail_overrun: None,
                closed: false,
                fatal_err: None,
                stats,
            }),
            cvar: Condvar::new(),
        }
    }

    /// Non-blocking enqueue called by the UDP reader thread. Never stalls `socket.recv()`;
    /// records reader-side packet/event counters under the same lock, drops oversized single
    /// datagrams at the tail without wiping valid queued packets, and evicts oldest items on
    /// capacity overflow while preserving carried gap/reset metadata.
    fn push(&self, mut item: UdpPacketItem) {
        let mut g = self.inner.lock().unwrap();
        g.stats.rx_packets += 1;
        for ev in &item.preceding_events {
            match *ev {
                ReaderEvent::SsrcSwitch { .. } => g.stats.ssrc_switches += 1,
                ReaderEvent::RtpGap {
                    lost_packets,
                    missing_samples,
                    ..
                } => {
                    g.stats.rtp_gaps += 1;
                    g.stats.rtp_lost_packets += lost_packets;
                    g.stats.rtp_lost_samples += missing_samples as u64;
                }
                ReaderEvent::RtpResync { .. } => g.stats.rtp_resyncs += 1,
            }
        }

        let len = item.payload.len();
        if len > g.max_bytes {
            // Oversized single datagram: drop it at the tail without evicting valid queued audio.
            let target_slot = if g.items.is_empty() {
                &mut g.pending_overrun
            } else {
                &mut g.tail_overrun
            };
            let is_new_episode = target_slot.is_none();
            let ov = target_slot.get_or_insert_with(PendingOverrun::default);
            ov.absorb_dropped(&item);
            if is_new_episode {
                g.stats.queue_overruns += 1;
            }
            g.stats.queue_dropped_packets += 1;
            g.stats.queue_dropped_bytes = g.stats.queue_dropped_bytes.saturating_add(len as u64);
            self.cvar.notify_one();
            return;
        }

        // Attach any prior tail overrun right before this newly arriving valid packet.
        if let Some(tov) = g.tail_overrun.take() {
            if g.items.is_empty() {
                let ov = g.pending_overrun.get_or_insert_with(PendingOverrun::default);
                ov.merge_from(tov);
            } else {
                item.preceding_overrun = Some(tov);
            }
        }

        while !g.items.is_empty()
            && (g.queued_bytes.saturating_add(len) > g.max_bytes
                || g.items.len() >= g.max_packets)
        {
            if let Some(oldest) = g.items.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(oldest.payload.len());
                let is_new_episode = g.pending_overrun.is_none();
                if is_new_episode {
                    g.stats.queue_overruns += 1;
                }
                g.stats.queue_dropped_packets += 1;
                g.stats.queue_dropped_bytes = g
                    .stats
                    .queue_dropped_bytes
                    .saturating_add(oldest.payload.len() as u64);
                let ov = g.pending_overrun.get_or_insert_with(PendingOverrun::default);
                ov.absorb_dropped(&oldest);
            }
        }

        g.queued_bytes = g.queued_bytes.saturating_add(len);
        g.items.push_back(item);
        if g.queued_bytes > g.stats.peak_queue_bytes {
            g.stats.peak_queue_bytes = g.queued_bytes;
        }
        if g.items.len() > g.stats.peak_queue_packets {
            g.stats.peak_queue_packets = g.items.len();
        }
        self.cvar.notify_one();
    }

    fn record_rtp_duplicate(&self) {
        let mut g = self.inner.lock().unwrap();
        g.stats.rx_packets += 1;
        g.stats.rtp_duplicates += 1;
    }

    fn record_rtp_out_of_order(&self) {
        let mut g = self.inner.lock().unwrap();
        g.stats.rx_packets += 1;
        g.stats.rtp_out_of_order += 1;
    }

    fn pop_locked(g: &mut UdpQueueInner) -> (Option<UdpPacketItem>, Option<PendingOverrun>, bool) {
        let mut ov = g.pending_overrun.take();
        let item = g.items.pop_front();
        if let Some(ref it) = item {
            g.queued_bytes = g.queued_bytes.saturating_sub(it.payload.len());
        } else if let Some(tov) = g.tail_overrun.take() {
            match ov {
                Some(ref mut existing) => existing.merge_from(tov),
                None => ov = Some(tov),
            }
        }
        let queue_empty =
            g.items.is_empty() && g.pending_overrun.is_none() && g.tail_overrun.is_none();
        (item, ov, queue_empty)
    }

    fn wait_and_pop(
        &self,
        timeout: Duration,
    ) -> (Option<UdpPacketItem>, Option<PendingOverrun>, bool, bool) {
        let mut g = self.inner.lock().unwrap();
        if g.items.is_empty()
            && g.pending_overrun.is_none()
            && g.tail_overrun.is_none()
            && !g.closed
        {
            let (guard, _) = self.cvar.wait_timeout(g, timeout).unwrap();
            g = guard;
        }
        let (item, ov, queue_empty) = Self::pop_locked(&mut g);
        let closed = g.closed;
        (item, ov, queue_empty, closed)
    }

    fn try_pop(&self) -> (Option<UdpPacketItem>, Option<PendingOverrun>, bool) {
        let mut g = self.inner.lock().unwrap();
        Self::pop_locked(&mut g)
    }

    fn mark_closed(&self, fatal_err: Option<String>) {
        let mut g = self.inner.lock().unwrap();
        g.closed = true;
        if fatal_err.is_some() {
            g.fatal_err = fatal_err;
        }
        self.cvar.notify_all();
    }
}

/// Ensures the consumer loop always wakes and terminates with an error if the UDP reader thread
/// panics unexpectedly.
struct ReaderCloseGuard {
    queue: Arc<UdpAudioQueue>,
    disarmed: bool,
}

impl ReaderCloseGuard {
    fn new(queue: Arc<UdpAudioQueue>) -> Self {
        Self {
            queue,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for ReaderCloseGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.queue
                .mark_closed(Some("UDP reader thread panicked".to_owned()));
        }
    }
}

/// Rate-limits stderr discontinuity warnings so bursty packet loss stays readable while never
/// hiding the initial events or final counts.
struct DiscontinuityLogger {
    logged: u64,
    suppressed: u64,
    last_log: Option<Instant>,
}

impl DiscontinuityLogger {
    fn new() -> Self {
        Self {
            logged: 0,
            suppressed: 0,
            last_log: None,
        }
    }

    fn log(&mut self, msg: &str) {
        let now = Instant::now();
        let allow = self.logged < 20
            || self
                .last_log
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(5));
        if allow {
            self.flush();
            eprintln!("[ohfd-decode] {msg}");
            self.logged += 1;
            self.last_log = Some(now);
        } else {
            self.suppressed += 1;
        }
    }

    fn flush(&mut self) {
        if self.suppressed > 0 {
            eprintln!(
                "[ohfd-decode] ({} similar discontinuity warnings suppressed)",
                self.suppressed
            );
            self.suppressed = 0;
        }
    }
}

struct UdpRxOpts<'a> {
    addr_str: &'a str,
    mcast_iface: Ipv4Addr,
    rtp: bool,
    rtp_ssrc: Option<u32>,
    enforce_l16_pt: bool,
    rate: u32,
    fmt: SampleFormat,
    center_hz: f64,
    pretty: bool,
    rcvbuf_bytes: usize,
    queue_sec: f64,
}

fn compute_udp_queue_limits(rate: u32, fmt: SampleFormat, queue_sec: f64) -> (usize, usize, f64) {
    let bytes_per_sec = (rate as u64).saturating_mul(fmt.bytes_per_frame() as u64);
    let max_bytes = ((queue_sec * (bytes_per_sec as f64)).round() as usize)
        .clamp(1024, MAX_UDP_APP_QUEUE_BYTES);
    let max_packets = ((queue_sec * 1_000.0).ceil() as usize).clamp(16, 200_000);
    let effective_sec = (max_bytes as f64) / (bytes_per_sec.max(1) as f64);
    (max_bytes, max_packets, effective_sec)
}

fn validate_udp_opts(rcvbuf: usize, queue_sec: f64) -> Result<(), String> {
    if rcvbuf != 0 && !(MIN_UDP_RCVBUF_BYTES..=MAX_UDP_RCVBUF_BYTES).contains(&rcvbuf) {
        return Err(format!(
            "invalid --udp-rcvbuf {rcvbuf} (use 0 for OS default, or {MIN_UDP_RCVBUF_BYTES}..={MAX_UDP_RCVBUF_BYTES} bytes)"
        ));
    }
    if !queue_sec.is_finite() || !(MIN_UDP_QUEUE_SEC..=MAX_UDP_QUEUE_SEC).contains(&queue_sec) {
        return Err(format!(
            "invalid --udp-queue-sec {queue_sec} (must be {MIN_UDP_QUEUE_SEC}..={MAX_UDP_QUEUE_SEC} s)"
        ));
    }
    Ok(())
}

struct UdpConsumerState {
    acc: SampleByteAccumulator,
    disc_log: DiscontinuityLogger,
    last_window_end: Option<SystemTime>,
    ingested_packets: u64,
    discontinuities: u64,
    zero_filled_samples: u64,
    ring_resets: u64,
    max_zero_fill_samples: usize,
    rate_hz: u32,
    frame_bytes: usize,
    rtp: bool,
    effective_queue_sec: f64,
}

impl UdpConsumerState {
    fn apply_discontinuity<FScan>(
        &mut self,
        scanner: &mut StreamScanner,
        stop: &AtomicBool,
        on_scan: &mut FScan,
        missing_samples: usize,
        force_reset: bool,
        reason: &str,
    ) where
        FScan: FnMut(&mut StreamScanner, SystemTime),
    {
        self.discontinuities += 1;
        if force_reset || missing_samples >= self.max_zero_fill_samples {
            // Scan any complete pre-discontinuity audio before resetting the ring so a frame that
            // finished just before an SSRC switch or large outage is not discarded.
            if !stop.load(Ordering::Acquire) && scanner.has_eligible_tier() {
                let tail = self.acc.flush();
                if !tail.is_empty() {
                    scanner.push_samples(&tail);
                }
                scanner.since_scan = 0;
                let end = self.last_window_end.unwrap_or_else(SystemTime::now);
                on_scan(scanner, end);
            }
            self.acc.reset();
            scanner.reset();
            self.ring_resets += 1;
            self.disc_log
                .log(&format!("{reason}; reset baseband ring"));
        } else if missing_samples > 0 {
            let pad_bb = self.acc.push_silence_samples(missing_samples);
            if !pad_bb.is_empty() {
                scanner.push_samples(&pad_bb);
            }
            self.zero_filled_samples += missing_samples as u64;
            self.disc_log
                .log(&format!("{reason}; zero-filled {missing_samples} samples"));
        } else {
            self.disc_log
                .log(&format!("{reason}; no missing audio samples"));
        }
    }

    fn apply_overrun<FScan>(
        &mut self,
        ov: PendingOverrun,
        scanner: &mut StreamScanner,
        stop: &AtomicBool,
        on_scan: &mut FScan,
    ) where
        FScan: FnMut(&mut StreamScanner, SystemTime),
    {
        let dropped_samples = if self.rtp {
            usize::try_from(ov.dropped_bytes / (self.frame_bytes as u64)).unwrap_or(usize::MAX)
        } else {
            self.acc.handle_raw_byte_drop(ov.dropped_bytes)
        };
        let total_missing = dropped_samples.saturating_add(ov.carried_gap_samples);
        let dur_sec = (total_missing as f64) / (self.rate_hz as f64);
        let msg = format!(
            "UDP queue overrun: dropped {} packet(s) (~{:.2} s, {} samples; queue cap {:.1} s)",
            ov.dropped_packets, dur_sec, total_missing, self.effective_queue_sec
        );
        self.apply_discontinuity(
            scanner,
            stop,
            on_scan,
            total_missing,
            ov.carried_force_reset,
            &msg,
        );
    }

    fn process_overrun_and_item<FScan, FPkt>(
        &mut self,
        ov: Option<PendingOverrun>,
        item: Option<UdpPacketItem>,
        scanner: &mut StreamScanner,
        stop: &AtomicBool,
        on_scan: &mut FScan,
        on_packet: &mut FPkt,
    ) where
        FScan: FnMut(&mut StreamScanner, SystemTime),
        FPkt: FnMut(&UdpPacketItem),
    {
        if let Some(ov) = ov {
            self.apply_overrun(ov, scanner, stop, on_scan);
        }
        if let Some(mut item) = item {
            if let Some(item_ov) = item.preceding_overrun.take() {
                self.apply_overrun(item_ov, scanner, stop, on_scan);
            }
            for ev in &item.preceding_events {
                match *ev {
                    ReaderEvent::RtpGap {
                        ssrc,
                        lost_packets,
                        missing_samples,
                        prev_seq,
                        curr_seq,
                        ts_delta,
                    } => {
                        let dur_sec = (missing_samples as f64) / (self.rate_hz as f64);
                        let msg = format!(
                            "RTP gap (SSRC 0x{ssrc:08x}): lost {lost_packets} packet(s) (~{dur_sec:.2} s, {missing_samples} samples; seq {prev_seq} -> {curr_seq}, ts_delta {ts_delta:+})"
                        );
                        self.apply_discontinuity(
                            scanner,
                            stop,
                            on_scan,
                            missing_samples,
                            false,
                            &msg,
                        );
                    }
                    ReaderEvent::RtpResync {
                        ssrc,
                        prev_seq,
                        curr_seq,
                    } => {
                        let msg = format!(
                            "RTP sequence resync (SSRC 0x{ssrc:08x}: seq {prev_seq} -> {curr_seq})"
                        );
                        self.apply_discontinuity(scanner, stop, on_scan, 0, true, &msg);
                    }
                    ReaderEvent::SsrcSwitch {
                        new_ssrc,
                        payload_type,
                    } => {
                        let msg =
                            format!("RTP SSRC switched to 0x{new_ssrc:08x} (PT={payload_type})");
                        self.apply_discontinuity(scanner, stop, on_scan, 0, true, &msg);
                    }
                }
            }
            on_packet(&item);
            self.ingested_packets += 1;
            self.last_window_end = Some(item.received_at);
            let bb = self.acc.push_bytes(&item.payload);
            if !bb.is_empty() {
                scanner.push_samples(&bb);
            }
        }
    }
}

fn run_udp_socket_pipeline<FScan, FPkt>(
    socket: UdpSocket,
    opts: &UdpRxOpts<'_>,
    scanner: &mut StreamScanner,
    stop: &Arc<AtomicBool>,
    mut on_scan: FScan,
    mut on_packet: FPkt,
) -> Result<UdpRxStats, String>
where
    FScan: FnMut(&mut StreamScanner, SystemTime),
    FPkt: FnMut(&UdpPacketItem),
{
    let center_hz = opts.center_hz;
    let pretty = opts.pretty;
    let (effective_rcvbuf, rcvbuf_warn) = configure_udp_rcvbuf(&socket, opts.rcvbuf_bytes);
    if let Some(w) = rcvbuf_warn {
        eprintln!("[ohfd-decode] warning: {w}");
    }
    socket
        .set_read_timeout(Some(Duration::from_millis(50)))
        .map_err(|e| format!("set UDP read timeout: {e}"))?;

    let (max_queue_bytes, max_queue_packets, effective_queue_sec) =
        compute_udp_queue_limits(opts.rate, opts.fmt, opts.queue_sec);
    let clamped_rcvbuf_note = match effective_rcvbuf {
        #[cfg(target_os = "linux")]
        Some(eff) if opts.rcvbuf_bytes > 0 && eff < opts.rcvbuf_bytes.saturating_mul(2) => {
            " (clamped by OS net.core.rmem_max)"
        }
        #[cfg(not(target_os = "linux"))]
        Some(eff) if opts.rcvbuf_bytes > 0 && eff < opts.rcvbuf_bytes => {
            " (clamped by OS socket buffer limit)"
        }
        _ => "",
    };
    let clamped_queue_note = if max_queue_bytes == MAX_UDP_APP_QUEUE_BYTES
        && effective_queue_sec + 0.05 < opts.queue_sec
    {
        " (clamped by 64 MiB cap)"
    } else {
        ""
    };
    let eff_str = effective_rcvbuf
        .map(|b| format!("{b} B"))
        .unwrap_or_else(|| "unknown".to_owned());
    eprintln!(
        "[ohfd-decode] UDP rx ready: {} (SO_RCVBUF effective={}{}, requested={} B; app_queue={} B / {:.1} s{})",
        opts.addr_str,
        eff_str,
        clamped_rcvbuf_note,
        opts.rcvbuf_bytes,
        max_queue_bytes,
        effective_queue_sec,
        clamped_queue_note
    );

    let queue = Arc::new(UdpAudioQueue::new(
        max_queue_bytes,
        max_queue_packets,
        effective_rcvbuf,
    ));

    let stop_reader = Arc::clone(stop);
    let queue_reader = Arc::clone(&queue);
    let rtp_enabled = opts.rtp;
    let rtp_ssrc = opts.rtp_ssrc;
    let enforce_l16_pt = opts.enforce_l16_pt;
    let rate_hz = opts.rate;
    let frame_bytes = opts.fmt.bytes_per_frame();

    let reader_handle = thread::Builder::new()
        .name("ohfd-udp-reader".to_owned())
        .spawn(move || {
            let mut close_guard = ReaderCloseGuard::new(Arc::clone(&queue_reader));
            let mut pkt_buf = vec![0u8; 65_536];
            let mut rtp_lock = RtpStreamLock::new(rtp_ssrc, enforce_l16_pt);
            let mut rtp_cont = RtpContinuityTracker::new(rate_hz);
            let mut rtp_reorder = RtpReorderBuffer::new();
            let mut pending_reader_events: Vec<ReaderEvent> = Vec::new();

            let emit_ordered_rtp =
                |pkt: BufferedRtpPacket,
                 rtp_cont: &mut RtpContinuityTracker,
                 rtp_reorder: &mut RtpReorderBuffer,
                 pending_events: &mut Vec<ReaderEvent>| {
                    let pkt_samples = pkt.payload.len() / frame_bytes;
                    match rtp_cont.observe(pkt.seq, pkt.timestamp, pkt_samples, pkt.rx_inst) {
                        RtpContinuityEvent::Contiguous => {}
                        RtpContinuityEvent::Duplicate => {
                            queue_reader.record_rtp_duplicate();
                            return;
                        }
                        RtpContinuityEvent::OutOfOrder => {
                            queue_reader.record_rtp_out_of_order();
                            return;
                        }
                        RtpContinuityEvent::Gap {
                            lost_packets,
                            missing_samples,
                            prev_seq,
                            curr_seq,
                            ts_delta,
                        } => {
                            pending_events.push(ReaderEvent::RtpGap {
                                ssrc: pkt.ssrc,
                                lost_packets,
                                missing_samples,
                                prev_seq,
                                curr_seq,
                                ts_delta,
                            });
                        }
                        RtpContinuityEvent::Resync { prev_seq, curr_seq } => {
                            rtp_reorder.sync_after_resync(curr_seq);
                            pending_events.push(ReaderEvent::RtpResync {
                                ssrc: pkt.ssrc,
                                prev_seq,
                                curr_seq,
                            });
                        }
                    }
                    // Post-lock empty-payload RTP packets advance sequence tracking cleanly without
                    // queuing zero-byte audio items (any preceding events stay buffered for the
                    // next audio packet).
                    if pkt.payload.is_empty() {
                        return;
                    }
                    let preceding_events = std::mem::take(pending_events);
                    queue_reader.push(UdpPacketItem {
                        payload: pkt.payload,
                        received_at: pkt.received_at,
                        rtp_meta: Some(RtpPacketMeta {
                            ssrc: pkt.ssrc,
                            payload_type: pkt.payload_type,
                            sequence_number: pkt.seq,
                            timestamp: pkt.timestamp,
                        }),
                        preceding_events,
                        preceding_overrun: None,
                    });
                };

            while !stop_reader.load(Ordering::Acquire) {
                match socket.recv(&mut pkt_buf) {
                    Ok(n) => {
                        let now_inst = Instant::now();
                        let now_sys = SystemTime::now();
                        if rtp_enabled {
                            let Some(rtp) = parse_rtp_packet(&pkt_buf[..n]) else {
                                continue;
                            };
                            if rtp.payload.is_empty() {
                                // Ignore empty-payload RTP packets before locking or switching
                                // SSRC so they never lock a stream or swallow an SsrcSwitch.
                                // Once locked to this SSRC, still observe its sequence number so
                                // the next audio packet does not look like a 1-packet gap.
                                if !rtp_lock.is_locked_to(rtp.payload_type, rtp.ssrc) {
                                    continue;
                                }
                                rtp_lock.touch(now_inst);
                            } else {
                                let (ok, locked_new, had_prior) =
                                    rtp_lock.accept(rtp.payload_type, rtp.ssrc, now_inst);
                                if !ok {
                                    continue;
                                }
                                if locked_new {
                                    if pretty {
                                        eprintln!(
                                            "[ohfd-decode] locked onto RTP SSRC 0x{:08x} (PT={})",
                                            rtp.ssrc, rtp.payload_type
                                        );
                                    }
                                    if had_prior {
                                        for prev in rtp_reorder.flush_all() {
                                            emit_ordered_rtp(
                                                prev,
                                                &mut rtp_cont,
                                                &mut rtp_reorder,
                                                &mut pending_reader_events,
                                            );
                                        }
                                        rtp_reorder.reset();
                                        rtp_cont.reset();
                                        pending_reader_events.push(ReaderEvent::SsrcSwitch {
                                            new_ssrc: rtp.ssrc,
                                            payload_type: rtp.payload_type,
                                        });
                                    }
                                }
                            }

                            let (ready, dropped_dup) = rtp_reorder.push(BufferedRtpPacket {
                                seq: rtp.sequence_number,
                                timestamp: rtp.timestamp,
                                ssrc: rtp.ssrc,
                                payload_type: rtp.payload_type,
                                payload: rtp.payload.to_vec(),
                                received_at: now_sys,
                                rx_inst: now_inst,
                            });
                            if dropped_dup {
                                queue_reader.record_rtp_duplicate();
                            }
                            for ordered in ready {
                                emit_ordered_rtp(
                                    ordered,
                                    &mut rtp_cont,
                                    &mut rtp_reorder,
                                    &mut pending_reader_events,
                                );
                            }
                            for expired in rtp_reorder.flush_expired(now_inst) {
                                emit_ordered_rtp(
                                    expired,
                                    &mut rtp_cont,
                                    &mut rtp_reorder,
                                    &mut pending_reader_events,
                                );
                            }
                        } else {
                            if n == 0 {
                                continue;
                            }
                            queue_reader.push(UdpPacketItem {
                                payload: pkt_buf[..n].to_vec(),
                                received_at: now_sys,
                                rtp_meta: None,
                                preceding_events: Vec::new(),
                                preceding_overrun: None,
                            });
                        }
                    }
                    Err(ref e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::Interrupted =>
                    {
                        if rtp_enabled {
                            for expired in rtp_reorder.flush_expired(Instant::now()) {
                                emit_ordered_rtp(
                                    expired,
                                    &mut rtp_cont,
                                    &mut rtp_reorder,
                                    &mut pending_reader_events,
                                );
                            }
                        }
                        continue;
                    }
                    Err(e) => {
                        if rtp_enabled {
                            for rem in rtp_reorder.flush_all() {
                                emit_ordered_rtp(
                                    rem,
                                    &mut rtp_cont,
                                    &mut rtp_reorder,
                                    &mut pending_reader_events,
                                );
                            }
                        }
                        close_guard.disarm();
                        queue_reader.mark_closed(Some(format!("UDP recv error: {e}")));
                        return;
                    }
                }
            }
            if rtp_enabled {
                for rem in rtp_reorder.flush_all() {
                    emit_ordered_rtp(
                        rem,
                        &mut rtp_cont,
                        &mut rtp_reorder,
                        &mut pending_reader_events,
                    );
                }
            }
            close_guard.disarm();
            queue_reader.mark_closed(None);
        })
        .map_err(|e| format!("spawn UDP reader: {e}"))?;

    let ring_sec_cap = (scanner.ring_cap() as u64) / (OHFD_BASEBAND_FS_HZ as u64);
    let max_zero_fill_samples = usize::try_from(
        MAX_ZERO_FILL_SEC
            .min(ring_sec_cap.max(1))
            .saturating_mul(opts.rate as u64),
    )
    .unwrap_or(usize::MAX);

    let mut consumer = UdpConsumerState {
        acc: SampleByteAccumulator::new(opts.rate, center_hz, opts.fmt),
        disc_log: DiscontinuityLogger::new(),
        last_window_end: None,
        ingested_packets: 0,
        discontinuities: 0,
        zero_filled_samples: 0,
        ring_resets: 0,
        max_zero_fill_samples,
        rate_hz: opts.rate,
        frame_bytes,
        rtp: opts.rtp,
        effective_queue_sec,
    };

    loop {
        let (first_item, first_ov, mut queue_empty, closed) =
            queue.wait_and_pop(Duration::from_millis(200));
        if first_item.is_none() && first_ov.is_none() {
            if closed || stop.load(Ordering::Acquire) {
                break;
            }
            continue;
        }
        consumer.process_overrun_and_item(
            first_ov,
            first_item,
            scanner,
            stop,
            &mut on_scan,
            &mut on_packet,
        );

        // Drain any ready backlog up to a scan boundary so post-scan catch-up stays aligned with
        // real time and avoids redundant intermediate scans on stale audio.
        while !queue_empty {
            if !stop.load(Ordering::Acquire) && scanner.should_scan_mid_drain() {
                scanner.since_scan = 0;
                let end = consumer.last_window_end.unwrap_or_else(SystemTime::now);
                on_scan(scanner, end);
            }
            let (next_item, next_ov, now_empty) = queue.try_pop();
            queue_empty = now_empty;
            if next_item.is_none() && next_ov.is_none() {
                break;
            }
            consumer.process_overrun_and_item(
                next_ov,
                next_item,
                scanner,
                stop,
                &mut on_scan,
                &mut on_packet,
            );
        }

        if !stop.load(Ordering::Acquire) && scanner.should_scan() {
            scanner.since_scan = 0;
            let end = consumer.last_window_end.unwrap_or_else(SystemTime::now);
            on_scan(scanner, end);
        }

        if closed {
            break;
        }
    }

    let reader_panicked = reader_handle.join().is_err();

    // Drain any final packets enqueued right as the reader exited.
    loop {
        let (item, ov, _) = queue.try_pop();
        if item.is_none() && ov.is_none() {
            break;
        }
        consumer.process_overrun_and_item(
            ov,
            item,
            scanner,
            stop,
            &mut on_scan,
            &mut on_packet,
        );
    }

    let tail = consumer.acc.flush();
    if !tail.is_empty() {
        scanner.push_samples(&tail);
    }
    let final_end = consumer.last_window_end.unwrap_or_else(SystemTime::now);
    on_scan(scanner, final_end);

    consumer.disc_log.flush();

    let (mut stats, mut fatal_err) = {
        let g = queue.inner.lock().unwrap();
        (g.stats.clone(), g.fatal_err.clone())
    };
    if reader_panicked && fatal_err.is_none() {
        fatal_err = Some("UDP reader thread panicked".to_owned());
    }
    stats.ingested_packets = consumer.ingested_packets;
    stats.queue_dropped_samples = stats.queue_dropped_bytes / (frame_bytes as u64);
    stats.discontinuities = consumer.discontinuities;
    stats.zero_filled_samples = consumer.zero_filled_samples;
    stats.ring_resets = consumer.ring_resets;

    if pretty
        || stats.discontinuities > 0
        || stats.rtp_lost_packets > 0
        || stats.queue_dropped_packets > 0
        || stats.rtp_duplicates > 0
        || stats.rtp_out_of_order > 0
    {
        eprintln!(
            "[ohfd-decode] UDP stats: rx_pkts={}, ingested={}, rtp_gaps={} (lost_pkts={}, dup={}, ooo={}, resyncs={}), queue_overruns={} (dropped_pkts={}, dropped_samples={}, peak={} B), discontinuities={} (zero_filled={} samples, ring_resets={})",
            stats.rx_packets,
            stats.ingested_packets,
            stats.rtp_gaps,
            stats.rtp_lost_packets,
            stats.rtp_duplicates,
            stats.rtp_out_of_order,
            stats.rtp_resyncs,
            stats.queue_overruns,
            stats.queue_dropped_packets,
            stats.queue_dropped_samples,
            stats.peak_queue_bytes,
            stats.discontinuities,
            stats.zero_filled_samples,
            stats.ring_resets
        );
    }

    if let Some(err) = fatal_err {
        return Err(err);
    }
    Ok(stats)
}

fn run_udp_mode(
    opts: &UdpRxOpts<'_>,
    scanner: &mut StreamScanner,
    out: &mut OutputPipeline,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    if opts.fmt == SampleFormat::Cf32 {
        validate_cf32_rate(opts.rate)?;
    } else {
        validate_real_rate(opts.rate)?;
        validate_center_hz(out.center_hz, Some(opts.rate))?;
    }
    let default_port = if opts.rtp {
        Some(KA9Q_DEFAULT_RTP_PORT)
    } else {
        None
    };
    let sock_addr = resolve_udp_addr(opts.addr_str, default_port)?;
    let socket = match sock_addr {
        SocketAddr::V4(v4) if v4.ip().is_multicast() => bind_multicast_v4(v4, opts.mcast_iface)?,
        other => UdpSocket::bind(other).map_err(|e| format!("UDP bind {other}: {e}"))?,
    };
    let _stats = run_udp_socket_pipeline(
        socket,
        opts,
        scanner,
        stop,
        |sc, window_end| sc.run_scan_at(out, window_end),
        |_| {},
    )?;
    Ok(())
}

struct Ka9qRxOpts<'a> {
    group: &'a str,
    status_port: u16,
    mcast_iface: Ipv4Addr,
    pinned_ssrc: Option<u32>,
    ring_sec: usize,
    scan_interval: f64,
    rx_cfg: OhfdRxConfig,
    center_hz: f64,
    pretty: bool,
    rcvbuf_bytes: usize,
    queue_sec: f64,
    public_directory: bool,
    live_dials_hz: Arc<Mutex<Vec<u64>>>,
    idle_ssrc_timeout: Duration,
    max_workers: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Ka9qPipelineStats {
    rtp_gaps: u64,
    rtp_lost_packets: u64,
    zero_filled_samples: u64,
    ring_resets: u64,
    rtp_duplicates: u64,
    rtp_out_of_order: u64,
    rtp_resyncs: u64,
    expired_workers: u64,
    expired_statuses: u64,
    capped_ssrcs: u64,
}

#[derive(Debug, Clone)]
struct TrackedKa9qStatus {
    status: Ka9qChannelStatus,
    last_seen: Instant,
    has_active_worker: bool,
}

struct Ka9qQueuedRtp {
    ssrc: u32,
    payload_type: u8,
    seq: u16,
    timestamp: u32,
    payload: Vec<u8>,
    arrived_at: SystemTime,
    rx_inst: Instant,
}

struct Ka9qQueueInner {
    items: VecDeque<Ka9qQueuedRtp>,
    queued_bytes: usize,
    max_bytes: usize,
    dropped_packets: u64,
    closed: bool,
    fatal_err: Option<String>,
}

struct Ka9qChannelWorker {
    ssrc: u32,
    dial_hz: f64,
    rate: u32,
    fmt: SampleFormat,
    acc: SampleByteAccumulator,
    scanner: StreamScanner,
    reorder: RtpReorderBuffer,
    continuity: RtpContinuityTracker,
    last_window_end: Option<SystemTime>,
    last_activity: Instant,
    disc_log: DiscontinuityLogger,
}

impl Ka9qChannelWorker {
    fn new(
        ssrc: u32,
        dial_hz: f64,
        rate: u32,
        fmt: SampleFormat,
        opts: &Ka9qRxOpts<'_>,
        now: Instant,
    ) -> Self {
        Self {
            ssrc,
            dial_hz,
            rate,
            fmt,
            acc: SampleByteAccumulator::new(rate, opts.center_hz, fmt),
            scanner: StreamScanner::new(opts.ring_sec, opts.scan_interval, opts.rx_cfg.clone()),
            reorder: RtpReorderBuffer::new(),
            continuity: RtpContinuityTracker::new(rate),
            last_window_end: None,
            last_activity: now,
            disc_log: DiscontinuityLogger::new(),
        }
    }

    fn process_ordered_rtp(
        &mut self,
        pkt: BufferedRtpPacket,
        out: &mut OutputPipeline,
        stats: &mut Ka9qPipelineStats,
    ) {
        let frame_bytes = self.fmt.bytes_per_frame();
        let pkt_samples = pkt.payload.len() / frame_bytes;
        match self
            .continuity
            .observe(pkt.seq, pkt.timestamp, pkt_samples, pkt.rx_inst)
        {
            RtpContinuityEvent::Contiguous => {}
            RtpContinuityEvent::Duplicate => {
                stats.rtp_duplicates += 1;
                return;
            }
            RtpContinuityEvent::OutOfOrder => {
                stats.rtp_out_of_order += 1;
                return;
            }
            RtpContinuityEvent::Gap {
                lost_packets,
                missing_samples,
                prev_seq,
                curr_seq,
                ts_delta,
            } => {
                stats.rtp_gaps += 1;
                stats.rtp_lost_packets += lost_packets;
                let max_fill = (self.rate as usize).saturating_mul(MAX_ZERO_FILL_SEC as usize);
                if missing_samples >= max_fill {
                    self.flush_scan(out);
                    self.acc.reset();
                    self.scanner.reset();
                    stats.ring_resets += 1;
                    self.disc_log.log(&format!(
                        "ka9q SSRC={} RTP gap seq {}->{} ({} lost pkts, ts_delta={}, {} samples); reset ring",
                        self.ssrc, prev_seq, curr_seq, lost_packets, ts_delta, missing_samples
                    ));
                } else if missing_samples > 0 {
                    let pad = self.acc.push_silence_samples(missing_samples);
                    if !pad.is_empty() {
                        self.scanner.push_samples(&pad);
                    }
                    stats.zero_filled_samples += missing_samples as u64;
                    self.disc_log.log(&format!(
                        "ka9q SSRC={} RTP gap seq {}->{} ({} lost pkts, ts_delta={}); zero-filled {} samples",
                        self.ssrc, prev_seq, curr_seq, lost_packets, ts_delta, missing_samples
                    ));
                }
            }
            RtpContinuityEvent::Resync { prev_seq, curr_seq } => {
                self.reorder.sync_after_resync(curr_seq);
                self.flush_scan(out);
                self.acc.reset();
                self.scanner.reset();
                stats.rtp_resyncs += 1;
                stats.ring_resets += 1;
                self.disc_log.log(&format!(
                    "ka9q SSRC={} RTP stream resync seq {}->{}; reset ring",
                    self.ssrc, prev_seq, curr_seq
                ));
            }
        }

        if pkt.payload.is_empty() {
            return;
        }
        self.last_window_end = Some(pkt.received_at);
        let bb = self.acc.push_bytes(&pkt.payload);
        if !bb.is_empty() {
            self.scanner.push_samples(&bb);
            if self.scanner.should_scan() {
                self.scanner.since_scan = 0;
                out.dial_hz = Some(self.dial_hz);
                self.scanner.run_scan_at(out, pkt.received_at);
            }
        }
    }

    fn drain_reorder_expired(
        &mut self,
        now: Instant,
        out: &mut OutputPipeline,
        stats: &mut Ka9qPipelineStats,
    ) {
        for expired in self.reorder.flush_expired(now) {
            self.process_ordered_rtp(expired, out, stats);
        }
    }

    fn drain_reorder_all(&mut self, out: &mut OutputPipeline, stats: &mut Ka9qPipelineStats) {
        for pkt in self.reorder.flush_all() {
            self.process_ordered_rtp(pkt, out, stats);
        }
    }

    fn flush_scan(&mut self, out: &mut OutputPipeline) {
        let tail = self.acc.flush();
        if !tail.is_empty() {
            self.scanner.push_samples(&tail);
        }
        if self.scanner.has_eligible_tier() {
            self.scanner.since_scan = 0;
            let end = self.last_window_end.unwrap_or_else(SystemTime::now);
            out.dial_hz = Some(self.dial_hz);
            self.scanner.run_scan_at(out, end);
        }
    }
}

fn insert_ka9q_status_capped(
    map: &mut HashMap<u32, TrackedKa9qStatus>,
    st: Ka9qChannelStatus,
    now: Instant,
    max_entries: usize,
    idle_timeout: Duration,
) -> Result<(bool, Ka9qChannelStatus), ()> {
    let is_new = !map.contains_key(&st.ssrc);
    if is_new && map.len() >= max_entries {
        if let Some(evict_ssrc) = map
            .iter()
            .filter(|(_, t)| !t.has_active_worker && now.duration_since(t.last_seen) >= idle_timeout)
            .min_by_key(|(_, t)| t.last_seen)
            .map(|(&ssrc, _)| ssrc)
        {
            map.remove(&evict_ssrc);
        }
    }
    if is_new && map.len() >= max_entries {
        return Err(());
    }
    let prev = map
        .get(&st.ssrc)
        .map(|t| (t.status.clone(), t.has_active_worker));
    let (merged, has_active_worker) = match prev {
        Some((mut p, active)) => {
            if st.radio_freq_hz.is_some() {
                p.radio_freq_hz = st.radio_freq_hz;
            }
            if st.samprate.is_some() {
                p.samprate = st.samprate;
            }
            if st.channels.is_some() {
                p.channels = st.channels;
            }
            if st.encoding_raw.is_some() {
                p.encoding_raw = st.encoding_raw;
            }
            if st.demod_type.is_some() {
                p.demod_type = st.demod_type;
            }
            if st.rtp_pt.is_some() {
                p.rtp_pt = st.rtp_pt;
            }
            if st.low_edge_hz.is_some() {
                p.low_edge_hz = st.low_edge_hz;
            }
            if st.high_edge_hz.is_some() {
                p.high_edge_hz = st.high_edge_hz;
            }
            if st.preset.is_some() {
                p.preset = st.preset;
            }
            (p, active)
        }
        None => (st, false),
    };
    map.insert(
        merged.ssrc,
        TrackedKa9qStatus {
            status: merged.clone(),
            last_seen: now,
            has_active_worker,
        },
    );
    Ok((is_new, merged))
}

fn update_live_ka9q_dials(
    status_map: &HashMap<u32, TrackedKa9qStatus>,
    center_hz: f64,
    public_directory: bool,
    live_dials_hz: &Arc<Mutex<Vec<u64>>>,
) {
    let mut dials = Vec::new();
    for tracked in status_map.values() {
        let st = &tracked.status;
        if st.channels.unwrap_or(1) != 1 || st.demod_type.unwrap_or(KA9Q_DEMOD_LINEAR) != KA9Q_DEMOD_LINEAR {
            continue;
        }
        if st.sample_format().is_err() {
            continue;
        }
        let Some(f_hz) = st.radio_freq_hz else { continue };
        let d_u64 = f_hz.round() as u64;
        if public_directory {
            if let Some((_, canonical)) = ohf_igate::canonical_ohfd_band_for_rx_freq(d_u64, center_hz) {
                dials.push(canonical);
            }
        } else if d_u64 >= 100_000 {
            dials.push(d_u64);
        }
    }
    dials.sort_unstable();
    dials.dedup();
    if let Ok(mut g) = live_dials_hz.lock() {
        *g = dials;
    }
}

fn run_ka9q_sockets_pipeline(
    data_sock: UdpSocket,
    status_sock: UdpSocket,
    opts: &Ka9qRxOpts<'_>,
    out: &mut OutputPipeline,
    stop: &Arc<AtomicBool>,
) -> Result<Ka9qPipelineStats, String> {
    let (eff_rcvbuf, rcvbuf_warn) = configure_udp_rcvbuf(&data_sock, opts.rcvbuf_bytes);
    if let Some(w) = rcvbuf_warn {
        eprintln!("[ohfd-decode] {w}");
    } else if opts.pretty {
        if let Some(eff) = eff_rcvbuf {
            eprintln!("[ohfd-decode] ka9q UDP SO_RCVBUF effective={eff} B");
        }
    }

    data_sock
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| format!("ka9q data socket timeout: {e}"))?;
    status_sock
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| format!("ka9q status socket timeout: {e}"))?;

    let status_map: Arc<Mutex<HashMap<u32, TrackedKa9qStatus>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let max_status_entries = opts.max_workers.saturating_mul(8).max(64);
    let max_queue_bytes = ((opts.queue_sec * 12_000.0 * 2.0 * 4.0).round() as usize)
        .clamp(65_536, MAX_UDP_APP_QUEUE_BYTES);
    let queue = Arc::new((
        Mutex::new(Ka9qQueueInner {
            items: VecDeque::new(),
            queued_bytes: 0,
            max_bytes: max_queue_bytes,
            dropped_packets: 0,
            closed: false,
            fatal_err: None,
        }),
        Condvar::new(),
    ));

    // Thread 1: radiod TLV status listener (port 5006)
    let status_stop = Arc::clone(stop);
    let status_map_bg = Arc::clone(&status_map);
    let live_dials_bg = Arc::clone(&opts.live_dials_hz);
    let pinned_ssrc = opts.pinned_ssrc;
    let center_hz = opts.center_hz;
    let public_directory = opts.public_directory;
    let pretty = opts.pretty;
    let status_idle_timeout = opts.idle_ssrc_timeout;
    let status_handle = thread::Builder::new()
        .name("ohfd-ka9q-status".to_owned())
        .spawn(move || {
            let mut buf = vec![0u8; 8192];
            let mut status_cap_warned = false;
            while !status_stop.load(Ordering::Acquire) {
                match status_sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        let Some(st) = parse_ka9q_status_packet(&buf[..n]) else {
                            continue;
                        };
                        if pinned_ssrc.is_some_and(|want| want != st.ssrc) {
                            continue;
                        }
                        let now = Instant::now();
                        let mut g = status_map_bg.lock().unwrap();
                        let ssrc = st.ssrc;
                        let (is_new, merged) = match insert_ka9q_status_capped(
                            &mut g,
                            st,
                            now,
                            max_status_entries,
                            status_idle_timeout,
                        ) {
                            Ok(v) => {
                                if g.len() < max_status_entries {
                                    status_cap_warned = false;
                                }
                                v
                            }
                            Err(()) => {
                                if !status_cap_warned {
                                    status_cap_warned = true;
                                    eprintln!(
                                        "[ohfd-decode] ka9q warning: status map full ({max_status_entries} active SSRCs); ignoring new status SSRC={ssrc} (use --rtp-ssrc to pin one channel)"
                                    );
                                }
                                continue;
                            }
                        };
                        if is_new && pretty {
                            eprintln!(
                                "[ohfd-decode] ka9q status SSRC={} freq={:.4} MHz rate={} ch={} fmt={:?} preset={}",
                                merged.ssrc,
                                merged.radio_freq_hz.unwrap_or(0.0) / 1e6,
                                merged.samprate.unwrap_or(0),
                                merged.channels.unwrap_or(1),
                                merged.sample_format(),
                                merged.preset.as_deref().unwrap_or("-")
                            );
                        }
                        update_live_ka9q_dials(&g, center_hz, public_directory, &live_dials_bg);
                    }
                    Err(ref e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        eprintln!("[ohfd-decode] ka9q status read error: {e}");
                        break;
                    }
                }
            }
        })
        .map_err(|e| format!("failed to spawn ka9q status thread: {e}"))?;

    // Thread 2: radiod RTP data listener (port 5004)
    let rtp_stop = Arc::clone(stop);
    let queue_bg = Arc::clone(&queue);
    let rtp_handle = thread::Builder::new()
        .name("ohfd-ka9q-rtp".to_owned())
        .spawn(move || {
            let mut buf = vec![0u8; 65_536];
            let (lock, cv) = &*queue_bg;
            while !rtp_stop.load(Ordering::Acquire) {
                match data_sock.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        let Some(rtp) = parse_rtp_packet(&buf[..n]) else {
                            continue;
                        };
                        if pinned_ssrc.is_some_and(|want| want != rtp.ssrc) {
                            continue;
                        }
                        if rtp.payload.is_empty() {
                            continue;
                        }
                        let pkt = Ka9qQueuedRtp {
                            ssrc: rtp.ssrc,
                            payload_type: rtp.payload_type,
                            seq: rtp.sequence_number,
                            timestamp: rtp.timestamp,
                            payload: rtp.payload.to_vec(),
                            arrived_at: SystemTime::now(),
                            rx_inst: Instant::now(),
                        };
                        let mut g = lock.lock().unwrap();
                        let plen = pkt.payload.len();
                        while g.queued_bytes + plen > g.max_bytes {
                            if let Some(old) = g.items.pop_front() {
                                g.queued_bytes = g.queued_bytes.saturating_sub(old.payload.len());
                                g.dropped_packets += 1;
                            } else {
                                break;
                            }
                        }
                        g.queued_bytes += plen;
                        g.items.push_back(pkt);
                        cv.notify_one();
                    }
                    Err(ref e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let mut g = lock.lock().unwrap();
                        g.fatal_err = Some(format!("ka9q RTP read error: {e}"));
                        g.closed = true;
                        cv.notify_all();
                        return;
                    }
                }
            }
            let mut g = lock.lock().unwrap();
            g.closed = true;
            cv.notify_all();
        })
        .map_err(|e| format!("failed to spawn ka9q RTP thread: {e}"))?;

    // Main worker loop: per-SSRC downconversion, RTP reorder/gap handling, idle expiry, and OHFD scanning
    let mut workers: HashMap<u32, Ka9qChannelWorker> = HashMap::new();
    let mut skipped_ssrcs: HashSet<u32> = HashSet::new();
    let mut capped_ssrcs_warned: HashSet<u32> = HashSet::new();
    let mut stats = Ka9qPipelineStats::default();
    let mut waiting_status_warned = false;
    let started = Instant::now();
    let prune_interval = (opts.idle_ssrc_timeout / 4).clamp(Duration::from_millis(25), Duration::from_secs(5));
    let mut last_prune = started;
    let (lock, cv) = &*queue;

    let mut run_housekeeping = |now: Instant,
                                workers: &mut HashMap<u32, Ka9qChannelWorker>,
                                skipped_ssrcs: &mut HashSet<u32>,
                                capped_ssrcs_warned: &mut HashSet<u32>,
                                out: &mut OutputPipeline,
                                stats: &mut Ka9qPipelineStats| {
        for w in workers.values_mut() {
            w.drain_reorder_expired(now, out, stats);
        }
        if now.duration_since(last_prune) < prune_interval {
            return;
        }
        last_prune = now;

        // 1. Expire idle workers (flushing any buffered tail before removal)
        let expired_worker_ssrcs: Vec<u32> = workers
            .iter()
            .filter(|(_, w)| now.duration_since(w.last_activity) >= opts.idle_ssrc_timeout)
            .map(|(&ssrc, _)| ssrc)
            .collect();
        for ssrc in expired_worker_ssrcs {
            if let Some(mut w) = workers.remove(&ssrc) {
                w.drain_reorder_all(out, stats);
                w.flush_scan(out);
                w.disc_log.flush();
                stats.expired_workers += 1;
                if opts.pretty {
                    eprintln!(
                        "[ohfd-decode] ka9q expired idle worker SSRC={} (dial={:.4} MHz)",
                        ssrc,
                        w.dial_hz / 1e6
                    );
                }
            }
        }

        // 2. Expire stale status entries that have no active worker and refresh live dials
        let mut g = status_map.lock().unwrap();
        let before = g.len();
        g.retain(|&ssrc, tracked| {
            let has_worker = workers.contains_key(&ssrc);
            tracked.has_active_worker = has_worker;
            let keep = has_worker
                || now.duration_since(tracked.last_seen) < opts.idle_ssrc_timeout;
            if !keep {
                skipped_ssrcs.remove(&ssrc);
                capped_ssrcs_warned.remove(&ssrc);
            }
            keep
        });
        let removed = before - g.len();
        if removed > 0 {
            stats.expired_statuses += removed as u64;
            update_live_ka9q_dials(
                &g,
                opts.center_hz,
                opts.public_directory,
                &opts.live_dials_hz,
            );
        }
    };

    loop {
        let pkt = {
            let mut g = lock.lock().unwrap();
            if let Some(item) = g.items.pop_front() {
                g.queued_bytes = g.queued_bytes.saturating_sub(item.payload.len());
                Some(item)
            } else if g.closed {
                break;
            } else {
                let (mut ng, _) = cv.wait_timeout(g, Duration::from_millis(50)).unwrap();
                if let Some(item) = ng.items.pop_front() {
                    ng.queued_bytes = ng.queued_bytes.saturating_sub(item.payload.len());
                    Some(item)
                } else if ng.closed {
                    break;
                } else {
                    None
                }
            }
        };

        let now = Instant::now();
        // Run housekeeping on every loop iteration (timeouts, skipped/incomplete RTP, and active
        // RTP) so ignored SSRCs keeping the queue busy cannot stall reorder flushes or idle expiry.
        run_housekeeping(
            now,
            &mut workers,
            &mut skipped_ssrcs,
            &mut capped_ssrcs_warned,
            out,
            &mut stats,
        );

        let Some(pkt) = pkt else {
            continue;
        };

        let status = { status_map.lock().unwrap().get(&pkt.ssrc).map(|t| t.status.clone()) };
        let Some(st) = status else {
            if !waiting_status_warned && started.elapsed() >= Duration::from_secs(5) {
                waiting_status_warned = true;
                eprintln!(
                    "[ohfd-decode] ka9q: receiving RTP SSRC={} but no radiod status packet received yet on port {}",
                    pkt.ssrc, opts.status_port
                );
            }
            continue;
        };

        if st.channels.unwrap_or(1) != 1 {
            if skipped_ssrcs.insert(pkt.ssrc) {
                eprintln!(
                    "[ohfd-decode] ka9q: ignoring SSRC={} (channels={}, need mono=1)",
                    pkt.ssrc,
                    st.channels.unwrap_or(0)
                );
            }
            continue;
        }
        if st.demod_type.unwrap_or(KA9Q_DEMOD_LINEAR) != KA9Q_DEMOD_LINEAR {
            if skipped_ssrcs.insert(pkt.ssrc) {
                eprintln!(
                    "[ohfd-decode] ka9q: ignoring SSRC={} (demod_type={}, need linear=0)",
                    pkt.ssrc,
                    st.demod_type.unwrap_or(0)
                );
            }
            continue;
        }
        let fmt = match st.sample_format() {
            Ok(f) => f,
            Err(reason) => {
                if skipped_ssrcs.insert(pkt.ssrc) {
                    eprintln!("[ohfd-decode] ka9q: ignoring SSRC={} ({reason})", pkt.ssrc);
                }
                continue;
            }
        };
        let Some(rate) = st.samprate else { continue };
        let Some(dial_hz) = st.radio_freq_hz else { continue };
        if validate_real_rate(rate).is_err() || validate_center_hz(opts.center_hz, Some(rate)).is_err() {
            if skipped_ssrcs.insert(pkt.ssrc) {
                eprintln!(
                    "[ohfd-decode] ka9q: ignoring SSRC={} (unsupported rate {} Hz for center {} Hz)",
                    pkt.ssrc, rate, opts.center_hz
                );
            }
            continue;
        }

        if !workers.contains_key(&pkt.ssrc) && workers.len() >= opts.max_workers {
            stats.capped_ssrcs += 1;
            if capped_ssrcs_warned.insert(pkt.ssrc) {
                eprintln!(
                    "[ohfd-decode] ka9q warning: max concurrent workers ({}) reached; ignoring new SSRC={} (use --rtp-ssrc to pin one channel)",
                    opts.max_workers, pkt.ssrc
                );
            }
            continue;
        }

        let worker = workers.entry(pkt.ssrc).or_insert_with(|| {
            if let Some(tracked) = status_map.lock().unwrap().get_mut(&pkt.ssrc) {
                tracked.has_active_worker = true;
            }
            eprintln!(
                "[ohfd-decode] ka9q active channel SSRC={} dial={:.4} MHz rate={} fmt={:?}",
                pkt.ssrc,
                dial_hz / 1e6,
                rate,
                fmt
            );
            if let Some(hi) = st.high_edge_hz {
                if (hi as f64) < opts.center_hz + 100.0 {
                    eprintln!(
                        "[ohfd-decode] warning: ka9q SSRC={} high_edge={:.0} Hz is below OHFD top edge {:.0} Hz",
                        pkt.ssrc,
                        hi,
                        opts.center_hz + 100.0
                    );
                }
            }
            Ka9qChannelWorker::new(pkt.ssrc, dial_hz, rate, fmt, opts, pkt.rx_inst)
        });

        worker.last_activity = pkt.rx_inst;

        // Handle live retune or rate/format change from radiod cleanly
        if worker.rate != rate || worker.fmt != fmt || (worker.dial_hz - dial_hz).abs() > 1.0 {
            worker.drain_reorder_all(out, &mut stats);
            worker.flush_scan(out);
            eprintln!(
                "[ohfd-decode] ka9q SSRC={} updated: dial={:.4} MHz rate={} fmt={:?}",
                worker.ssrc,
                dial_hz / 1e6,
                rate,
                fmt
            );
            worker.dial_hz = dial_hz;
            worker.rate = rate;
            worker.fmt = fmt;
            worker.acc = SampleByteAccumulator::new(rate, opts.center_hz, fmt);
            worker.scanner.reset();
            worker.reorder.reset();
            worker.continuity = RtpContinuityTracker::new(rate);
        }

        let (ready, dropped_dup) = worker.reorder.push(BufferedRtpPacket {
            seq: pkt.seq,
            timestamp: pkt.timestamp,
            ssrc: pkt.ssrc,
            payload_type: pkt.payload_type,
            payload: pkt.payload,
            received_at: pkt.arrived_at,
            rx_inst: pkt.rx_inst,
        });
        if dropped_dup {
            stats.rtp_duplicates += 1;
        }
        for ordered in ready {
            worker.process_ordered_rtp(ordered, out, &mut stats);
        }
        worker.drain_reorder_expired(pkt.rx_inst, out, &mut stats);
    }

    stop.store(true, Ordering::Release);
    let _ = rtp_handle.join();
    let _ = status_handle.join();

    // Final reorder drain and flush scan across all active SSRCs
    let mut keys: Vec<u32> = workers.keys().copied().collect();
    keys.sort_unstable();
    for ssrc in keys {
        if let Some(w) = workers.get_mut(&ssrc) {
            w.drain_reorder_all(out, &mut stats);
            w.flush_scan(out);
            w.disc_log.flush();
        }
    }

    let (dropped, fatal) = {
        let g = lock.lock().unwrap();
        (g.dropped_packets, g.fatal_err.clone())
    };
    if dropped > 0 {
        eprintln!("[ohfd-decode] ka9q warning: dropped {dropped} queued RTP packets during overrun");
    }
    if let Some(err) = fatal {
        return Err(err);
    }
    Ok(stats)
}

fn run_ka9q_mode(
    opts: &Ka9qRxOpts<'_>,
    out: &mut OutputPipeline,
    stop: &Arc<AtomicBool>,
) -> Result<(), String> {
    let data_addr = resolve_udp_addr(opts.group, Some(KA9Q_DEFAULT_RTP_PORT))?;
    let status_addr = SocketAddr::new(data_addr.ip(), opts.status_port);

    eprintln!(
        "[ohfd-decode] ka9q subscribing to '{}' -> RTP {} + status {} (iface {})",
        opts.group, data_addr, status_addr, opts.mcast_iface
    );

    let data_sock = match data_addr {
        SocketAddr::V4(v4) if v4.ip().is_multicast() => bind_multicast_v4(v4, opts.mcast_iface)?,
        other => UdpSocket::bind(other).map_err(|e| format!("ka9q RTP bind {other}: {e}"))?,
    };
    let status_sock = match status_addr {
        SocketAddr::V4(v4) if v4.ip().is_multicast() => bind_multicast_v4(v4, opts.mcast_iface)?,
        other => UdpSocket::bind(other).map_err(|e| format!("ka9q status bind {other}: {e}"))?,
    };

    let _stats = run_ka9q_sockets_pipeline(data_sock, status_sock, opts, out, stop)?;
    Ok(())
}

fn validate_cli_input_flags(cli: &Cli) -> Result<(), String> {
    let wav_present = cli.wav.is_some() || cli.positional_wav.is_some();
    let input_modes = usize::from(wav_present)
        + usize::from(cli.udp.is_some())
        + usize::from(cli.ka9q.is_some());
    if input_modes > 1 {
        return Err("specify at most one of --wav, --udp, or --ka9q".to_owned());
    }
    if cli.ka9q.is_some() {
        let mut bad = Vec::new();
        if cli.dial.is_some() {
            bad.push("--dial");
        }
        if cli.rate.is_some() {
            bad.push("--rate");
        }
        if cli.format.is_some() {
            bad.push("--format");
        }
        if !bad.is_empty() {
            return Err(format!(
                "do not pass {} with --ka9q (radiod status packets supply dial, sample rate, and PCM format automatically per SSRC)",
                bad.join(", ")
            ));
        }
    }
    Ok(())
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    validate_cli_input_flags(&cli)?;
    let wav_path = cli.wav.or(cli.positional_wav);
    let ka9q_mode = cli.ka9q.is_some();
    let rate = cli.rate.unwrap_or(12_000);

    let dial_hz = match cli.dial.as_deref() {
        Some(s) => Some(parse_freq_hz(s)?),
        None => None,
    };
    let rtp_ssrc = match cli.rtp_ssrc.as_deref() {
        Some(s) => Some(parse_ssrc(s)?),
        None => None,
    };
    let tiers = parse_tiers(&cli.tiers)?;
    validate_center_hz(cli.center_hz, None)?;
    if !(35..=600).contains(&cli.ring_sec) {
        return Err(format!(
            "invalid --ring-sec {} (must be 35..=600)",
            cli.ring_sec
        ));
    }
    if !cli.scan_interval.is_finite() || !(2.0..=120.0).contains(&cli.scan_interval) {
        return Err(format!(
            "invalid --scan-interval {} (must be 2..=120 s)",
            cli.scan_interval
        ));
    }
    validate_udp_opts(cli.udp_rcvbuf, cli.udp_queue_sec)?;

    let enforce_l16_pt = cli.rtp && cli.format.is_none();
    let fmt: SampleFormat = match cli.format {
        Some(f) => f.into(),
        None if cli.rtp => SampleFormat::S16Be,
        None => SampleFormat::S16Le,
    };

    if cli.pskreporter && !ka9q_mode && dial_hz.is_none() {
        return Err(
            "--pskreporter requires --dial <freq> (or --ka9q) so RF frequencies are valid"
                .to_owned(),
        );
    }

    let psk = if cli.pskreporter {
        let cfg = PskConfig {
            rx_callsign: cli.rx_call.clone(),
            rx_locator: cli.rx_grid.clone(),
            antenna: cli.antenna.clone(),
            rig: cli.rig.clone(),
            ..PskConfig::default()
        };
        Some(Arc::new(PskReporterClient::start(cfg)?))
    } else {
        None
    };

    let igate = if cli.aprs || cli.sondehub {
        let valid_rx_call = extract_base_call(&cli.rx_call)
            .filter(|(_, base)| is_valid_callsign(base))
            .map(|(full, _)| full)
            .ok_or_else(|| {
                format!(
                    "--aprs/--sondehub require a valid --rx-call (got '{}'; placeholder N0CALL is rejected)",
                    cli.rx_call
                )
            })?;
        let aprs_passcode = std::env::var("OHF_APRS_PASSCODE")
            .ok()
            .filter(|s| !s.trim().is_empty());
        if cli.aprs && aprs_passcode.is_none() {
            return Err(
                "--aprs requires OHF_APRS_PASSCODE in the environment (never passed on CLI)"
                    .to_owned(),
            );
        }
        let cfg = IgateConfig {
            local_callsign: valid_rx_call,
            local_grid: cli.rx_grid.clone(),
            software_version: format!("ohfd-decode-{}", env!("CARGO_PKG_VERSION")),
            aprs_enabled: cli.aprs,
            aprs_passcode,
            sondehub_enabled: cli.sondehub,
            pskreporter_ohfd_enabled: psk.is_some(),
            ..IgateConfig::default()
        };
        let psk_fn: Option<PskForwardFn> = psk.as_ref().map(|p| {
            let p_clone = Arc::clone(p);
            Arc::new(move |ev: &OhfdDecodeEvent| p_clone.submit_ohfd(ev)) as PskForwardFn
        });
        let ig = OhfIgate::start(cfg, psk_fn, None).ok_or_else(|| {
            "failed to start ohf-igate (check --rx-call and OHF_APRS_PASSCODE)".to_owned()
        })?;
        Some(ig)
    } else {
        None
    };

    let ka9q_live_dials: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
    let public_directory = cli
        .directory_url
        .as_deref()
        .is_some_and(ohf_igate::is_public_directory_url);

    let directory = if let Some(ref dir_url) = cli.directory_url {
        if wav_path.is_some() && ohf_igate::is_public_directory_url(dir_url) {
            return Err(format!(
                "refusing live directory upload to public '{dir_url}' in offline --wav mode (use a localhost test server or live stdin/UDP audio)"
            ));
        }
        let (static_dials, dials_source): (Vec<u64>, Option<DialsFreqSourceFn>) = if ka9q_mode {
            let src_arc = Arc::clone(&ka9q_live_dials);
            let src: DialsFreqSourceFn =
                Arc::new(move || src_arc.lock().map(|g| g.clone()).unwrap_or_default());
            (Vec::new(), Some(src))
        } else {
            let d_hz = dial_hz.ok_or_else(|| {
                "--directory-url requires --dial <freq> (or --ka9q) so monitored band and RF spot frequencies are valid".to_owned()
            })?;
            let d_hz_u64 = d_hz.round() as u64;
            let reported_dial_hz = if ohf_igate::is_public_directory_url(dir_url) {
                ohf_igate::canonical_ohfd_band_for_rx_freq(d_hz_u64, cli.center_hz)
                    .map(|(_, canonical_dial)| canonical_dial)
                    .ok_or_else(|| {
                        format!(
                            "--directory-url '{dir_url}' requires a canonical OHFD Narrow calling dial frequency (got {:.4} MHz with --center-hz {:.0}; e.g. 14.085M on 20m, 10.145M on 30m, 7.044M on 40m)",
                            d_hz / 1e6,
                            cli.center_hz
                        )
                    })?
            } else {
                d_hz_u64
            };
            (vec![reported_dial_hz], None)
        };
        let token = std::env::var("OHF_DIRECTORY_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let cfg = DirectoryConfig {
            base_url: dir_url.clone(),
            rx_callsign: cli.rx_call.clone(),
            rx_grid: cli.rx_grid.clone(),
            dials_hz: static_dials,
            dials_source,
            software: format!("ohfd-decode {}", env!("CARGO_PKG_VERSION")),
            rig: cli.rig.clone(),
            antenna: cli.antenna.clone(),
            web_url: cli.directory_web_url.clone(),
            token,
            report_spots: !cli.directory_no_spots,
            ..DirectoryConfig::default()
        };
        Some(OhfdDirectoryClient::start(cfg)?)
    } else {
        None
    };

    let rx_cfg = OhfdRxConfig {
        tiers,
        search_bw_hz: cli.search_bw_hz.clamp(40.0, 400.0),
        max_drift_hz_per_min: cli.max_drift.clamp(0.0, 20.0),
        osd_order: cli.osd_order.min(3),
        ..OhfdRxConfig::default()
    };

    let stop = Arc::new(AtomicBool::new(false));
    let stop_sig = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || {
        stop_sig.store(true, Ordering::Release);
    });

    let mut out = OutputPipeline {
        dial_hz,
        center_hz: cli.center_hz,
        rx_call: cli.rx_call,
        rx_grid: cli.rx_grid,
        pretty: cli.pretty,
        quiet: cli.quiet,
        log_dir: cli.log_dir,
        psk,
        igate,
        directory,
        dedup: DedupCache::new(),
        total_decodes: 0,
    };

    let res = if let Some(path) = wav_path {
        run_wav_mode(&path, &rx_cfg, &mut out)
    } else if let Some(ka9q_group) = cli.ka9q {
        let opts = Ka9qRxOpts {
            group: &ka9q_group,
            status_port: cli.ka9q_status_port,
            mcast_iface: cli.multicast_iface,
            pinned_ssrc: rtp_ssrc,
            ring_sec: cli.ring_sec,
            scan_interval: cli.scan_interval,
            rx_cfg,
            center_hz: out.center_hz,
            pretty: out.pretty,
            rcvbuf_bytes: cli.udp_rcvbuf,
            queue_sec: cli.udp_queue_sec,
            public_directory,
            live_dials_hz: ka9q_live_dials,
            idle_ssrc_timeout: KA9Q_DEFAULT_IDLE_SSRC_TIMEOUT,
            max_workers: KA9Q_DEFAULT_MAX_WORKERS,
        };
        run_ka9q_mode(&opts, &mut out, &stop)
    } else {
        let mut scanner = StreamScanner::new(cli.ring_sec, cli.scan_interval, rx_cfg);
        if let Some(udp_addr) = cli.udp {
            let opts = UdpRxOpts {
                addr_str: &udp_addr,
                mcast_iface: cli.multicast_iface,
                rtp: cli.rtp,
                rtp_ssrc,
                enforce_l16_pt,
                rate,
                fmt,
                center_hz: out.center_hz,
                pretty: out.pretty,
                rcvbuf_bytes: cli.udp_rcvbuf,
                queue_sec: cli.udp_queue_sec,
            };
            run_udp_mode(&opts, &mut scanner, &mut out, &stop)
        } else {
            run_stdin_mode(rate, fmt, &mut scanner, &mut out, &stop)
        }
    };

    out.shutdown();
    res
}

fn main() {
    if let Err(e) = run() {
        eprintln!("ohfd-decode: {e}");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_freq_hz_supports_hz_khz_and_mhz_and_rejects_overflow() {
        assert_eq!(parse_freq_hz("14085000").unwrap(), 14_085_000.0);
        assert_eq!(parse_freq_hz("14085k").unwrap(), 14_085_000.0);
        assert_eq!(parse_freq_hz("14.085M").unwrap(), 14_085_000.0);
        assert!(parse_freq_hz("14085000M").is_err());
        assert!(parse_freq_hz("bad").is_err());
        assert!(parse_freq_hz("-100").is_err());
    }

    #[test]
    fn parse_ssrc_accepts_decimal_and_hex() {
        assert_eq!(parse_ssrc("14085000").unwrap(), 14_085_000);
        assert_eq!(parse_ssrc("0xDEADBEEF").unwrap(), 0xDEAD_BEEF);
        assert!(parse_ssrc("xyz").is_err());
    }

    #[test]
    fn parse_tiers_accepts_short_and_full_names() {
        assert_eq!(
            parse_tiers("30,60,120").unwrap(),
            vec![OhfdTier::Ohfd30, OhfdTier::Ohfd60, OhfdTier::Ohfd120]
        );
        assert_eq!(
            parse_tiers("OHFD30, d120, 30").unwrap(),
            vec![OhfdTier::Ohfd30, OhfdTier::Ohfd120]
        );
        assert!(parse_tiers("99").is_err());
    }

    #[test]
    fn schema7_and_stage_label_match_ohf_modemd() {
        let (schema, val) = ohfd_payload_to_json(&OhfdPayload::Control(OhfdControlPayload::Raw {
            bits35: 0x5_55AA_1234,
        }));
        assert_eq!(schema, 7);
        assert_eq!(val["kind"], "raw");
        assert_eq!(val["sub_id"], 7);
        assert_eq!(val["bits35_hex"], "0x555AA1234");
        assert_eq!(stage_label(OhfdDecoderStage::Bp), "BP");
        assert_eq!(stage_label(OhfdDecoderStage::Osd(2)), "OSD2");
    }

    #[test]
    fn dedup_cache_suppresses_repeat_within_3hz_and_allows_distinct_seq_or_freq() {
        let mut cache = DedupCache::new();
        let t0 = Instant::now();
        let abs0 = (102.1 * OHFD_BASEBAND_FS_HZ).round() as u64;
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2600.0, t0, Some((1, 0, abs0))));
        assert!(!cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2601.8, t0, Some((1, 0, abs0 + 40))));
        assert!(cache.is_new("NT7S", 2, OhfdTier::Ohfd30, 2600.0, t0, Some((1, 0, abs0))));
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd60, 2600.0, t0, Some((1, 0, abs0))));
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2610.0, t0, Some((1, 0, abs0))));

        // Another SSRC scanner (scanner_id=2) advancing past abs0 must NOT evict scanner 1's entry.
        let t_later = t0 + Duration::from_secs(200);
        assert!(cache.is_new(
            "W1AW",
            0,
            OhfdTier::Ohfd30,
            7_046_600.0,
            t_later,
            Some((2, 500_000, 520_000))
        ));
        // Scanner 1 re-scanning the exact same burst after >180 s wall-clock while still in ring
        // (window_start = 66_400 <= abs0) MUST still be suppressed!
        assert!(!cache.is_new(
            "NT7S",
            1,
            OhfdTier::Ohfd30,
            2600.0,
            t_later,
            Some((1, 66_400, abs0))
        ));
        // Once scanner 1's ring advances past abs0 + tol AND wall-clock > TTL, a new burst passes.
        let new_win = abs0 + DEDUP_SAMPLE_TOL_SAMPLES + 10_000;
        assert!(cache.is_new(
            "NT7S",
            1,
            OhfdTier::Ohfd30,
            2600.0,
            t_later,
            Some((1, new_win, new_win + 40_000))
        ));
    }

    #[test]
    fn rtp_stream_lock_rejects_non_l16_pt_and_unlocks_after_idle_timeout() {
        let t0 = Instant::now();
        let mut lock = RtpStreamLock::new(None, true);
        // Non-L16 static PT (0 = PCMU) rejected
        assert_eq!(lock.accept(0, 0x1111, t0), (false, false, false));
        // Dynamic L16 PT (96) accepted and locks SSRC 0x1111
        assert_eq!(lock.accept(96, 0x1111, t0), (true, true, false));
        // Competing SSRC rejected while 0x1111 is active
        assert_eq!(
            lock.accept(96, 0x2222, t0 + Duration::from_secs(2)),
            (false, false, false)
        );
        // After >= RTP_SSRC_IDLE_UNLOCK silence (e.g. radiod restart), new SSRC is accepted
        assert_eq!(
            lock.accept(
                11,
                0x2222,
                t0 + RTP_SSRC_IDLE_UNLOCK + Duration::from_millis(10)
            ),
            (true, true, true)
        );
    }

    #[test]
    fn cli_directory_flags_default_off_and_parse_when_enabled() {
        let off = Cli::parse_from(["ohfd-decode", "--wav", "sample.wav"]);
        assert!(off.directory_url.is_none());
        assert!(off.directory_web_url.is_empty());
        assert!(!off.directory_no_spots);

        let on = Cli::parse_from([
            "ohfd-decode",
            "--dial",
            "14.085M",
            "--rx-call",
            "NT7S",
            "--rx-grid",
            "CN85kc",
            "--directory-url",
            "https://ohfd.org",
            "--directory-web-url",
            "https://nt7s.com",
            "--directory-no-spots",
        ]);
        assert_eq!(on.directory_url.as_deref(), Some("https://ohfd.org"));
        assert_eq!(on.directory_web_url, "https://nt7s.com");
        assert!(on.directory_no_spots);
    }

    #[test]
    fn cli_udp_buffer_and_queue_flags_parse_defaults_and_overrides() {
        let def = Cli::parse_from(["ohfd-decode", "--udp", "127.0.0.1:5004", "--rtp"]);
        assert_eq!(def.udp_rcvbuf, DEFAULT_UDP_RCVBUF_BYTES);
        assert_eq!(def.udp_queue_sec, DEFAULT_UDP_QUEUE_SEC);

        let custom = Cli::parse_from([
            "ohfd-decode",
            "--udp",
            "127.0.0.1:5004",
            "--rtp",
            "--udp-rcvbuf",
            "0",
            "--udp-queue-sec",
            "45",
        ]);
        assert_eq!(custom.udp_rcvbuf, 0);
        assert_eq!(custom.udp_queue_sec, 45.0);
    }

    #[test]
    fn validate_udp_opts_enforces_bounds() {
        assert!(validate_udp_opts(0, DEFAULT_UDP_QUEUE_SEC).is_ok());
        assert!(validate_udp_opts(MIN_UDP_RCVBUF_BYTES, MIN_UDP_QUEUE_SEC).is_ok());
        assert!(validate_udp_opts(MAX_UDP_RCVBUF_BYTES, MAX_UDP_QUEUE_SEC).is_ok());

        assert!(validate_udp_opts(MIN_UDP_RCVBUF_BYTES - 1, 30.0).is_err());
        assert!(validate_udp_opts(MAX_UDP_RCVBUF_BYTES + 1, 30.0).is_err());
        assert!(validate_udp_opts(DEFAULT_UDP_RCVBUF_BYTES, 1.9).is_err());
        assert!(validate_udp_opts(DEFAULT_UDP_RCVBUF_BYTES, 300.1).is_err());
        assert!(validate_udp_opts(DEFAULT_UDP_RCVBUF_BYTES, f64::NAN).is_err());
        assert!(validate_udp_opts(DEFAULT_UDP_RCVBUF_BYTES, f64::INFINITY).is_err());
    }

    #[test]
    fn rtp_continuity_tracker_handles_wraparound_gaps_dups_ooo_and_resync() {
        let t0 = Instant::now();
        let mut tr = RtpContinuityTracker::new(12_000);
        // 16-bit seq wraparound + 32-bit timestamp wraparound: 0 false gaps
        let ts0 = u32::MAX - 100;
        assert_eq!(
            tr.observe(65_534, ts0, 240, t0),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr.observe(65_535, ts0.wrapping_add(240), 240, t0 + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr.observe(0, ts0.wrapping_add(480), 240, t0 + Duration::from_millis(40)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr.observe(1, ts0.wrapping_add(720), 240, t0 + Duration::from_millis(60)),
            RtpContinuityEvent::Contiguous
        );

        // Missing 4 packets (seq 2,3,4,5) -> 960 samples missing
        assert_eq!(
            tr.observe(6, ts0.wrapping_add(720 + 5 * 240), 240, t0 + Duration::from_millis(160)),
            RtpContinuityEvent::Gap {
                lost_packets: 4,
                missing_samples: 960,
                prev_seq: 1,
                curr_seq: 6,
                ts_delta: 960,
            }
        );

        // Duplicate & out-of-order rejected without advancing state
        assert_eq!(
            tr.observe(6, ts0.wrapping_add(720 + 5 * 240), 240, t0 + Duration::from_millis(165)),
            RtpContinuityEvent::Duplicate
        );
        assert_eq!(
            tr.observe(4, ts0.wrapping_add(720 + 3 * 240), 240, t0 + Duration::from_millis(170)),
            RtpContinuityEvent::OutOfOrder
        );

        // Sender-side timestamp jump without seq gap (seq 6 -> 7, +2400 instead of +240)
        assert_eq!(
            tr.observe(7, ts0.wrapping_add(720 + 5 * 240 + 2400), 240, t0 + Duration::from_millis(360)),
            RtpContinuityEvent::Gap {
                lost_packets: 0,
                missing_samples: 2160,
                prev_seq: 6,
                curr_seq: 7,
                ts_delta: 2160,
            }
        );

        // seq_diff > 1 with ts_delta == 0 on confirmed 1:1 clock -> 0 missing audio samples
        let ts7 = ts0.wrapping_add(720 + 5 * 240 + 2400);
        assert_eq!(
            tr.observe(9, ts7.wrapping_add(240), 240, t0 + Duration::from_millis(380)),
            RtpContinuityEvent::Gap {
                lost_packets: 1,
                missing_samples: 0,
                prev_seq: 7,
                curr_seq: 9,
                ts_delta: 0,
            }
        );

        // Idle >= RTP_SSRC_IDLE_UNLOCK with sequence restart triggers Resync instead of permanent OOO
        assert_eq!(
            tr.observe(1, 1000, 240, t0 + Duration::from_secs(10)),
            RtpContinuityEvent::Resync {
                prev_seq: 9,
                curr_seq: 1,
            }
        );
    }

    #[test]
    fn rtp_continuity_tracker_edge_cases_resync_idle_and_non1to1_clock() {
        let t0 = Instant::now();

        // 16 consecutive OOO packets trigger Resync rather than permanently wedging.
        let mut tr = RtpContinuityTracker::new(12_000);
        assert_eq!(tr.observe(100, 1000, 240, t0), RtpContinuityEvent::Contiguous);
        assert_eq!(
            tr.observe(101, 1240, 240, t0 + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        for i in 0..(RTP_OOO_RESYNC_THRESHOLD - 1) {
            assert_eq!(
                tr.observe(
                    10u16.wrapping_add(i as u16),
                    i * 240,
                    240,
                    t0 + Duration::from_millis(40 + (i as u64) * 20)
                ),
                RtpContinuityEvent::OutOfOrder
            );
        }
        assert_eq!(
            tr.observe(
                10u16.wrapping_add((RTP_OOO_RESYNC_THRESHOLD - 1) as u16),
                (RTP_OOO_RESYNC_THRESHOLD - 1) * 240,
                240,
                t0 + Duration::from_millis(500)
            ),
            RtpContinuityEvent::Resync {
                prev_seq: 101,
                curr_seq: 10u16.wrapping_add((RTP_OOO_RESYNC_THRESHOLD - 1) as u16),
            }
        );

        // Idle >= 5s with seq_diff == 0 triggers Resync; idle with forward seq & implausible ts -> Resync.
        let mut tr_idle = RtpContinuityTracker::new(12_000);
        assert_eq!(tr_idle.observe(50, 50_000, 240, t0), RtpContinuityEvent::Contiguous);
        assert_eq!(
            tr_idle.observe(51, 50_240, 240, t0 + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr_idle.observe(51, 900, 240, t0 + Duration::from_secs(7)),
            RtpContinuityEvent::Resync {
                prev_seq: 51,
                curr_seq: 51,
            }
        );
        assert_eq!(
            tr_idle.observe(52, 1_140, 240, t0 + Duration::from_secs(7) + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        // Forward seq after 10 s idle with negative ts_delta -> Resync (not bogus Gap).
        assert_eq!(
            tr_idle.observe(60, 100, 240, t0 + Duration::from_secs(20)),
            RtpContinuityEvent::Resync {
                prev_seq: 52,
                curr_seq: 60,
            }
        );

        // Huge seq_diff == 1 timestamp jump (> max_sane_gap) -> Resync instead of multi-hour Gap.
        let mut tr_jump = RtpContinuityTracker::new(12_000);
        assert_eq!(tr_jump.observe(1, 0, 240, t0), RtpContinuityEvent::Contiguous);
        assert_eq!(
            tr_jump.observe(2, 240, 240, t0 + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr_jump.observe(3, 12_000 * 700, 240, t0 + Duration::from_millis(40)),
            RtpContinuityEvent::Resync {
                prev_seq: 2,
                curr_seq: 3,
            }
        );

        // Non-divisible 90 kHz RTP clock on 12 kHz PCM (1800 ticks per 240-sample packet):
        // latches non-1:1 after 2 matching steps and falls back to pkt-count on gaps.
        let mut tr90k = RtpContinuityTracker::new(12_000);
        assert_eq!(tr90k.observe(10, 0, 240, t0), RtpContinuityEvent::Contiguous);
        assert_eq!(
            tr90k.observe(11, 1800, 240, t0 + Duration::from_millis(20)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr90k.observe(12, 3600, 240, t0 + Duration::from_millis(40)),
            RtpContinuityEvent::Contiguous
        );
        assert_eq!(
            tr90k.observe(15, 9000, 240, t0 + Duration::from_millis(100)),
            RtpContinuityEvent::Gap {
                lost_packets: 2,
                missing_samples: 480,
                prev_seq: 12,
                curr_seq: 15,
                ts_delta: 5160,
            }
        );
    }

    #[test]
    fn udp_audio_queue_eviction_preserves_carried_events_and_guards_oversized_packets() {
        let q = UdpAudioQueue::new(1_024, 16, Some(2_097_152));
        let now = SystemTime::now();

        let mk = |sz: usize, events: Vec<ReaderEvent>| UdpPacketItem {
            payload: vec![0xAB; sz],
            received_at: now,
            rtp_meta: None,
            preceding_events: events,
            preceding_overrun: None,
        };

        // Push 2 packets of 512 B (exactly fills 1024 B budget).
        q.push(mk(
            512,
            vec![ReaderEvent::RtpGap {
                ssrc: 1,
                lost_packets: 2,
                missing_samples: 480,
                prev_seq: 1,
                curr_seq: 4,
                ts_delta: 480,
            }],
        ));
        q.push(mk(
            512,
            vec![ReaderEvent::SsrcSwitch {
                new_ssrc: 2,
                payload_type: 122,
            }],
        ));

        // Oversized single packet (> 1024 B) must be dropped at tail WITHOUT evicting valid items!
        q.push(mk(2_048, Vec::new()));
        {
            let g = q.inner.lock().unwrap();
            assert_eq!(g.items.len(), 2, "oversized datagram must not wipe valid queued packets");
            assert_eq!(g.stats.queue_overruns, 1);
            assert_eq!(g.stats.queue_dropped_packets, 1);
        }

        // Next valid 512 B packet evicts oldest (carrying RtpGap 480 samples) and attaches tail overrun.
        q.push(mk(512, Vec::new()));

        let (item1, ov1, _) = q.try_pop();
        let ov1 = ov1.expect("front eviction PendingOverrun expected");
        assert_eq!(ov1.dropped_packets, 1);
        assert_eq!(ov1.dropped_bytes, 512);
        assert_eq!(ov1.carried_gap_samples, 480);
        assert!(!ov1.carried_force_reset);
        let item1 = item1.expect("second valid packet survived");
        assert_eq!(item1.payload.len(), 512);
        assert!(item1.preceding_overrun.is_none());

        let (item2, ov2, empty) = q.try_pop();
        assert!(ov2.is_none());
        let item2 = item2.expect("third valid packet survived");
        let tail_ov = item2
            .preceding_overrun
            .expect("oversized tail overrun must arrive right before the packet after it");
        assert_eq!(tail_ov.dropped_packets, 1);
        assert_eq!(tail_ov.dropped_bytes, 2_048);
        assert!(empty);
    }

    #[test]
    fn udp_rcvbuf_sets_and_queries_effective_size() {
        let sock = UdpSocket::bind("127.0.0.1:0").expect("bind loopback");
        let (eff_default, warn_default) = configure_udp_rcvbuf(&sock, 0);
        assert!(warn_default.is_none());
        #[cfg(any(unix, windows))]
        assert!(eff_default.is_some_and(|n| n > 0));

        let (eff_req, _warn_req) = configure_udp_rcvbuf(&sock, DEFAULT_UDP_RCVBUF_BYTES);
        #[cfg(any(unix, windows))]
        assert!(eff_req.is_some_and(|n| n > 0));
    }

    fn build_rtp_l16_packet(pt: u8, seq: u16, ts: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(12 + payload.len());
        pkt.push(0x80); // V=2, P=0, X=0, CC=0
        pkt.push(pt & 0x7F);
        pkt.extend_from_slice(&seq.to_be_bytes());
        pkt.extend_from_slice(&ts.to_be_bytes());
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        pkt.extend_from_slice(payload);
        pkt
    }

    /// Empty-payload RTP packets must never lock onto a stream or swallow an SSRC switch reset.
    #[test]
    fn empty_rtp_payload_does_not_swallow_ssrc_switch() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: None,
            enforce_l16_pt: true,
            rate: 12_000,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 10.0,
        };
        let mut scanner = StreamScanner::new(40, 120.0, OhfdRxConfig::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let rx_state = Arc::new((Mutex::new(0usize), Condvar::new()));
        let rx_state_sender = Arc::clone(&rx_state);

        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            // Empty packet with SSRC 0xDEAD must be ignored before locking.
            let empty_pkt = build_rtp_l16_packet(122, 1, 0, 0xDEAD, &[]);
            tx_sock.send_to(&empty_pkt, rx_addr).expect("send empty");
            // Real audio packet with SSRC 0xBEEF must lock cleanly as the first stream.
            let audio_pkt = build_rtp_l16_packet(122, 10, 240, 0xBEEF, &vec![0u8; 480]);
            tx_sock.send_to(&audio_pkt, rx_addr).expect("send audio");

            let (lock, cv) = &*rx_state_sender;
            let mut count = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while *count < 1 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(count, rem).unwrap();
                count = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let mut seen_ssrcs = Vec::new();
        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |_sc, _window_end| {},
            |item| {
                if let Some(m) = item.rtp_meta {
                    seen_ssrcs.push(m.ssrc);
                }
                let (lock, cv) = &*rx_state;
                let mut count = lock.lock().unwrap();
                *count += 1;
                cv.notify_all();
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");
        assert_eq!(seen_ssrcs, vec![0xBEEF]);
        assert_eq!(stats.rx_packets, 1);
        assert_eq!(stats.ssrc_switches, 0);
    }

    #[test]
    fn rtp_reorder_buffer_unit_wraparound_duplicates_and_timeout_flush() {
        let t0 = Instant::now();
        let now_sys = SystemTime::now();
        let mk = |seq: u16, dt_ms: u64| BufferedRtpPacket {
            seq,
            timestamp: (seq as u32).wrapping_mul(240),
            ssrc: 0x1234,
            payload_type: 122,
            payload: vec![0u8; 480],
            received_at: now_sys,
            rx_inst: t0 + Duration::from_millis(dt_ms),
        };

        let mut rb = RtpReorderBuffer::new();
        // 16-bit sequence wraparound swap: 65535, 1, 0, 2 -> exact [65535, 0, 1, 2]
        let (r0, dup0) = rb.push(mk(65_535, 0));
        assert!(!dup0);
        assert_eq!(r0.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![65_535]);

        let (r1, dup1) = rb.push(mk(1, 20));
        assert!(!dup1);
        assert!(r1.is_empty(), "seq 1 should wait briefly for missing seq 0");

        // Duplicate of buffered future packet seq 1 is rejected cleanly.
        let (r_dup, dup2) = rb.push(mk(1, 25));
        assert!(dup2);
        assert!(r_dup.is_empty());

        // Missing seq 0 arrives -> emits [0, 1] in order immediately.
        let (r2, dup3) = rb.push(mk(0, 30));
        assert!(!dup3);
        assert_eq!(r2.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![0, 1]);

        let (r3, dup4) = rb.push(mk(2, 40));
        assert!(!dup4);
        assert_eq!(r3.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![2]);

        // Truly lost packet seq 3: seq 4 waits until RTP_REORDER_HOLD_TIMEOUT expires.
        let (r4, _) = rb.push(mk(4, 60));
        assert!(r4.is_empty());
        assert!(rb.flush_expired(t0 + Duration::from_millis(120)).is_empty());
        let expired = rb.flush_expired(t0 + Duration::from_millis(165));
        assert_eq!(expired.iter().map(|p| p.seq).collect::<Vec<_>>(), vec![4]);
    }

    /// Reordered RTP packets within the reorder window (e.g. `10, 12, 11, 13`) are delivered in
    /// order with zero false gaps; a packet arriving after the reorder window has flushed past it
    /// is classified as `OutOfOrder` and dropped while the gap is zero-filled.
    #[test]
    fn udp_rtp_reorders_swapped_packets_without_gap_and_drops_late_after_window() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: Some(14_085),
            enforce_l16_pt: true,
            rate: 12_000,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 10.0,
        };
        let mut scanner = StreamScanner::new(40, 120.0, OhfdRxConfig::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let observed_sync = Arc::new((Mutex::new(Vec::<u16>::new()), Condvar::new()));
        let observed_sync_sender = Arc::clone(&observed_sync);

        // Phase 1: swapped 10, 12, 11, 13 -> must arrive as [10, 11, 12, 13] (4 packets, 0 gaps).
        // Phase 2: omit 14, send 15..=24 (10 packets > 8-pkt reorder cap) -> flushes gap 13->15,
        // then send late seq 14 -> must be dropped as OutOfOrder (total 14 ingested packets).
        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let payload = vec![0u8; 480];
            let send_seq = |seq: u16| {
                let ts = (seq as u32) * 240;
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &payload);
                tx_sock.send_to(&pkt, rx_addr).expect("send rtp");
            };

            for seq in [10u16, 12, 11, 13] {
                send_seq(seq);
                thread::sleep(Duration::from_millis(5));
            }
            for seq in 15u16..=24 {
                send_seq(seq);
                thread::sleep(Duration::from_millis(2));
            }
            // Wait until consumer has seen through seq 24 (proving reorder window flushed past 14).
            {
                let (lock, cv) = &*observed_sync_sender;
                let mut seqs = lock.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !seqs.contains(&24) {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (g, _) = cv.wait_timeout(seqs, rem).unwrap();
                    seqs = g;
                }
            }
            // Now send late seq 14 + trailing seq 25 so waiting for seq 25 guarantees late 14 was processed.
            send_seq(14);
            thread::sleep(Duration::from_millis(5));
            send_seq(25);

            let (lock, cv) = &*observed_sync_sender;
            let mut seqs = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !seqs.contains(&25) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(seqs, rem).unwrap();
                seqs = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |_sc, _window_end| {},
            |item| {
                let seq = item.rtp_meta.expect("RTP meta").sequence_number;
                let (lock, cv) = &*observed_sync;
                let mut seqs = lock.lock().unwrap();
                seqs.push(seq);
                cv.notify_all();
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");
        let observed = observed_sync.0.lock().unwrap().clone();

        let expected: Vec<u16> = [10, 11, 12, 13]
            .into_iter()
            .chain(15u16..=25)
            .collect();
        assert_eq!(observed, expected, "swapped 10,12,11,13 must be reordered; late 14 dropped");
        assert_eq!(stats.rtp_gaps, 1, "only truly missed seq 14 should trigger a gap");
        assert_eq!(stats.rtp_lost_packets, 1);
        assert_eq!(stats.rtp_out_of_order, 1, "late seq 14 after gap must count as OOO");
        assert_eq!(stats.zero_filled_samples, 240);
        assert_eq!(stats.discontinuities, 1);
    }

    /// Post-lock empty-payload RTP packets advance sequence tracking without creating phantom gaps
    /// or injecting silence (handling both advancing and repeated RTP timestamps).
    #[test]
    fn udp_rtp_post_lock_empty_payload_advances_sequence_without_false_gap() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: None,
            enforce_l16_pt: true,
            rate: 12_000,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 10.0,
        };
        let mut scanner = StreamScanner::new(40, 120.0, OhfdRxConfig::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let observed_sync = Arc::new((Mutex::new(Vec::<u16>::new()), Condvar::new()));
        let observed_sync_sender = Arc::clone(&observed_sync);

        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let audio = vec![0u8; 480];
            // seq 20 (audio, ts=0) -> seq 21 (empty, ts=240) -> seq 22 (audio, ts=240)
            // -> seq 23 (empty, repeated ts=240) -> seq 24 (audio, ts=480)
            let pkts = [
                build_rtp_l16_packet(122, 20, 0, 0xCAFE, &audio),
                build_rtp_l16_packet(122, 21, 240, 0xCAFE, &[]),
                build_rtp_l16_packet(122, 22, 240, 0xCAFE, &audio),
                build_rtp_l16_packet(122, 23, 240, 0xCAFE, &[]),
                build_rtp_l16_packet(122, 24, 480, 0xCAFE, &audio),
            ];
            for pkt in &pkts {
                tx_sock.send_to(pkt, rx_addr).expect("send rtp");
                thread::sleep(Duration::from_millis(5));
            }
            let (lock, cv) = &*observed_sync_sender;
            let mut seqs = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while seqs.len() < 3 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(seqs, rem).unwrap();
                seqs = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |_sc, _window_end| {},
            |item| {
                let seq = item.rtp_meta.expect("RTP meta").sequence_number;
                let (lock, cv) = &*observed_sync;
                let mut seqs = lock.lock().unwrap();
                seqs.push(seq);
                cv.notify_all();
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");
        let observed = observed_sync.0.lock().unwrap().clone();
        assert_eq!(observed, vec![20, 22, 24]);
        assert_eq!(stats.ingested_packets, 3);
        assert_eq!(stats.rtp_gaps, 0, "post-lock empty RTP packets must not cause false gaps");
        assert_eq!(stats.rtp_lost_packets, 0);
        assert_eq!(stats.rtp_resyncs, 0);
        assert_eq!(stats.discontinuities, 0);
        assert_eq!(stats.zero_filled_samples, 0);
    }

    /// Issue #162 regression test #1:
    /// Stream 250 numbered RTP packets at 50 pkt/s (12 kHz, 240 samples/pkt = 5.0 s) while
    /// stalling the scan worker for 5 seconds. Verify all 250 packets arrive in order,
    /// timestamps advance by 240 samples, and neither RTP nor queue drops increase.
    #[test]
    fn udp_rtp_reader_absorbs_5s_scan_stall_without_drops() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: Some(14_085),
            enforce_l16_pt: true,
            rate: 12_000,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 10.0,
        };
        let mut scanner = StreamScanner::new(40, 2.0, OhfdRxConfig::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let observed_sync = Arc::new((Mutex::new(0usize), Condvar::new()));
        let observed_sync_sender = Arc::clone(&observed_sync);

        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let payload = vec![0u8; 480]; // 240 s16be samples = 20 ms @ 12 kHz
            let t_start = Instant::now();
            for i in 0u32..250 {
                let seq = 1_000u16.wrapping_add(i as u16);
                let ts = 48_000u32.wrapping_add(i * 240);
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &payload);
                tx_sock.send_to(&pkt, rx_addr).expect("send rtp");
                let target = t_start + Duration::from_millis(((i + 1) as u64) * 20);
                if let Some(rem) = target.checked_duration_since(Instant::now()) {
                    thread::sleep(rem);
                }
            }
            // Wait deterministically until the consumer has observed all 250 packets (after the
            // 5 s stall finishes and drains the queue) before stopping the reader thread.
            let (lock, cv) = &*observed_sync_sender;
            let mut count = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(15);
            while *count < 250 {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(count, rem).unwrap();
                count = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let mut observed_meta: Vec<(u16, u32, usize)> = Vec::with_capacity(250);
        let mut stalled_once = false;
        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |_sc, _window_end| {
                if !stalled_once {
                    stalled_once = true;
                    thread::sleep(Duration::from_secs(5));
                }
            },
            |item| {
                let meta = item.rtp_meta.expect("RTP metadata present");
                observed_meta.push((meta.sequence_number, meta.timestamp, item.payload.len()));
                let (lock, cv) = &*observed_sync;
                let mut count = lock.lock().unwrap();
                *count += 1;
                if *count >= 250 {
                    cv.notify_all();
                }
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");

        assert!(stalled_once, "scan worker must have executed the 5 s stall");
        assert_eq!(observed_meta.len(), 250, "all 250 RTP packets must reach consumer");
        for (i, &(seq, ts, len)) in observed_meta.iter().enumerate() {
            assert_eq!(seq, 1_000u16.wrapping_add(i as u16), "packet {i} seq mismatch");
            assert_eq!(ts, 48_000u32.wrapping_add((i as u32) * 240), "packet {i} ts mismatch");
            assert_eq!(len, 480, "packet {i} payload length mismatch");
        }
        assert_eq!(stats.rx_packets, 250);
        assert_eq!(stats.ingested_packets, 250);
        assert_eq!(stats.rtp_gaps, 0);
        assert_eq!(stats.rtp_lost_packets, 0);
        assert_eq!(stats.rtp_duplicates, 0);
        assert_eq!(stats.rtp_out_of_order, 0);
        assert_eq!(stats.queue_overruns, 0);
        assert_eq!(stats.queue_dropped_packets, 0);
        assert_eq!(stats.discontinuities, 0);
        assert!(
            stats.peak_queue_packets >= 100,
            "reader thread should have buffered packets during 5 s scan stall (peak={})",
            stats.peak_queue_packets
        );
    }

    /// Issue #162 regression test #2:
    /// Deliberately exceed the bounded UDP queue capacity during a scan stall and verify
    /// that queue overrun loss counts and explicit discontinuity handling are reported.
    #[test]
    fn udp_rtp_queue_overrun_reports_discontinuity_and_loss_count() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        // 0.5 s queue @ 12 kHz s16be = 12,000 B = 25 packets (480 B each).
        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: Some(14_085),
            enforce_l16_pt: true,
            rate: 12_000,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 0.5,
        };
        let mut scanner = StreamScanner::new(40, 2.0, OhfdRxConfig::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);

        // Deterministic stall handshake: wait until consumer enters scan stall, blast 80 packets
        // into the 25-packet queue, release stall, and wait for the final seq to be observed.
        let stall_sync = Arc::new((Mutex::new((false, false)), Condvar::new()));
        let stall_sync_sender = Arc::clone(&stall_sync);
        let last_seq_sync = Arc::new((Mutex::new(None::<u16>), Condvar::new()));
        let last_seq_sender = Arc::clone(&last_seq_sync);
        let total_sent = Arc::new(Mutex::new(0u64));
        let total_sent_sender = Arc::clone(&total_sent);

        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let payload = vec![0u8; 480];
            let mut idx = 0u32;

            // Phase 1: feed packets gently until the consumer enters the first scan stall.
            loop {
                let seq = 5_000u16.wrapping_add(idx as u16);
                let ts = 10_000u32.wrapping_add(idx * 240);
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &payload);
                tx_sock.send_to(&pkt, rx_addr).expect("send rtp");
                idx += 1;
                thread::sleep(Duration::from_millis(2));
                if stall_sync_sender.0.lock().unwrap().0 {
                    break;
                }
                assert!(idx < 500, "consumer never entered scan stall");
            }

            // Phase 2: consumer is guaranteed stalled inside on_scan; push 80 packets into the
            // 25-packet bounded queue so >= 55 packets must be evicted cleanly.
            for k in 0u32..80 {
                let seq = 5_000u16.wrapping_add(idx as u16);
                let ts = 10_000u32.wrapping_add(idx * 240);
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &payload);
                tx_sock.send_to(&pkt, rx_addr).expect("send overrun rtp");
                idx += 1;
                if k % 16 == 15 {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            let final_seq = 5_000u16.wrapping_add((idx - 1) as u16);
            *total_sent_sender.lock().unwrap() = idx as u64;

            // Give the reader thread a moment to drain all 80 loopback packets into the queue,
            // then release the scan worker stall.
            thread::sleep(Duration::from_millis(120));
            {
                let mut g = stall_sync_sender.0.lock().unwrap();
                g.1 = true;
                stall_sync_sender.1.notify_all();
            }

            // Wait deterministically until the consumer observes `final_seq` (drop-oldest always
            // retains the newest packets) before setting stop.
            let (lock, cv) = &*last_seq_sender;
            let mut seen = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while *seen != Some(final_seq) {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(seen, rem).unwrap();
                seen = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let mut stalled_once = false;
        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |_sc, _window_end| {
                if !stalled_once {
                    stalled_once = true;
                    let (lock, cv) = &*stall_sync;
                    let mut g = lock.lock().unwrap();
                    g.0 = true;
                    cv.notify_all();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !g.1 {
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        let (ng, _) = cv.wait_timeout(g, rem).unwrap();
                        g = ng;
                    }
                }
            },
            |item| {
                if let Some(m) = item.rtp_meta {
                    let (lock, cv) = &*last_seq_sync;
                    let mut seen = lock.lock().unwrap();
                    *seen = Some(m.sequence_number);
                    cv.notify_all();
                }
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");
        let sent_count = *total_sent.lock().unwrap();

        assert!(stalled_once, "scan worker must have stalled to trigger overrun");
        assert_eq!(stats.rx_packets, sent_count, "reader thread must keep draining UDP socket");
        assert_eq!(stats.rtp_gaps, 0, "overrun loss must be attributed to app queue, not RTP");
        assert!(stats.queue_overruns >= 1, "expected at least one queue overrun episode");
        assert!(
            stats.queue_dropped_packets >= 50,
            "expected >= 50 dropped packets on 80-pkt burst into 25-pkt queue, got {}",
            stats.queue_dropped_packets
        );
        assert_eq!(
            stats.ingested_packets + stats.queue_dropped_packets,
            sent_count,
            "every received packet must be accounted for as ingested or queue-dropped"
        );
        assert_eq!(
            stats.queue_dropped_samples,
            stats.queue_dropped_packets * 240,
            "dropped sample count must match dropped packets"
        );
        assert!(stats.discontinuities >= 1, "discontinuity must be reported");
        assert_eq!(
            stats.zero_filled_samples, stats.queue_dropped_samples,
            "short overrun gap must be explicitly zero-filled rather than silently spliced"
        );
    }

    /// End-to-end proof: dropping 2 RTP packets (40 ms) mid-OHFD30 frame is detected via RTP
    /// sequence/timestamp tracking and zero-filled to preserve symbol timing and carrier phase,
    /// allowing `decode_ohfd_baseband` to still decode the frame cleanly.
    #[test]
    fn udp_rtp_end_to_end_decodes_ohfd30_across_short_rtp_gap() {
        use ohf_phy::{encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig};

        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 9,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 0x01,
                tag: "RTP!".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let fs = 12_000u32;
        let mod_cfg = OhfdModConfig {
            fs_hz: fs as f64,
            carrier_hz: 2_600.0,
            ..OhfdModConfig::default()
        };
        let mut audio = vec![0.0; (fs as usize) / 2];
        audio.extend(
            modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg)
                .into_iter()
                .map(|c| c.re),
        );
        audio.extend(vec![0.0; (fs as usize) / 2]);

        let mut raw_be = Vec::with_capacity(audio.len() * 2);
        for &s in &audio {
            let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            raw_be.extend_from_slice(&v.to_be_bytes());
        }

        let rx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind rx");
        let rx_addr = rx_sock.local_addr().expect("local_addr");
        let rx_addr_str = rx_addr.to_string();

        let opts = UdpRxOpts {
            addr_str: &rx_addr_str,
            mcast_iface: Ipv4Addr::LOCALHOST,
            rtp: true,
            rtp_ssrc: Some(0x1408_5000),
            enforce_l16_pt: true,
            rate: fs,
            fmt: SampleFormat::S16Be,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
        };
        let rx_cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            ..OhfdRxConfig::default()
        };
        let mut scanner = StreamScanner::new(40, 120.0, rx_cfg.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);

        // Stream ~1,426 packets of 480 B (240 samples) gently over loopback, omitting 2 mid-frame
        // packets, and wait deterministically for all remaining packets to reach the consumer.
        let total_chunks = raw_be.chunks(480).len();
        let expected_rx = total_chunks - 2;
        let drop_start = total_chunks / 2;
        let observed_sync = Arc::new((Mutex::new(0usize), Condvar::new()));
        let observed_sync_sender = Arc::clone(&observed_sync);

        let sender = thread::spawn(move || {
            let tx_sock = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let mut ts = 0u32;
            for (idx, chunk) in raw_be.chunks(480).enumerate() {
                let n_samples = (chunk.len() / 2) as u32;
                let seq = idx as u16;
                if idx != drop_start && idx != drop_start + 1 {
                    let pkt = build_rtp_l16_packet(122, seq, ts, 0x1408_5000, chunk);
                    tx_sock.send_to(&pkt, rx_addr).expect("send rtp");
                }
                ts = ts.wrapping_add(n_samples);
                if idx % 16 == 15 {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            let (lock, cv) = &*observed_sync_sender;
            let mut count = lock.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            while *count < expected_rx {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (g, _) = cv.wait_timeout(count, rem).unwrap();
                count = g;
            }
            stop_sender.store(true, Ordering::Release);
        });

        let mut decoded_calls: Vec<String> = Vec::new();
        let stats = run_udp_socket_pipeline(
            rx_sock,
            &opts,
            &mut scanner,
            &stop,
            |sc, _window_end| {
                let buf: Vec<Complex64> = sc.ring.iter().copied().collect();
                if buf.len() >= OhfdTier::Ohfd30.frame_samples_800hz() {
                    for res in decode_ohfd_baseband(&buf, &rx_cfg) {
                        decoded_calls.push(res.frame.full_callsign());
                    }
                }
            },
            |_| {
                let (lock, cv) = &*observed_sync;
                let mut count = lock.lock().unwrap();
                *count += 1;
                if *count >= expected_rx {
                    cv.notify_all();
                }
            },
        )
        .expect("pipeline ok");

        sender.join().expect("sender join");

        assert_eq!(stats.rtp_gaps, 1, "expected exactly 1 RTP gap");
        assert_eq!(stats.rtp_lost_packets, 2, "expected 2 lost RTP packets");
        assert_eq!(stats.rtp_lost_samples, 480, "expected 480 lost samples (40 ms @ 12 kHz)");
        assert_eq!(stats.discontinuities, 1);
        assert_eq!(stats.zero_filled_samples, 480);
        assert_eq!(stats.queue_overruns, 0);
        assert!(
            decoded_calls.iter().any(|c| c == "NT7S-9"),
            "OHFD30 must decode cleanly across 40 ms zero-filled RTP gap; got {:?}",
            decoded_calls
        );
    }

    fn send_ka9q_statuses_until_dials_ready(
        tx: &UdpSocket,
        status_addr: SocketAddr,
        packets: &[&[u8]],
        live_dials_hz: &Arc<Mutex<Vec<u64>>>,
        expected_dials: &[u64],
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            for pkt in packets {
                tx.send_to(pkt, status_addr).unwrap();
            }
            {
                let g = live_dials_hz.lock().unwrap();
                if expected_dials.iter().all(|d| g.contains(d)) {
                    // Send one extra copy of every status packet so any non-dial (e.g. stereo)
                    // status packet in `packets` is also guaranteed to be observed.
                    for pkt in packets {
                        tx.send_to(pkt, status_addr).unwrap();
                    }
                    thread::sleep(Duration::from_millis(20));
                    return;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ka9q status_map dials {:?}",
                expected_dials
            );
            thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn ka9q_multi_ssrc_auto_discovers_metadata_and_decodes_both_bands() {
        use crate::ka9q::encode_test_status_packet;
        use ohf_phy::{encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig};

        let data_sock = UdpSocket::bind("127.0.0.1:0").expect("bind data");
        let status_sock = UdpSocket::bind("127.0.0.1:0").expect("bind status");
        let data_addr = data_sock.local_addr().unwrap();
        let status_addr = status_sock.local_addr().unwrap();

        let make_12k_s16le = |call: &str| -> Vec<u8> {
            let frame = OhfdFrame {
                callsign: call.to_owned(),
                ssid: 0,
                grid: Some("CN85kc".to_owned()),
                power_dbm: Some(10),
                seq: 1,
                payload: OhfdPayload::ShortText {
                    category: 3,
                    text: "KA9Q".to_owned(),
                },
            };
            let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
            let mod_cfg = OhfdModConfig {
                fs_hz: 12_000.0,
                carrier_hz: OHFD_DEFAULT_CENTER_HZ,
                ..OhfdModConfig::default()
            };
            let mut out = Vec::new();
            out.extend(std::iter::repeat_n(0u8, 6_000 * 2));
            for c in modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg) {
                let s = (c.re.clamp(-1.0, 1.0) * 16_000.0) as i16;
                out.extend_from_slice(&s.to_le_bytes());
            }
            out.extend(std::iter::repeat_n(0u8, 6_000 * 2));
            out
        };

        let pcm40 = make_12k_s16le("K7FORTY");
        let pcm20 = make_12k_s16le("K7TWENTY");

        let log_dir = std::env::temp_dir().join(format!(
            "ohfd_ka9q_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::create_dir_all(&log_dir);

        let live_dials_hz = Arc::new(Mutex::new(Vec::<u64>::new()));
        let live_dials_sender = Arc::clone(&live_dials_hz);
        let live_dials_check = Arc::clone(&live_dials_hz);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);

        let rx_cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            enable_qrm_mitigation: false,
            ..OhfdRxConfig::default()
        };
        let opts = Ka9qRxOpts {
            group: "127.0.0.1",
            status_port: status_addr.port(),
            mcast_iface: Ipv4Addr::LOCALHOST,
            pinned_ssrc: None,
            ring_sec: 40,
            scan_interval: 60.0,
            rx_cfg,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
            public_directory: true,
            live_dials_hz,
            idle_ssrc_timeout: KA9Q_DEFAULT_IDLE_SSRC_TIMEOUT,
            max_workers: KA9Q_DEFAULT_MAX_WORKERS,
        };

        let sender = thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            // 1. Send radiod TLV status packets for 40m (SSRC 7044) & 20m (SSRC 14085), s16le (1)
            let st40 = encode_test_status_packet(7_044, 7_044_000.0, 12_000, 1, 1, 0, Some("usb"));
            let st20 =
                encode_test_status_packet(14_085, 14_085_000.0, 12_000, 1, 1, 0, Some("usb"));
            send_ka9q_statuses_until_dials_ready(
                &tx,
                status_addr,
                &[&st40, &st20],
                &live_dials_sender,
                &[7_044_000, 14_085_000],
            );

            // 2. Interleave 20 ms (240 samples = 480 B) RTP packets for both SSRCs on the same socket
            let chunk_bytes = 480usize;
            let n_chunks = pcm40.len().max(pcm20.len()).div_ceil(chunk_bytes);
            for i in 0..n_chunks {
                let seq = 100u16.wrapping_add(i as u16);
                let ts = (i as u32) * 240;
                if i * chunk_bytes < pcm40.len() {
                    let end = ((i + 1) * chunk_bytes).min(pcm40.len());
                    let pkt = build_rtp_l16_packet(122, seq, ts, 7_044, &pcm40[i * chunk_bytes..end]);
                    tx.send_to(&pkt, data_addr).unwrap();
                }
                if i * chunk_bytes < pcm20.len() {
                    let end = ((i + 1) * chunk_bytes).min(pcm20.len());
                    let pkt =
                        build_rtp_l16_packet(122, seq, ts, 14_085, &pcm20[i * chunk_bytes..end]);
                    tx.send_to(&pkt, data_addr).unwrap();
                }
                if i % 32 == 31 {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            thread::sleep(Duration::from_millis(150));
            stop_sender.store(true, Ordering::Release);
        });

        let mut out = OutputPipeline {
            dial_hz: None,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            rx_call: "VK5ARG".to_owned(),
            rx_grid: "PF95ht".to_owned(),
            pretty: false,
            quiet: true,
            log_dir: Some(log_dir.clone()),
            psk: None,
            igate: None,
            directory: None,
            dedup: DedupCache::new(),
            total_decodes: 0,
        };

        run_ka9q_sockets_pipeline(data_sock, status_sock, &opts, &mut out, &stop)
            .expect("ka9q pipeline ok");
        sender.join().expect("sender join");

        assert_eq!(*live_dials_check.lock().unwrap(), vec![7_044_000, 14_085_000]);
        assert_eq!(out.total_decodes, 2, "expected both 40m and 20m SSRCs to decode");

        // Verify exact auto-discovered RF frequencies in the JSONL output
        let mut logged_text = String::new();
        for entry in fs::read_dir(&log_dir).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().is_some_and(|e| e == "jsonl") {
                logged_text.push_str(&fs::read_to_string(p).unwrap());
            }
        }
        let _ = fs::remove_dir_all(&log_dir);
        let records: Vec<Value> = logged_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let f40 = records
            .iter()
            .find(|r| r["full_callsign"] == "K7FORTY")
            .expect("K7FORTY logged");
        let f20 = records
            .iter()
            .find(|r| r["full_callsign"] == "K7TWENTY")
            .expect("K7TWENTY logged");
        assert!((f40["rf_freq_hz"].as_f64().unwrap() - 7_046_600.0).abs() < 25.0);
        assert!((f20["rf_freq_hz"].as_f64().unwrap() - 14_087_600.0).abs() < 25.0);
    }

    #[test]
    fn ka9q_single_dropped_rtp_packet_zero_fills_exact_sample_count() {
        use crate::ka9q::encode_test_status_packet;
        use ohf_phy::{encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig};

        let data_sock = UdpSocket::bind("127.0.0.1:0").expect("bind data");
        let status_sock = UdpSocket::bind("127.0.0.1:0").expect("bind status");
        let data_addr = data_sock.local_addr().unwrap();
        let status_addr = status_sock.local_addr().unwrap();

        let frame = OhfdFrame {
            callsign: "K7GAP1".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            payload: OhfdPayload::ShortText {
                category: 3,
                text: "GAP1".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let mod_cfg = OhfdModConfig {
            fs_hz: 12_000.0,
            carrier_hz: OHFD_DEFAULT_CENTER_HZ,
            ..OhfdModConfig::default()
        };
        let mut pcm = Vec::new();
        pcm.extend(std::iter::repeat_n(0u8, 6_000 * 2));
        for c in modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg) {
            let s = (c.re.clamp(-1.0, 1.0) * 16_000.0) as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        pcm.extend(std::iter::repeat_n(0u8, 6_000 * 2));

        let live_dials_hz = Arc::new(Mutex::new(Vec::<u64>::new()));
        let live_dials_sender = Arc::clone(&live_dials_hz);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let opts = Ka9qRxOpts {
            group: "127.0.0.1",
            status_port: status_addr.port(),
            mcast_iface: Ipv4Addr::LOCALHOST,
            pinned_ssrc: None,
            ring_sec: 40,
            scan_interval: 60.0,
            rx_cfg: OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                enable_qrm_mitigation: false,
                ..OhfdRxConfig::default()
            },
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
            public_directory: true,
            live_dials_hz,
            idle_ssrc_timeout: KA9Q_DEFAULT_IDLE_SSRC_TIMEOUT,
            max_workers: KA9Q_DEFAULT_MAX_WORKERS,
        };

        let sender = thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let st = encode_test_status_packet(14_085, 14_085_000.0, 12_000, 1, 1, 0, Some("usb"));
            send_ka9q_statuses_until_dials_ready(
                &tx,
                status_addr,
                &[&st],
                &live_dials_sender,
                &[14_085_000],
            );

            let chunk_bytes = 480usize; // 240 samples (20 ms @ 12 kHz)
            let n_chunks = pcm.len().div_ceil(chunk_bytes);
            for i in 0..n_chunks {
                // Drop exactly one lead-in packet (i == 5, 240 samples)
                if i == 5 {
                    continue;
                }
                let seq = 100u16.wrapping_add(i as u16);
                let ts = (i as u32) * 240;
                let end = ((i + 1) * chunk_bytes).min(pcm.len());
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &pcm[i * chunk_bytes..end]);
                tx.send_to(&pkt, data_addr).unwrap();
                if i % 32 == 31 {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            thread::sleep(Duration::from_millis(180));
            stop_sender.store(true, Ordering::Release);
        });

        let mut out = OutputPipeline {
            dial_hz: None,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            rx_call: "VK5ARG".to_owned(),
            rx_grid: "PF95ht".to_owned(),
            pretty: false,
            quiet: true,
            log_dir: None,
            psk: None,
            igate: None,
            directory: None,
            dedup: DedupCache::new(),
            total_decodes: 0,
        };

        let stats = run_ka9q_sockets_pipeline(data_sock, status_sock, &opts, &mut out, &stop)
            .expect("ka9q pipeline ok");
        sender.join().expect("sender join");

        assert_eq!(stats.rtp_gaps, 1, "expected exactly 1 RTP gap event");
        assert_eq!(stats.rtp_lost_packets, 1, "expected 1 lost RTP packet");
        assert_eq!(
            stats.zero_filled_samples, 240,
            "single dropped 240-sample packet must zero-fill exactly 240 samples"
        );
        assert_eq!(out.total_decodes, 1, "burst should still decode cleanly");
    }

    #[test]
    fn ka9q_reorders_swapped_rtp_packets_without_gap() {
        use crate::ka9q::encode_test_status_packet;
        use ohf_phy::{encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig};

        let data_sock = UdpSocket::bind("127.0.0.1:0").expect("bind data");
        let status_sock = UdpSocket::bind("127.0.0.1:0").expect("bind status");
        let data_addr = data_sock.local_addr().unwrap();
        let status_addr = status_sock.local_addr().unwrap();

        let frame = OhfdFrame {
            callsign: "K7SWAP".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 2,
            payload: OhfdPayload::ShortText {
                category: 3,
                text: "SWAP".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let mod_cfg = OhfdModConfig {
            fs_hz: 12_000.0,
            carrier_hz: OHFD_DEFAULT_CENTER_HZ,
            ..OhfdModConfig::default()
        };
        let mut pcm = Vec::new();
        pcm.extend(std::iter::repeat_n(0u8, 6_000 * 2));
        for c in modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg) {
            let s = (c.re.clamp(-1.0, 1.0) * 16_000.0) as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
        }
        pcm.extend(std::iter::repeat_n(0u8, 6_000 * 2));

        let live_dials_hz = Arc::new(Mutex::new(Vec::<u64>::new()));
        let live_dials_sender = Arc::clone(&live_dials_hz);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);
        let opts = Ka9qRxOpts {
            group: "127.0.0.1",
            status_port: status_addr.port(),
            mcast_iface: Ipv4Addr::LOCALHOST,
            pinned_ssrc: None,
            ring_sec: 40,
            scan_interval: 60.0,
            rx_cfg: OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                enable_qrm_mitigation: false,
                ..OhfdRxConfig::default()
            },
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
            public_directory: true,
            live_dials_hz,
            idle_ssrc_timeout: KA9Q_DEFAULT_IDLE_SSRC_TIMEOUT,
            max_workers: KA9Q_DEFAULT_MAX_WORKERS,
        };

        let sender = thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let st = encode_test_status_packet(14_085, 14_085_000.0, 12_000, 1, 1, 0, Some("usb"));
            send_ka9q_statuses_until_dials_ready(
                &tx,
                status_addr,
                &[&st],
                &live_dials_sender,
                &[14_085_000],
            );

            let chunk_bytes = 480usize;
            let n_chunks = pcm.len().div_ceil(chunk_bytes);
            let mut order: Vec<usize> = (0..n_chunks).collect();
            // Swap packets 5 and 6, and packets 200 and 202 (mid-burst)
            order.swap(5, 6);
            order.swap(200, 202);
            for (sent_idx, i) in order.into_iter().enumerate() {
                let seq = 100u16.wrapping_add(i as u16);
                let ts = (i as u32) * 240;
                let end = ((i + 1) * chunk_bytes).min(pcm.len());
                let pkt = build_rtp_l16_packet(122, seq, ts, 14_085, &pcm[i * chunk_bytes..end]);
                tx.send_to(&pkt, data_addr).unwrap();
                if sent_idx % 32 == 31 {
                    thread::sleep(Duration::from_millis(2));
                }
            }
            thread::sleep(Duration::from_millis(180));
            stop_sender.store(true, Ordering::Release);
        });

        let mut out = OutputPipeline {
            dial_hz: None,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            rx_call: "VK5ARG".to_owned(),
            rx_grid: "PF95ht".to_owned(),
            pretty: false,
            quiet: true,
            log_dir: None,
            psk: None,
            igate: None,
            directory: None,
            dedup: DedupCache::new(),
            total_decodes: 0,
        };

        let stats = run_ka9q_sockets_pipeline(data_sock, status_sock, &opts, &mut out, &stop)
            .expect("ka9q pipeline ok");
        sender.join().expect("sender join");

        assert_eq!(stats.rtp_gaps, 0, "swapped packets must not trigger a gap");
        assert_eq!(
            stats.zero_filled_samples, 0,
            "swapped packets must not inject silence"
        );
        assert_eq!(
            stats.rtp_out_of_order, 0,
            "swapped packets inside reorder window must not be dropped as stale"
        );
        assert_eq!(out.total_decodes, 1, "burst should decode cleanly");
    }

    #[test]
    fn ka9q_expires_idle_ssrcs_and_caps_max_workers() {
        use crate::ka9q::encode_test_status_packet;

        let data_sock = UdpSocket::bind("127.0.0.1:0").expect("bind data");
        let status_sock = UdpSocket::bind("127.0.0.1:0").expect("bind status");
        let data_addr = data_sock.local_addr().unwrap();
        let status_addr = status_sock.local_addr().unwrap();

        let live_dials_hz = Arc::new(Mutex::new(Vec::<u64>::new()));
        let live_dials_sender = Arc::clone(&live_dials_hz);
        let live_dials_check = Arc::clone(&live_dials_hz);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);

        let opts = Ka9qRxOpts {
            group: "127.0.0.1",
            status_port: status_addr.port(),
            mcast_iface: Ipv4Addr::LOCALHOST,
            pinned_ssrc: None,
            ring_sec: 40,
            scan_interval: 60.0,
            rx_cfg: OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                enable_qrm_mitigation: false,
                ..OhfdRxConfig::default()
            },
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
            public_directory: true,
            live_dials_hz,
            idle_ssrc_timeout: Duration::from_millis(600),
            max_workers: 1,
        };

        let sender = thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            let st40 = encode_test_status_packet(7_044, 7_044_000.0, 12_000, 1, 1, 0, Some("usb"));
            let st20 =
                encode_test_status_packet(14_085, 14_085_000.0, 12_000, 1, 1, 0, Some("usb"));
            send_ka9q_statuses_until_dials_ready(
                &tx,
                status_addr,
                &[&st40, &st20],
                &live_dials_sender,
                &[7_044_000, 14_085_000],
            );

            // Send RTP on SSRC 7044 (occupies the single worker slot) and SSRC 14085 (must be capped)
            let silence = vec![0u8; 480];
            let p40 = build_rtp_l16_packet(122, 1, 0, 7_044, &silence);
            let p20 = build_rtp_l16_packet(122, 1, 0, 14_085, &silence);
            tx.send_to(&p40, data_addr).unwrap();
            thread::sleep(Duration::from_millis(30));
            tx.send_to(&p20, data_addr).unwrap();

            // Wait until idle_ssrc_timeout expires both worker and status entries (up to 5 s under CI load)
            let deadline = Instant::now() + Duration::from_secs(5);
            while !live_dials_sender.lock().unwrap().is_empty() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(25));
            }
            stop_sender.store(true, Ordering::Release);
        });

        let mut out = OutputPipeline {
            dial_hz: None,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            rx_call: "VK5ARG".to_owned(),
            rx_grid: "PF95ht".to_owned(),
            pretty: false,
            quiet: true,
            log_dir: None,
            psk: None,
            igate: None,
            directory: None,
            dedup: DedupCache::new(),
            total_decodes: 0,
        };

        let stats = run_ka9q_sockets_pipeline(data_sock, status_sock, &opts, &mut out, &stop)
            .expect("ka9q pipeline ok");
        sender.join().expect("sender join");

        assert!(
            stats.capped_ssrcs >= 1,
            "second SSRC must be refused when max_workers=1"
        );
        assert!(
            stats.expired_workers >= 1,
            "idle worker must expire after idle_ssrc_timeout"
        );
        assert!(
            stats.expired_statuses >= 2,
            "idle status entries must expire after idle_ssrc_timeout"
        );
        assert!(
            live_dials_check.lock().unwrap().is_empty(),
            "expired SSRCs must be removed from live directory dials"
        );
    }

    #[test]
    fn cli_rejects_dial_rate_and_format_with_ka9q() {
        let ok_cli = Cli::try_parse_from(["ohfd-decode", "--ka9q", "127.0.0.1"]).unwrap();
        assert!(validate_cli_input_flags(&ok_cli).is_ok());

        for bad_args in [
            vec!["ohfd-decode", "--ka9q", "127.0.0.1", "--dial", "14.085M"],
            vec!["ohfd-decode", "--ka9q", "127.0.0.1", "--rate", "48000"],
            vec!["ohfd-decode", "--ka9q", "127.0.0.1", "--format", "s16be"],
            vec![
                "ohfd-decode",
                "--ka9q",
                "127.0.0.1",
                "--dial",
                "14.085M",
                "--rate",
                "12000",
                "--format",
                "s16le",
            ],
        ] {
            let cli = Cli::try_parse_from(bad_args.clone()).unwrap();
            let err = validate_cli_input_flags(&cli).expect_err(&format!(
                "expected {:?} to be rejected in --ka9q mode",
                bad_args
            ));
            assert!(
                err.contains("--ka9q"),
                "error should mention --ka9q, got: {err}"
            );
        }
    }

    #[test]
    fn ka9q_housekeeping_runs_while_ignored_stereo_rtp_keeps_queue_busy() {
        use crate::ka9q::encode_test_status_packet;

        let data_sock = UdpSocket::bind("127.0.0.1:0").expect("bind data");
        let status_sock = UdpSocket::bind("127.0.0.1:0").expect("bind status");
        let data_addr = data_sock.local_addr().unwrap();
        let status_addr = status_sock.local_addr().unwrap();

        let live_dials_hz = Arc::new(Mutex::new(Vec::<u64>::new()));
        let live_dials_sender = Arc::clone(&live_dials_hz);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_sender = Arc::clone(&stop);

        let opts = Ka9qRxOpts {
            group: "127.0.0.1",
            status_port: status_addr.port(),
            mcast_iface: Ipv4Addr::LOCALHOST,
            pinned_ssrc: None,
            ring_sec: 40,
            scan_interval: 60.0,
            rx_cfg: OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                enable_qrm_mitigation: false,
                ..OhfdRxConfig::default()
            },
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            pretty: false,
            rcvbuf_bytes: DEFAULT_UDP_RCVBUF_BYTES,
            queue_sec: 30.0,
            public_directory: true,
            live_dials_hz,
            idle_ssrc_timeout: Duration::from_secs(30),
            max_workers: KA9Q_DEFAULT_MAX_WORKERS,
        };

        let sender = thread::spawn(move || {
            let tx = UdpSocket::bind("127.0.0.1:0").expect("bind tx");
            // Mono valid channel (14085) + ignored stereo channel (9999)
            let st_mono =
                encode_test_status_packet(14_085, 14_085_000.0, 12_000, 1, 1, 0, Some("usb"));
            let st_stereo =
                encode_test_status_packet(9_999, 14_085_000.0, 12_000, 2, 1, 0, Some("iq"));
            send_ka9q_statuses_until_dials_ready(
                &tx,
                status_addr,
                &[&st_mono, &st_stereo],
                &live_dials_sender,
                &[14_085_000],
            );

            let silence = vec![0u8; 480]; // 240 samples @ 12 kHz s16le
            // Send mono seq 1 (ts=0) and seq 3 (ts=480), holding seq 3 waiting for missing seq 2.
            tx.send_to(&build_rtp_l16_packet(122, 1, 0, 14_085, &silence), data_addr)
                .unwrap();
            tx.send_to(
                &build_rtp_l16_packet(122, 3, 480, 14_085, &silence),
                data_addr,
            )
            .unwrap();

            // Keep the queue continuously busy with ignored stereo RTP every 10 ms for >= 250 ms
            // (well past the 100 ms RTP_REORDER_HOLD_TIMEOUT).
            let flood_start = Instant::now();
            let mut i = 0u16;
            while flood_start.elapsed() < Duration::from_millis(250) {
                let p = build_rtp_l16_packet(122, i, (i as u32) * 240, 9_999, &silence);
                tx.send_to(&p, data_addr).unwrap();
                i = i.wrapping_add(1);
                thread::sleep(Duration::from_millis(10));
            }

            // Now send late seq 2 (ts=240): seq 3 must have ALREADY expired & zero-filled the gap,
            // so late seq 2 must be rejected as out-of-order rather than retroactively filling seq 2.
            tx.send_to(
                &build_rtp_l16_packet(122, 2, 240, 14_085, &silence),
                data_addr,
            )
            .unwrap();
            thread::sleep(Duration::from_millis(200));
            stop_sender.store(true, Ordering::Release);
        });

        let mut out = OutputPipeline {
            dial_hz: None,
            center_hz: OHFD_DEFAULT_CENTER_HZ,
            rx_call: "VK5ARG".to_owned(),
            rx_grid: "PF95ht".to_owned(),
            pretty: false,
            quiet: true,
            log_dir: None,
            psk: None,
            igate: None,
            directory: None,
            dedup: DedupCache::new(),
            total_decodes: 0,
        };

        let stats = run_ka9q_sockets_pipeline(data_sock, status_sock, &opts, &mut out, &stop)
            .expect("ka9q pipeline ok");
        sender.join().expect("sender join");

        assert_eq!(
            stats.rtp_gaps, 1,
            "reorder hold must expire even while ignored stereo RTP keeps queue busy"
        );
        assert_eq!(stats.zero_filled_samples, 240);
        assert_eq!(
            stats.rtp_out_of_order, 1,
            "late seq 2 arriving after reorder hold expired must be dropped as out-of-order"
        );
    }

    #[test]
    fn ka9q_status_map_evicts_oldest_idle_entry_when_full() {
        let mut map = HashMap::new();
        let t0 = Instant::now();
        let idle_timeout = Duration::from_secs(60);
        let mk = |ssrc: u32, freq: f64| Ka9qChannelStatus {
            ssrc,
            radio_freq_hz: Some(freq),
            samprate: Some(12_000),
            channels: Some(1),
            encoding_raw: Some(1),
            demod_type: Some(0),
            rtp_pt: Some(122),
            low_edge_hz: None,
            high_edge_hz: None,
            preset: Some("usb".to_owned()),
        };

        assert!(insert_ka9q_status_capped(&mut map, mk(1, 7_044_000.0), t0, 2, idle_timeout).is_ok());
        assert!(
            insert_ka9q_status_capped(
                &mut map,
                mk(2, 10_145_000.0),
                t0 + Duration::from_secs(10),
                2,
                idle_timeout
            )
            .is_ok()
        );
        // Full with 2 active entries: 3rd new SSRC must be rejected before idle_timeout elapses
        assert!(
            insert_ka9q_status_capped(
                &mut map,
                mk(3, 14_085_000.0),
                t0 + Duration::from_secs(20),
                2,
                idle_timeout
            )
            .is_err()
        );
        // Existing SSRC updates still succeed while full
        assert!(
            insert_ka9q_status_capped(
                &mut map,
                mk(2, 10_145_000.0),
                t0 + Duration::from_secs(25),
                2,
                idle_timeout
            )
            .is_ok()
        );
        // Past idle_timeout for SSRC 1, mark SSRC 1 as having an active worker: it must NOT be
        // evicted while active even if its status packets paused past idle_timeout.
        map.get_mut(&1).unwrap().has_active_worker = true;
        assert!(
            insert_ka9q_status_capped(
                &mut map,
                mk(3, 14_085_000.0),
                t0 + Duration::from_secs(65),
                2,
                idle_timeout,
            )
            .is_err(),
            "status entry backed by a live worker must not be evicted"
        );
        // Once SSRC 1's worker expires (has_active_worker = false), admitting SSRC 3 evicts SSRC 1 and keeps SSRC 2
        map.get_mut(&1).unwrap().has_active_worker = false;
        let (is_new, merged) = insert_ka9q_status_capped(
            &mut map,
            mk(3, 14_085_000.0),
            t0 + Duration::from_secs(65),
            2,
            idle_timeout,
        )
        .expect("oldest idle status entry without live worker should be evicted to admit new SSRC");
        assert!(is_new);
        assert_eq!(merged.ssrc, 3);
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
        assert!(map.contains_key(&3));
    }
}
