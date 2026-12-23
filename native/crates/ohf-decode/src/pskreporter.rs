//! Lightweight opt-in PSKReporter (RFC 5101 / 7011 IPFIX over UDP) client for `ohfd-decode`.
//!
//! Matches `ohf-modemd/src/pskreporter.rs`'s 5-field receiver Options Template (`0x9A92`,
//! `scope_count = 1`), 7-field sender Template (`0x9A93`), RFC 5101 Data Record sequence
//! numbering, overflow pagination, and `(base_call, band)` deduplication — with zero
//! soundcard/hardware dependencies.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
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
const IE_RIG_INFO: u16 = 0x800D;
const IE_FLOW_START_SECONDS: u16 = 0x0096;

const VARLEN: u16 = 0xFFFF;
const INFO_SOURCE_AUTOMATIC: u8 = 0x01;
const MAX_DATAGRAM_BYTES: usize = 1400;
const MAX_OVERFLOW_PACKETS_PER_FLUSH: usize = 16;
const DEDUPE_MIN_INTERVAL: Duration = Duration::from_secs(300);
const DEDUPE_UNCHANGED_INTERVAL: Duration = Duration::from_secs(3600);
const DEDUPE_FREQ_CHANGE_HZ: u64 = 500;
const DEDUPE_PRUNE_AGE: Duration = Duration::from_secs(7200);
const FLUSH_INTERVAL_BASE: Duration = Duration::from_secs(300);
const FLUSH_JITTER_MAX_SECS: u64 = 60;
const TEMPLATE_REFRESH: Duration = Duration::from_secs(3600);
const PENDING_MAX_ENTRIES: usize = 512;
const PENDING_MAX_AGE: Duration = Duration::from_secs(20 * 60);
const DNS_RESOLVE_TIMEOUT: Duration = Duration::from_secs(4);
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const MIN_RF_FREQ_HZ: f64 = 100_000.0;
const MAX_RF_FREQ_HZ: f64 = 1.0e12;
const MAX_FREQ_5B: u64 = 0x0000_00FF_FFFF_FFFF;

