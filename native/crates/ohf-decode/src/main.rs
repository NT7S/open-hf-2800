//! `ohfd-decode` — Standalone headless OHFD30 / OHFD60 / OHFD120 weak-signal decoder CLI.
//!
//! Designed for SDR skimmers and automated monitors (KiwiSDR `kiwirecorder.py`, OpenWebRX+,
//! KA9Q-radio `radiod`, `rtl_fm`, `wsprdaemon`, GQRX/SDR++ UDP, or offline WAV files).
//! Zero soundcard, GUI, ALSA, or serial-port dependencies.

mod audio;
mod pskreporter;

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Parser, ValueEnum};
use num_complex::Complex64;
use ohf_igate::{DirectoryConfig, IgateConfig, OhfIgate, OhfdDecodeEvent, OhfdDirectoryClient, PskForwardFn};
use ohf_phy::{
    decode_ohfd_baseband, pack_ohfd_frame, OhfdDecodeResult, OhfdDecoderStage, OhfdPayload,
    OhfdRxConfig, OhfdTier, OHFD_BASEBAND_FS_HZ, OHFD_DEFAULT_CENTER_HZ,
};
use ohf_proto::pskreporter::{extract_base_call, is_valid_callsign};
use serde_json::{json, Value};

use crate::audio::{
    is_l16_rtp_payload_type, parse_rtp_packet, read_wav_file, validate_cf32_rate,
    validate_real_rate, BasebandFrontend, SampleByteAccumulator, SampleFormat,
};
use crate::pskreporter::{PskConfig, PskReporterClient};

