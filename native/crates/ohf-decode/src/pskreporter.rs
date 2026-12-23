//! Lightweight opt-in PSKReporter (RFC 5101 IPFIX / UDP) client for `ohfd-decode`.
//!
//! Uses the same template IDs (`0x9A92`/`0x9A93`) and spot normalization rules as `ohf-modemd`,
//! with zero hardware/soundcard dependencies.

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ohf_igate::OhfdDecodeEvent;
use ohf_proto::amateur_band_for_freq_hz;
use ohf_proto::pskreporter::{
    extract_base_call, is_valid_callsign, normalize_grid, normalized_station_callsign,
    sanitize_text_field, DEFAULT_HOST, DEFAULT_PORT,
};

const IPFIX_VERSION: u16 = 0x000A;
const IPFIX_SET_ID_TEMPLATE: u16 = 0x0002;
const IPFIX_SET_ID_OPTIONS_TEMPLATE: u16 = 0x0003;
const PSKREPORTER_PEN: u32 = 30351;
const RECEIVER_TEMPLATE_ID: u16 = 0x9A92;
const SENDER_TEMPLATE_ID: u16 = 0x9A93;

const IE_SENDER_CALLSIGN: u16 = 0x8001;
const IE_RECEIVER_CALLSIGN: u16 = 0x8002;
const IE_SENDER_LOCATOR: u16 = 0x8003;
const IE_RECEIVER_LOCATOR: u16 = 0x8004;
const IE_FREQUENCY: u16 = 0x8005;
const IE_SNR: u16 = 0x8006;
const IE_DECODER_SOFTWARE: u16 = 0x8008;
const IE_ANTENNA_INFO: u16 = 0x8009;
const IE_MODE: u16 = 0x800A;
const IE_INFO_SOURCE: u16 = 0x800B;
const IE_FLOW_START_SECONDS: u16 = 0x0096;

const VARLEN: u16 = 0xFFFF;
const INFO_SOURCE_AUTOMATIC: u8 = 0x01;
const MAX_DATAGRAM_BYTES: usize = 1400;
const DEDUPE_MIN_INTERVAL: Duration = Duration::from_secs(300);
const FLUSH_INTERVAL: Duration = Duration::from_secs(300);
const TEMPLATE_REFRESH: Duration = Duration::from_secs(3600);
const MIN_RF_FREQ_HZ: f64 = 100_000.0;

#[derive(Debug, Clone)]
pub struct PskConfig {
    pub rx_callsign: String,
    pub rx_locator: String,
    pub antenna: String,
    pub software: String,
    pub host: String,
    pub port: u16,
}