#[derive(Debug, Clone)]
pub struct PskConfig {
    pub rx_callsign: String,
    pub rx_locator: String,
    pub antenna: String,
    pub rig: String,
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
            rig: String::new(),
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

#[derive(Debug, Clone)]
struct DedupeEntry {
    last_sent: Instant,
    freq_hz: u64,
    mode: String,
}

fn push_varlen(buf: &mut Vec<u8>, s: &str) {
    let clean = sanitize_text_field(s);
    let mut len = clean.len().min(254);
    while len > 0 && !clean.is_char_boundary(len) {
        len -= 1;
    }
    buf.push(len as u8);
    buf.extend_from_slice(&clean.as_bytes()[..len]);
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

/// 5-field PSKReporter receiver Options Template (Set ID 3, `scope_count = 1`, matching `ohf-modemd`).
fn build_receiver_template() -> Vec<u8> {
    let mut b = Vec::with_capacity(48);
    b.extend_from_slice(&RECEIVER_TEMPLATE_ID.to_be_bytes());
    b.extend_from_slice(&5u16.to_be_bytes()); // field count
    b.extend_from_slice(&1u16.to_be_bytes()); // scope count (RFC 5101/7011 §3.4.2.2)
    for &ie in &[
        IE_RECEIVER_CALLSIGN,
        IE_RECEIVER_LOCATOR,
        IE_DECODER_SOFTWARE,
        IE_ANTENNA_INFO,
        IE_RIG_INFO,
    ] {
        b.extend_from_slice(&ie.to_be_bytes());
        b.extend_from_slice(&VARLEN.to_be_bytes());
        b.extend_from_slice(&PSKREPORTER_PEN.to_be_bytes());
    }
    b
}

/// 7-field PSKReporter sender Template (Set ID 2, matching `ohf-modemd`).
fn build_sender_template() -> Vec<u8> {
    let mut b = Vec::with_capacity(64);
    b.extend_from_slice(&SENDER_TEMPLATE_ID.to_be_bytes());
    b.extend_from_slice(&7u16.to_be_bytes());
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

/// Encode one IPFIX datagram carrying receiver descriptor + as many `spots` as fit within
/// `MAX_DATAGRAM_BYTES`. Returns `(datagram_bytes, spots_included)`.
pub fn encode_ipfix_datagram(
    cfg: &PskConfig,
    spots: &[OhfdPskSpot],
    include_templates: bool,
    seq: u32,
    obs_domain_id: u32,
    export_time_unix: u32,
) -> (Vec<u8>, usize) {
    let mut payload = Vec::with_capacity(512);
    if include_templates {
        finish_set(
            &mut payload,
            IPFIX_SET_ID_OPTIONS_TEMPLATE,
            &build_receiver_template(),
        );
        finish_set(&mut payload, IPFIX_SET_ID_TEMPLATE, &build_sender_template());
    }

    // 5-field Receiver Information Data Set
    let mut rx_body = Vec::with_capacity(112);
    push_varlen(&mut rx_body, &cfg.rx_callsign);
    push_varlen(&mut rx_body, &cfg.rx_locator);
    push_varlen(&mut rx_body, &cfg.software);
    push_varlen(&mut rx_body, &cfg.antenna);
    push_varlen(&mut rx_body, &cfg.rig);
    finish_set(&mut payload, RECEIVER_TEMPLATE_ID, &rx_body);

    // Sender Spot Data Set
    let mut included = 0usize;
    if !spots.is_empty() {
        let mut tx_body = Vec::with_capacity(spots.len().min(32) * 32);
        for s in spots {
            let mut rec = Vec::with_capacity(40);
            push_varlen(&mut rec, &s.sender_call);
            let f = s.freq_hz.min(MAX_FREQ_5B).to_be_bytes();
            rec.extend_from_slice(&f[3..8]); // 5-byte unsigned big-endian Hz
            rec.push(s.snr_db as u8);
            push_varlen(&mut rec, &s.mode);
            push_varlen(&mut rec, &s.sender_grid);
            rec.push(INFO_SOURCE_AUTOMATIC);
            rec.extend_from_slice(&s.flow_start_unix.to_be_bytes());
            let next_body_len = tx_body.len() + rec.len();
            let padded_set_len = (4 + next_body_len).div_ceil(4) * 4;
            if 16 + payload.len() + padded_set_len > MAX_DATAGRAM_BYTES {
                break;
            }
            tx_body.extend_from_slice(&rec);
            included += 1;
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
    (pkt, included)
}

/// Validate and normalize an `OhfdDecodeEvent` into a PSKReporter spot.
pub fn spot_from_ohfd_event(ev: &OhfdDecodeEvent, rx_base_call: &str) -> Option<OhfdPskSpot> {
    let rf = ev.rf_freq_hz?;
    if !rf.is_finite() || !(MIN_RF_FREQ_HZ..MAX_RF_FREQ_HZ).contains(&rf) {
        return None;
    }
    // `extract_base_call` returns `(normalized_full, base_call)` — strip any `-SSID`.
    let (_, base_call) = extract_base_call(&ev.full_callsign)?;
    if !is_valid_callsign(&base_call) || base_call.eq_ignore_ascii_case(rx_base_call) {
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
        sender_call: base_call,
        sender_grid: grid,
        freq_hz: (rf.round() as u64).min(MAX_FREQ_5B),
        snr_db,
        mode: ev.mode.clone(),
        flow_start_unix: now_unix,
    })
}

fn os_entropy_u64() -> u64 {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
    );
    h.write_u32(std::process::id());
    h.finish()
}

fn band_dedupe_key(freq_hz: u64) -> String {
    amateur_band_for_freq_hz(freq_hz as f64)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{}mhz", freq_hz / 1_000_000))
}

fn should_report(
    dedupe: &HashMap<(String, String), DedupeEntry>,
    spot: &OhfdPskSpot,
    band: &str,
    now: Instant,
) -> bool {
    let Some(prev) = dedupe.get(&(spot.sender_call.clone(), band.to_owned())) else {
        return true;
    };
    let elapsed = now.duration_since(prev.last_sent);
    if elapsed < DEDUPE_MIN_INTERVAL {
        return false;
    }
    let freq_changed = prev.freq_hz.abs_diff(spot.freq_hz) >= DEDUPE_FREQ_CHANGE_HZ;
    let mode_changed = prev.mode != spot.mode;
    freq_changed || mode_changed || elapsed >= DEDUPE_UNCHANGED_INTERVAL
}

fn resolve_ipv4_bounded(host: &str, port: u16, timeout: Duration) -> io::Result<SocketAddr> {
    let host_owned = host.to_owned();
    let (tx, rx) = mpsc::sync_channel::<io::Result<SocketAddr>>(1);
    let _ = thread::Builder::new()
        .name("ohfd-psk-dns".to_owned())
        .spawn(move || {
            let res = (host_owned.as_str(), port)
                .to_socket_addrs()
                .and_then(|mut it| {
                    it.find(|a| a.is_ipv4()).ok_or_else(|| {
                        io::Error::new(io::ErrorKind::NotFound, "no IPv4 address")
                    })
                });
            let _ = tx.send(res);
        });
    match rx.recv_timeout(timeout) {
        Ok(res) => res,
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("DNS resolve timed out after {}s", timeout.as_secs()),
        )),
    }
}

/// Insert or coalesce a pending spot keyed by `(sender_call, band)`.
/// Replaces an existing pending entry when mode changes, frequency shifts by `>= 500 Hz`,
/// or the new spot has a higher SNR.
fn upsert_pending(
    pending: &mut Vec<(OhfdPskSpot, Instant)>,
    spot: OhfdPskSpot,
    band: &str,
    now: Instant,
) {
    if let Some((existing, ts)) = pending
        .iter_mut()
        .find(|(p, _)| p.sender_call == spot.sender_call && band_dedupe_key(p.freq_hz) == band)
    {
        let mode_changed = existing.mode != spot.mode;
        let freq_changed = existing.freq_hz.abs_diff(spot.freq_hz) >= DEDUPE_FREQ_CHANGE_HZ;
        if mode_changed || freq_changed || spot.snr_db > existing.snr_db {
            *existing = spot;
            *ts = now;
        }
        return;
    }
    if pending.len() >= PENDING_MAX_ENTRIES {
        pending.remove(0);
    }
    pending.push((spot, now));
}

enum Msg {
    Spot(OhfdPskSpot),
    FlushAndStop,
}

pub struct PskReporterClient {
    tx: SyncSender<Msg>,
    rx_base_call: String,
    stop_flag: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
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
        let (_, rx_base_call) = extract_base_call(&rx_call)
            .ok_or_else(|| format!("invalid --rx-call '{}' for PSKReporter", cfg.rx_callsign))?;
        cfg.rx_callsign = rx_call;
        cfg.rx_locator = rx_grid;