const DEDUP_TTL_SEC: f64 = 180.0;
const DEDUP_FREQ_TOL_HZ: f64 = 3.0;
/// Covers one SondeHub `curl` timeout (15 s) + one APRS-IS connect timeout (10 s) + margin.
const IGATE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Idle duration after which auto-locked RTP SSRC unlocks to follow a `radiod` restart.
const RTP_SSRC_IDLE_UNLOCK: Duration = Duration::from_secs(5);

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

    /// Listen for raw PCM (or RTP with --rtp) on a UDP unicast or IPv4 multicast address (e.g. 0.0.0.0:7355 or 239.1.2.3:5004).
    #[arg(long = "udp", value_name = "HOST:PORT")]
    udp: Option<String>,

    /// Local IPv4 interface address for joining a multicast --udp group (default: 0.0.0.0).
    #[arg(long = "multicast-iface", default_value = "0.0.0.0")]
    multicast_iface: Ipv4Addr,

    /// Strip RFC 3550 RTP headers on --udp packets (for KA9Q-radio `radiod`; defaults format to s16be L16).
    #[arg(long = "rtp")]
    rtp: bool,

    /// Optional RTP SSRC filter (decimal or 0x hex) when --rtp is set; if omitted, locks to first audio SSRC seen.
    #[arg(long = "rtp-ssrc", value_name = "SSRC")]
    rtp_ssrc: Option<String>,

    /// Input sample rate in Hz for stdin/UDP streams (8000..=384000, default 12000; or 800 for --format cf32).
    #[arg(long = "rate", default_value_t = 12_000)]
    rate: u32,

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

    /// Opt-in: upload OHFD Schema 1 balloon telemetry to SondeHub Amateur (requires --rx-call).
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
            grid8_suffix,
            altitude_m,
            temp_c,
            voltage_mv,
            speed_kt,
            gps_live,
            status_bits,
        } => (
            1,
            json!({
                "kind": "balloon",
                "grid8_suffix": grid8_suffix,
                "altitude_m": altitude_m,
                "temp_c": temp_c,
                "voltage_mv": voltage_mv,
                "speed_kt": speed_kt,
                "gps_live": gps_live,
                "status_bits": status_bits,
            }),
        ),
        OhfdPayload::Weather {
            voltage_dv,
            temp_c,
            pressure_hpa,
            humidity_pct,
            wind_kt,
            alarm_flags,
        } => (
            2,
            json!({
                "kind": "weather",
                "voltage_v": voltage_dv.map(|d| (d as f64) / 10.0),
                "temp_c": temp_c,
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
        OhfdPayload::ExtendedCall {
            call_suffix,
            caps,
            aux14,
        } => (
            5,
            json!({
                "kind": "extended_call",
                "call_suffix": call_suffix,
                "caps": caps,
                "aux14": aux14,
            }),
        ),
        OhfdPayload::PrecisionPos {
            lat_sub7,
            lon_sub7,
            course_deg6,
            speed_kt,
            voltage_mv,
            temp_c,
        } => (
            6,
            json!({
                "kind": "precision_pos",
                "lat_sub7": lat_sub7,
                "lon_sub7": lon_sub7,
                "course_deg6": course_deg6,
                "speed_kt": speed_kt,
                "voltage_mv": voltage_mv,
                "temp_c": temp_c,
            }),
        ),
        OhfdPayload::Raw { bits38 } => (
            7,
            json!({ "kind": "raw", "bits38_hex": format!("0x{bits38:010X}") }),
        ),
    }
}

struct DedupCache {
    seen: Vec<(String, u8, OhfdTier, f64, Instant)>,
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
    ) -> bool {
        let ttl = Duration::from_secs_f64(DEDUP_TTL_SEC);
        self.seen.retain(|entry| now.duration_since(entry.4) <= ttl);
        if self.seen.iter().any(|e| {
            e.0 == full_call
                && e.1 == seq
                && e.2 == tier
                && (e.3 - carrier_hz).abs() <= DEDUP_FREQ_TOL_HZ
        }) {
            return false;
        }
        self.seen
            .push((full_call.to_owned(), seq, tier, carrier_hz, now));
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
    ) {
        let carrier_hz = self.center_hz + res.carrier_offset_hz;
        let full_call = res.frame.full_callsign();
        if deduplicate
            && !self.dedup.is_new(
                &full_call,
                res.frame.seq,
                res.tier,
                carrier_hz,
                Instant::now(),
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
    ring: VecDeque<Complex64>,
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
            ring: VecDeque::with_capacity(ring_cap + 2048),
            ring_cap,
            scan_every_samples,
            since_scan: 0,
            rx_cfg,
        }
    }

    fn push_and_maybe_scan(&mut self, bb: &[Complex64], out: &mut OutputPipeline) {
        for &s in bb {
            if self.ring.len() >= self.ring_cap {
                self.ring.pop_front();
            }
            self.ring.push_back(s);
        }
        self.since_scan += bb.len();
        if self.since_scan >= self.scan_every_samples {
            self.since_scan = 0;
            self.run_scan(out);
        }
    }

    fn run_scan(&self, out: &mut OutputPipeline) {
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
        let window_end = SystemTime::now();
        let results = decode_ohfd_baseband(&buf, &scan_cfg);
        for res in &results {
            out.emit(res, Some(window_end), window_sec, true);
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
        out.emit(res, None, window_sec, false);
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

    /// Returns `(accepted, switched_to_new_ssrc)`.
    fn accept(&mut self, payload_type: u8, ssrc: u32, now: Instant) -> (bool, bool) {
        if self.enforce_l16_pt && !is_l16_rtp_payload_type(payload_type) {
            return (false, false);
        }
        if let Some(want) = self.pinned_ssrc {
            return (ssrc == want, false);
        }
        if let Some(cur) = self.locked_ssrc {
            if ssrc == cur {
                self.last_pkt = Some(now);
                return (true, false);
            }
            if self
                .last_pkt
                .is_some_and(|t| now.duration_since(t) < RTP_SSRC_IDLE_UNLOCK)
            {
                return (false, false);
            }
        }
        self.locked_ssrc = Some(ssrc);
        self.last_pkt = Some(now);
        (true, true)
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
    let sock_addr: SocketAddr = opts
        .addr_str
        .parse()
        .map_err(|_| format!("invalid --udp address '{}' (expected host:port)", opts.addr_str))?;
    let socket = match sock_addr {
        SocketAddr::V4(v4) if v4.ip().is_multicast() => bind_multicast_v4(v4, opts.mcast_iface)?,
        other => UdpSocket::bind(other).map_err(|e| format!("UDP bind {other}: {e}"))?,
    };
    socket
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| format!("set UDP read timeout: {e}"))?;

    let mut acc = SampleByteAccumulator::new(opts.rate, out.center_hz, opts.fmt);
    let mut pkt_buf = vec![0u8; 65_536];
    let mut rtp_lock = RtpStreamLock::new(opts.rtp_ssrc, opts.enforce_l16_pt);

    while !stop.load(Ordering::Relaxed) {
        match socket.recv(&mut pkt_buf) {
            Ok(n) => {
                let payload = if opts.rtp {
                    let Some(rtp) = parse_rtp_packet(&pkt_buf[..n]) else {
                        continue;
                    };
                    let (ok, locked_new) = rtp_lock.accept(rtp.payload_type, rtp.ssrc, Instant::now());
                    if !ok {
                        continue;
                    }
                    if locked_new && out.pretty {
                        eprintln!(
                            "[ohfd-decode] locked onto RTP SSRC 0x{:08x} (PT={})",
                            rtp.ssrc, rtp.payload_type
                        );
                    }
                    rtp.payload
                } else {
                    &pkt_buf[..n]
                };
                if payload.is_empty() {
                    continue;
                }
                let bb = acc.push_bytes(payload);
                if !bb.is_empty() {
                    scanner.push_and_maybe_scan(&bb, out);
                }
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock
                    || e.kind() == io::ErrorKind::TimedOut
                    || e.kind() == io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(e) => return Err(format!("UDP recv error: {e}")),
        }
    }

    let tail = acc.flush();
    if !tail.is_empty() {
        scanner.push_and_maybe_scan(&tail, out);
    }
    scanner.run_scan(out);
    Ok(())
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let wav_path = cli.wav.or(cli.positional_wav);
    if wav_path.is_some() && cli.udp.is_some() {
        return Err("specify either --wav or --udp, not both".to_owned());
    }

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

    let enforce_l16_pt = cli.rtp && cli.format.is_none();
    let fmt: SampleFormat = match cli.format {
        Some(f) => f.into(),
        None if cli.rtp => SampleFormat::S16Be,
        None => SampleFormat::S16Le,
    };

    if cli.pskreporter && dial_hz.is_none() {
        return Err("--pskreporter requires --dial <freq> so RF frequencies are valid".to_owned());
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

    let directory = if let Some(ref dir_url) = cli.directory_url {
        if wav_path.is_some() && ohf_igate::is_public_directory_url(dir_url) {
            return Err(format!(
                "refusing live directory upload to public '{dir_url}' in offline --wav mode (use a localhost test server or live stdin/UDP audio)"
            ));
        }
        let d_hz = dial_hz.ok_or_else(|| {
            "--directory-url requires --dial <freq> so monitored band and RF spot frequencies are valid".to_owned()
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
        let token = std::env::var("OHF_DIRECTORY_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let cfg = DirectoryConfig {
            base_url: dir_url.clone(),
            rx_callsign: cli.rx_call.clone(),
            rx_grid: cli.rx_grid.clone(),
            dials_hz: vec![reported_dial_hz],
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
        stop_sig.store(true, Ordering::Relaxed);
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
    } else {
        let mut scanner = StreamScanner::new(cli.ring_sec, cli.scan_interval, rx_cfg);
        if let Some(udp_addr) = cli.udp {
            let opts = UdpRxOpts {
                addr_str: &udp_addr,
                mcast_iface: cli.multicast_iface,
                rtp: cli.rtp,
                rtp_ssrc,
                enforce_l16_pt,
                rate: cli.rate,
                fmt,
            };
            run_udp_mode(&opts, &mut scanner, &mut out, &stop)
        } else {
            run_stdin_mode(cli.rate, fmt, &mut scanner, &mut out, &stop)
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
        let (schema, val) = ohfd_payload_to_json(&OhfdPayload::Raw {
            bits38: 0x2A_55AA_1234,
        });
        assert_eq!(schema, 7);
        assert_eq!(val["kind"], "raw");
        assert_eq!(val["bits38_hex"], "0x2A55AA1234");
        assert_eq!(stage_label(OhfdDecoderStage::Bp), "BP");
        assert_eq!(stage_label(OhfdDecoderStage::Osd(2)), "OSD2");
    }

    #[test]
    fn dedup_cache_suppresses_repeat_within_3hz_and_allows_distinct_seq_or_freq() {
        let mut cache = DedupCache::new();
        let t0 = Instant::now();
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2600.0, t0));
        assert!(!cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2601.8, t0));
        assert!(cache.is_new("NT7S", 2, OhfdTier::Ohfd30, 2600.0, t0));
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd60, 2600.0, t0));
        assert!(cache.is_new("NT7S", 1, OhfdTier::Ohfd30, 2610.0, t0));
    }

    #[test]
    fn rtp_stream_lock_rejects_non_l16_pt_and_unlocks_after_idle_timeout() {
        let t0 = Instant::now();
        let mut lock = RtpStreamLock::new(None, true);
        // Non-L16 static PT (0 = PCMU) rejected
        assert_eq!(lock.accept(0, 0x1111, t0), (false, false));
        // Dynamic L16 PT (96) accepted and locks SSRC 0x1111
        assert_eq!(lock.accept(96, 0x1111, t0), (true, true));
        // Competing SSRC rejected while 0x1111 is active
        assert_eq!(lock.accept(96, 0x2222, t0 + Duration::from_secs(2)), (false, false));
        // After >= RTP_SSRC_IDLE_UNLOCK silence (e.g. radiod restart), new SSRC is accepted
        assert_eq!(
            lock.accept(11, 0x2222, t0 + RTP_SSRC_IDLE_UNLOCK + Duration::from_millis(10)),
            (true, true)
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
}