impl Default for PskConfig {
    fn default() -> Self {
        Self {
            rx_callsign: String::new(),
            rx_locator: String::new(),
            antenna: String::new(),
            software: format!("ohfd-decode {}", env!("CARGO_PKG_VERSION")),
            host: DEFAULT_HOST.to_owned(),
            port: DEFAULT_PORT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct OhfdPskSpot {
    pub sender_call: String,
    pub sender_grid: String,
    pub freq_hz: u64,
    pub snr_db: i8,
    pub mode: String,
    pub flow_start_unix: u32,
}

fn push_varlen(buf: &mut Vec<u8>, s: &str) {
    let clean = sanitize_text_field(s);
    let bytes = clean.as_bytes();
    let len = bytes.len().min(254);
    buf.push(len as u8);
    buf.extend_from_slice(&bytes[..len]);
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn finish_set(out: &mut Vec<u8>, set_id: u16, body: &[u8]) {
    let mut set_len = 4 + body.len();
    let pad = (4 - (set_len % 4)) % 4;
    set_len += pad;
    out.extend_from_slice(&set_id.to_be_bytes());
    out.extend_from_slice(&(set_len as u16).to_be_bytes());
    out.extend_from_slice(body);
    for _ in 0..pad {
        out.push(0);
    }
}

fn build_receiver_template() -> Vec<u8> {
    let mut b = Vec::with_capacity(48);
    b.extend_from_slice(&RECEIVER_TEMPLATE_ID.to_be_bytes());
    b.extend_from_slice(&4u16.to_be_bytes()); // field count
    b.extend_from_slice(&0u16.to_be_bytes()); // scope count (PSKReporter convention)
    for &ie in &[
        IE_RECEIVER_CALLSIGN,
        IE_RECEIVER_LOCATOR,
        IE_DECODER_SOFTWARE,
        IE_ANTENNA_INFO,
    ] {
        b.extend_from_slice(&ie.to_be_bytes());
        b.extend_from_slice(&VARLEN.to_be_bytes());
        b.extend_from_slice(&PSKREPORTER_PEN.to_be_bytes());
    }
    b
}

fn build_sender_template() -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&SENDER_TEMPLATE_ID.to_be_bytes());
    b.extend_from_slice(&7u16.to_be_bytes()); // 7 fields
    let fields: &[(u16, u16, Option<u32>)] = &[
        (IE_SENDER_CALLSIGN, VARLEN, Some(PSKREPORTER_PEN)),
        (IE_FREQUENCY, 5, Some(PSKREPORTER_PEN)),
        (IE_SNR, 1, Some(PSKREPORTER_PEN)),
        (IE_MODE, VARLEN, Some(PSKREPORTER_PEN)),
        (IE_SENDER_LOCATOR, VARLEN, Some(PSKREPORTER_PEN)),
        (IE_INFO_SOURCE, 1, Some(PSKREPORTER_PEN)),
        (IE_FLOW_START_SECONDS, 4, None),
    ];
    for &(ie, len, pen) in fields {
        b.extend_from_slice(&ie.to_be_bytes());
        b.extend_from_slice(&len.to_be_bytes());
        if let Some(p) = pen {
            b.extend_from_slice(&p.to_be_bytes());
        }
    }
    b
}

/// Encode one IPFIX datagram carrying receiver descriptor + `spots`.
pub fn encode_ipfix_datagram(
    cfg: &PskConfig,
    spots: &[OhfdPskSpot],
    include_templates: bool,
    seq: u32,
    obs_domain_id: u32,
    export_time_unix: u32,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(512);
    if include_templates {
        finish_set(
            &mut payload,
            IPFIX_SET_ID_OPTIONS_TEMPLATE,
            &build_receiver_template(),
        );
        finish_set(&mut payload, IPFIX_SET_ID_TEMPLATE, &build_sender_template());
    }

    // Receiver descriptor set
    let mut rx_body = Vec::with_capacity(96);
    push_varlen(&mut rx_body, &cfg.rx_callsign);
    push_varlen(&mut rx_body, &cfg.rx_locator);
    push_varlen(&mut rx_body, &cfg.software);
    push_varlen(&mut rx_body, &cfg.antenna);
    pad4(&mut rx_body);
    finish_set(&mut payload, RECEIVER_TEMPLATE_ID, &rx_body);

    // Sender spot set
    if !spots.is_empty() {
        let mut tx_body = Vec::with_capacity(spots.len() * 32);
        for s in spots {
            let mut rec = Vec::with_capacity(40);
            push_varlen(&mut rec, &s.sender_call);
            let f = s.freq_hz.to_be_bytes();
            rec.extend_from_slice(&f[3..8]); // 5-byte unsigned big-endian Hz
            rec.push(s.snr_db as u8);
            push_varlen(&mut rec, &s.mode);
            push_varlen(&mut rec, &s.sender_grid);
            rec.push(INFO_SOURCE_AUTOMATIC);
            rec.extend_from_slice(&s.flow_start_unix.to_be_bytes());
            if 16 + payload.len() + 4 + tx_body.len() + rec.len() + 4 > MAX_DATAGRAM_BYTES {
                break;
            }
            tx_body.extend_from_slice(&rec);
        }
        if !tx_body.is_empty() {
            finish_set(&mut payload, SENDER_TEMPLATE_ID, &tx_body);
        }
    }

    let total_len = (16 + payload.len()) as u16;
    let mut pkt = Vec::with_capacity(total_len as usize);
    pkt.extend_from_slice(&IPFIX_VERSION.to_be_bytes());
    pkt.extend_from_slice(&total_len.to_be_bytes());
    pkt.extend_from_slice(&export_time_unix.to_be_bytes());
    pkt.extend_from_slice(&seq.to_be_bytes());
    pkt.extend_from_slice(&obs_domain_id.to_be_bytes());
    pkt.extend_from_slice(&payload);
    pkt
}

/// Validate and normalize an `OhfdDecodeEvent` into a PSKReporter spot.
pub fn spot_from_ohfd_event(ev: &OhfdDecodeEvent, rx_base_call: &str) -> Option<OhfdPskSpot> {
    let rf = ev.rf_freq_hz?;
    if !rf.is_finite() || rf < MIN_RF_FREQ_HZ {
        return None;
    }
    let (sender, _) = extract_base_call(&ev.full_callsign)?;
    if !is_valid_callsign(&sender) || sender.eq_ignore_ascii_case(rx_base_call) {
        return None;
    }
    let grid = ev
        .grid
        .as_deref()
        .map(normalize_grid)
        .unwrap_or_default();
    let snr_db = ev.snr_2500_db.round().clamp(-128.0, 127.0) as i8;
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as u32;
    Some(OhfdPskSpot {
        sender_call: sender,
        sender_grid: grid,
        freq_hz: rf.round() as u64,
        snr_db,
        mode: ev.mode.clone(),
        flow_start_unix: now_unix,
    })
}

enum Msg {
    Spot(OhfdPskSpot),
    FlushAndStop,
}

pub struct PskReporterClient {
    tx: SyncSender<Msg>,
    rx_base_call: String,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PskReporterClient {
    pub fn start(mut cfg: PskConfig) -> Result<Self, String> {
        let rx_call = normalized_station_callsign(&cfg.rx_callsign)
            .ok_or_else(|| format!("invalid --rx-call '{}' for PSKReporter", cfg.rx_callsign))?;
        let rx_grid = normalize_grid(&cfg.rx_locator);
        if rx_grid.is_empty() {
            return Err(format!(
                "invalid --rx-grid '{}' for PSKReporter",
                cfg.rx_locator
            ));
        }
        let (rx_base_call, _) = extract_base_call(&rx_call)
            .ok_or_else(|| format!("invalid --rx-call '{}' for PSKReporter", cfg.rx_callsign))?;
        cfg.rx_callsign = rx_call;
        cfg.rx_locator = rx_grid;

        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind failed: {e}"))?;
        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));

        let (tx, rx) = mpsc::sync_channel::<Msg>(256);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_bg = Arc::clone(&stopped);

        let worker = thread::Builder::new()
            .name("ohfd-pskreporter".to_owned())
            .spawn(move || {
                let mut pending: Vec<OhfdPskSpot> = Vec::new();
                let mut dedupe: HashMap<(String, String), Instant> = HashMap::new();
                let mut seq: u32 = 1;
                let mut sent_pkts: u64 = 0;
                let mut last_flush = Instant::now();
                let mut last_tpl = Instant::now();
                let obs_id = (SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos())
                    ^ 0x4F48_4644;

                let resolve_addr = || -> io::Result<SocketAddr> {
                    (cfg.host.as_str(), cfg.port)
                        .to_socket_addrs()?
                        .find(|a| a.is_ipv4())
                        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no IPv4 address"))
                };
                let mut cached_addr: Option<(SocketAddr, Instant)> = None;

                let mut flush = |pending: &mut Vec<OhfdPskSpot>,
                                 seq: &mut u32,
                                 sent_pkts: &mut u64,
                                 last_tpl: &mut Instant| {
                    if pending.is_empty() {
                        return;
                    }
                    let addr = match cached_addr {
                        Some((a, t)) if t.elapsed() < TEMPLATE_REFRESH => a,
                        _ => match resolve_addr() {
                            Ok(a) => {
                                cached_addr = Some((a, Instant::now()));
                                a
                            }
                            Err(e) => {
                                eprintln!("[pskreporter] DNS resolve error: {e}");
                                return;
                            }
                        },
                    };
                    let include_tpl = *sent_pkts < 3 || last_tpl.elapsed() >= TEMPLATE_REFRESH;
                    let now_unix = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as u32;
                    let pkt =
                        encode_ipfix_datagram(&cfg, pending, include_tpl, *seq, obs_id, now_unix);
                    match socket.send_to(&pkt, addr) {
                        Ok(_) => {
                            *seq = seq.wrapping_add(1);
                            *sent_pkts += 1;
                            if include_tpl {
                                *last_tpl = Instant::now();
                            }
                            eprintln!(
                                "[pskreporter] sent {} spot(s) to {addr}",
                                pending.len()
                            );
                            pending.clear();
                        }
                        Err(e) => {
                            eprintln!("[pskreporter] UDP send failed: {e}");
                        }
                    }
                };

                loop {
                    let wait = FLUSH_INTERVAL
                        .checked_sub(last_flush.elapsed())
                        .unwrap_or(Duration::from_millis(50))
                        .min(Duration::from_secs(1));
                    match rx.recv_timeout(wait) {
                        Ok(Msg::Spot(spot)) => {
                            let band = amateur_band_for_freq_hz(spot.freq_hz as f64)
                                .unwrap_or("oob")
                                .to_owned();
                            let key = (spot.sender_call.clone(), band);
                            let now = Instant::now();
                            if dedupe
                                .get(&key)
                                .is_some_and(|t| now.duration_since(*t) < DEDUPE_MIN_INTERVAL)
                            {
                                continue;
                            }
                            dedupe.insert(key, now);
                            pending.push(spot);
                        }
                        Ok(Msg::FlushAndStop) | Err(RecvTimeoutError::Disconnected) => {
                            flush(&mut pending, &mut seq, &mut sent_pkts, &mut last_tpl);
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if last_flush.elapsed() >= FLUSH_INTERVAL {
                                flush(&mut pending, &mut seq, &mut sent_pkts, &mut last_tpl);
                                last_flush = Instant::now();
                            }
                        }
                    }
                }
                stopped_bg.store(true, Ordering::Relaxed);
            })
            .map_err(|e| format!("spawn pskreporter thread: {e}"))?;

        Ok(Self {
            tx,
            rx_base_call,
            stopped,
            worker: Some(worker),
        })
    }

    pub fn submit_ohfd(&self, ev: &OhfdDecodeEvent) -> bool {
        if self.stopped.load(Ordering::Relaxed) {
            return false;
        }
        let Some(spot) = spot_from_ohfd_event(ev, &self.rx_base_call) else {
            return false;
        };
        self.tx.try_send(Msg::Spot(spot)).is_ok()
    }

    pub fn stop(&mut self) {
        let _ = self.tx.try_send(Msg::FlushAndStop);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PskReporterClient {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ipfix_datagram_encodes_valid_header_and_mode_strings() {
        let cfg = PskConfig {
            rx_callsign: "NT7S".to_owned(),
            rx_locator: "CN85kc".to_owned(),
            antenna: "Dipole".to_owned(),
            software: "ohfd-decode 0.6.1".to_owned(),
            ..PskConfig::default()
        };
        let spot = OhfdPskSpot {
            sender_call: "K1ABC".to_owned(),
            sender_grid: "FN42gv".to_owned(),
            freq_hz: 14_087_600,
            snr_db: -23,
            mode: "OHFD60".to_owned(),
            flow_start_unix: 1_766_400_000,
        };
        let pkt = encode_ipfix_datagram(&cfg, &[spot], true, 1, 0x12345678, 1_766_400_010);
        assert_eq!(u16::from_be_bytes([pkt[0], pkt[1]]), IPFIX_VERSION);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]) as usize, pkt.len());
        assert!(pkt.windows(6).any(|w| w == b"OHFD60"));
        assert!(pkt.windows(5).any(|w| w == b"K1ABC"));
        assert!(pkt.windows(6).any(|w| w == b"FN42gv"));
    }