        let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind failed: {e}"))?;
        let _ = socket.set_write_timeout(Some(Duration::from_secs(2)));

        let (tx, rx) = mpsc::sync_channel::<Msg>(256);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("ohfd-pskreporter".to_owned())
            .spawn(move || {
                let mut pending: Vec<(OhfdPskSpot, Instant)> = Vec::new();
                let mut dedupe: HashMap<(String, String), DedupeEntry> = HashMap::new();
                // RFC 7011 §3.1: Sequence Number counts Data Records already sent (starts at 0).
                let mut seq: u32 = 0;
                let mut sent_pkts: u64 = 0;
                let entropy = os_entropy_u64();
                let obs_id = (entropy as u32) ^ ((entropy >> 32) as u32) ^ 0x4F48_4644;
                let jitter_secs = entropy % (FLUSH_JITTER_MAX_SECS + 1);
                let flush_interval = FLUSH_INTERVAL_BASE + Duration::from_secs(jitter_secs);
                let mut last_flush = Instant::now();
                let mut last_tpl = Instant::now();

                let resolve_addr = || -> io::Result<SocketAddr> {
                    resolve_ipv4_bounded(&cfg.host, cfg.port, DNS_RESOLVE_TIMEOUT)
                };
                let mut cached_addr: Option<(SocketAddr, Instant)> = None;

                let enqueue_spot =
                    |spot: OhfdPskSpot,
                     pending: &mut Vec<(OhfdPskSpot, Instant)>,
                     dedupe: &mut HashMap<(String, String), DedupeEntry>| {
                        let now = Instant::now();
                        dedupe.retain(|_, v| now.duration_since(v.last_sent) <= DEDUPE_PRUNE_AGE);
                        pending.retain(|(_, ts)| now.duration_since(*ts) <= PENDING_MAX_AGE);

                        let band = band_dedupe_key(spot.freq_hz);
                        if !should_report(dedupe, &spot, &band, now) {
                            return;
                        }
                        upsert_pending(pending, spot, &band, now);
                    };

                let mut flush = |pending: &mut Vec<(OhfdPskSpot, Instant)>,
                                 dedupe: &mut HashMap<(String, String), DedupeEntry>,
                                 seq: &mut u32,
                                 sent_pkts: &mut u64,
                                 last_tpl: &mut Instant| {
                    let now = Instant::now();
                    pending.retain(|(_, ts)| now.duration_since(*ts) <= PENDING_MAX_AGE);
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
                    for _ in 0..MAX_OVERFLOW_PACKETS_PER_FLUSH {
                        if pending.is_empty() {
                            break;
                        }
                        let batch: Vec<OhfdPskSpot> =
                            pending.iter().map(|(s, _)| s.clone()).collect();
                        let include_tpl =
                            *sent_pkts < 3 || last_tpl.elapsed() >= TEMPLATE_REFRESH;
                        let now_unix = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as u32;
                        let (pkt, included) = encode_ipfix_datagram(
                            &cfg,
                            &batch,
                            include_tpl,
                            *seq,
                            obs_id,
                            now_unix,
                        );
                        if included == 0 {
                            pending.remove(0);
                            continue;
                        }
                        match socket.send_to(&pkt, addr) {
                            Ok(_) => {
                                // RFC 5101/7011 §3.1: increment by Data Records sent (1 receiver + included spots)
                                *seq = seq.wrapping_add(1 + included as u32);
                                *sent_pkts += 1;
                                if include_tpl {
                                    *last_tpl = Instant::now();
                                }
                                let sent_now = Instant::now();
                                for (s, _) in pending.drain(..included) {
                                    let band = band_dedupe_key(s.freq_hz);
                                    dedupe.insert(
                                        (s.sender_call, band),
                                        DedupeEntry {
                                            last_sent: sent_now,
                                            freq_hz: s.freq_hz,
                                            mode: s.mode,
                                        },
                                    );
                                }
                                eprintln!("[pskreporter] sent {included} spot(s) to {addr}");
                            }
                            Err(e) => {
                                eprintln!("[pskreporter] UDP send failed: {e}");
                                break;
                            }
                        }
                    }
                };

                loop {
                    if stop_bg.load(Ordering::Relaxed) {
                        while let Ok(Msg::Spot(spot)) = rx.try_recv() {
                            enqueue_spot(spot, &mut pending, &mut dedupe);
                        }
                        flush(&mut pending, &mut dedupe, &mut seq, &mut sent_pkts, &mut last_tpl);
                        break;
                    }
                    let wait = flush_interval
                        .checked_sub(last_flush.elapsed())
                        .unwrap_or(Duration::from_millis(50))
                        .min(Duration::from_millis(250));
                    match rx.recv_timeout(wait) {
                        Ok(Msg::Spot(spot)) => {
                            enqueue_spot(spot, &mut pending, &mut dedupe);
                        }
                        Ok(Msg::FlushAndStop) | Err(RecvTimeoutError::Disconnected) => {
                            while let Ok(Msg::Spot(spot)) = rx.try_recv() {
                                enqueue_spot(spot, &mut pending, &mut dedupe);
                            }
                            flush(
                                &mut pending,
                                &mut dedupe,
                                &mut seq,
                                &mut sent_pkts,
                                &mut last_tpl,
                            );
                            break;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    if last_flush.elapsed() >= flush_interval {
                        flush(&mut pending, &mut dedupe, &mut seq, &mut sent_pkts, &mut last_tpl);
                        last_flush = Instant::now();
                    }
                }
            })
            .map_err(|e| format!("spawn pskreporter thread: {e}"))?;

        Ok(Self {
            tx,
            rx_base_call,
            stop_flag,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub fn submit_ohfd(&self, ev: &OhfdDecodeEvent) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) {
            return false;
        }
        let Some(spot) = spot_from_ohfd_event(ev, &self.rx_base_call) else {
            return false;
        };
        self.tx.try_send(Msg::Spot(spot)).is_ok()
    }

    /// Gracefully flush pending spots and stop the background thread (bounded wait, deadlock-free).
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.try_send(Msg::FlushAndStop);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(15));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                drop(h);
            }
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
    fn ipfix_datagram_uses_5_field_scope1_receiver_template_and_paginates_overflow() {
        let cfg = PskConfig {
            rx_callsign: "NT7S".to_owned(),
            rx_locator: "CN85kc".to_owned(),
            antenna: "Dipole".to_owned(),
            rig: "KiwiSDR".to_owned(),
            software: "ohfd-decode 0.6.1".to_owned(),
            ..PskConfig::default()
        };
        // Generate 80 spots to force overflow past MAX_DATAGRAM_BYTES (1400 B)
        let spots: Vec<OhfdPskSpot> = (0..80)
            .map(|i| OhfdPskSpot {
                sender_call: format!("W{i}ABC"),
                sender_grid: "FN42gv".to_owned(),
                freq_hz: 14_087_600 + i as u64,
                snr_db: -23,
                mode: "OHFD60".to_owned(),
                flow_start_unix: 1_766_400_000,
            })
            .collect();

        // RFC 7011 §3.1: first packet starts at sequence 0
        let (pkt1, inc1) = encode_ipfix_datagram(&cfg, &spots, true, 0, 0x12345678, 1_766_400_010);
        assert_eq!(u16::from_be_bytes([pkt1[0], pkt1[1]]), IPFIX_VERSION);
        assert_eq!(u16::from_be_bytes([pkt1[2], pkt1[3]]) as usize, pkt1.len());
        assert_eq!(u32::from_be_bytes([pkt1[8], pkt1[9], pkt1[10], pkt1[11]]), 0);
        assert!(pkt1.len() <= MAX_DATAGRAM_BYTES);
        assert!(inc1 > 0 && inc1 < spots.len(), "should paginate overflow spots");

        // Verify Options Template Set (Set ID 3): template 0x9A92, field_count=5, scope_count=1
        assert_eq!(u16::from_be_bytes([pkt1[16], pkt1[17]]), IPFIX_SET_ID_OPTIONS_TEMPLATE);
        assert_eq!(u16::from_be_bytes([pkt1[20], pkt1[21]]), RECEIVER_TEMPLATE_ID);
        assert_eq!(u16::from_be_bytes([pkt1[22], pkt1[23]]), 5);
        assert_eq!(u16::from_be_bytes([pkt1[24], pkt1[25]]), 1);

        // Paginate all remaining spots across as many datagrams as needed (no spots dropped)
        let mut sent = inc1;
        let mut pkts = 1usize;
        let mut seq = 1 + inc1 as u32;
        while sent < spots.len() {
            let (pkt_n, inc_n) =
                encode_ipfix_datagram(&cfg, &spots[sent..], false, seq, 0x12345678, 1_766_400_010);
            assert!(pkt_n.len() <= MAX_DATAGRAM_BYTES);
            assert!(inc_n > 0);
            sent += inc_n;
            seq += 1 + inc_n as u32;
            pkts += 1;
        }
        assert_eq!(sent, spots.len());
        assert!(pkts >= 2);
    }

    #[test]
    fn spot_from_ohfd_event_strips_ssid_rejects_self_and_bounds_rf() {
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
            decoder_stage: "BP".to_owned(),
            full_callsign: "NT7S-2".to_owned(),
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 1,
            schema: 2,
            payload: json!({"kind":"weather"}),
            raw_hex: String::new(),
        };
        // Self-spot with SSID rejected
        assert!(spot_from_ohfd_event(&ev, "NT7S").is_none());

        // Remote station with SSID>0 (balloon -11) MUST succeed with base callsign
        ev.full_callsign = "VK2FABC-11".to_owned();
        let s = spot_from_ohfd_event(&ev, "NT7S").expect("SSID>0 spot must be accepted");
        assert_eq!(s.sender_call, "VK2FABC");
        assert_eq!(s.snr_db, -22);
        assert_eq!(s.mode, "OHFD30");

        // Bogus >= 1 THz RF rejected instead of wrapping mod 2^40
        ev.rf_freq_hz = Some(14.085e12);
        assert!(spot_from_ohfd_event(&ev, "NT7S").is_none());

        // Missing RF rejected
        ev.rf_freq_hz = None;
        assert!(spot_from_ohfd_event(&ev, "NT7S").is_none());
    }

    #[test]
    fn push_varlen_truncates_safely_on_utf8_char_boundary() {
        let s = "a".repeat(253) + "é"; // 255 UTF-8 bytes, 'é' spans bytes 253..255
        let mut buf = Vec::new();
        push_varlen(&mut buf, &s);
        assert_eq!(buf[0], 253);
        assert!(std::str::from_utf8(&buf[1..]).is_ok());
    }