    #[test]
    fn spot_from_ohfd_event_skips_self_and_missing_rf() {
        let mut ev = OhfdDecodeEvent {
            ts_utc: "2026-12-22T20:00:00.000Z".to_owned(),
            frame_start_utc: None,
            reporter_callsign: "NT7S".to_owned(),
            reporter_grid: "CN85kc".to_owned(),
            mode: "OHFD30".to_owned(),
            rf_freq_hz: Some(14_087_600.0),
            carrier_hz: 2600.0,
            snr_2500_db: -22.4,
            drift_hz_per_min: 0.1,
            decoder_stage: "bp".to_owned(),
            full_callsign: "NT7S-1".to_owned(),
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            schema: 0,
            payload: json!({"kind":"beacon","caps":1,"tag":"QRP"}),
            raw_hex: String::new(),
        };
        // Self-spot rejected
        assert!(spot_from_ohfd_event(&ev, "NT7S").is_none());
        // Missing RF rejected
        ev.full_callsign = "W1AW".to_owned();
        ev.rf_freq_hz = None;
        assert!(spot_from_ohfd_event(&ev, "NT7S").is_none());
        // Valid spot accepted
        ev.rf_freq_hz = Some(14_087_600.0);
        let s = spot_from_ohfd_event(&ev, "NT7S").expect("valid spot");
        assert_eq!(s.sender_call, "W1AW");
        assert_eq!(s.snr_db, -22);
        assert_eq!(s.mode, "OHFD30");
    }
}