    #[test]
    fn upsert_pending_replaces_on_mode_or_freq_change_even_at_lower_snr() {
        let now = Instant::now();
        let mut pending = Vec::new();
        let s1 = OhfdPskSpot {
            sender_call: "K1ABC".to_owned(),
            sender_grid: "FN42gv".to_owned(),
            freq_hz: 14_087_600,
            snr_db: -15,
            mode: "OHFD30".to_owned(),
            flow_start_unix: 100,
        };
        upsert_pending(&mut pending, s1, "20m", now);
        assert_eq!(pending.len(), 1);

        // Same mode + same freq + lower SNR: keep stronger -15 dB spot
        let s2 = OhfdPskSpot {
            snr_db: -20,
            ..pending[0].0.clone()
        };
        upsert_pending(&mut pending, s2, "20m", now);
        assert_eq!(pending[0].0.snr_db, -15);

        // Mode change OHFD30 -> OHFD60 even at lower SNR: must replace!
        let s3 = OhfdPskSpot {
            mode: "OHFD60".to_owned(),
            snr_db: -24,
            ..pending[0].0.clone()
        };
        upsert_pending(&mut pending, s3, "20m", now);
        assert_eq!(pending[0].0.mode, "OHFD60");
        assert_eq!(pending[0].0.snr_db, -24);

        // Frequency shift >= 500 Hz even at lower SNR: must replace!
        let s4 = OhfdPskSpot {
            freq_hz: 14_088_200,
            snr_db: -26,
            ..pending[0].0.clone()
        };
        upsert_pending(&mut pending, s4, "20m", now);
        assert_eq!(pending[0].0.freq_hz, 14_088_200);
    }
}
