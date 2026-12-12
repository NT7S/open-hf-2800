//! Pure-Rust cross-platform 48 kHz live audio backend (`cpal`) for `ohf-rig`.
//!
//! Features:
//! - Stable `"<name>, <host API>"` device identifiers matching `ohf-app`'s `audio_select.rs`
//!   and Python's `audio_devices.py` (with numeric index and substring fallback).
//! - Automatic channel downmix (stereo/multi-channel -> mono) and streaming Kaiser-windowed
//!   sinc resampler fallback whenever hardware only supports a non-48 kHz rate (e.g. 44.1 kHz).
//! - Real-time lock-minimal RX callback accumulating 50 ms blocks into a bounded 256-block queue
//!   consumed by a dedicated `ohf-rig-rx` worker running [`MultiSlotBurstDetector`] and
//!   [`ChannelBusyDetector`], with backpressure idle-scan shedding at >= 12 blocks (~600 ms).
//! - Callback-driven non-blocking TX playback with 100 ms lead / 250 ms tail silence, live
//!   `tx_gain` ramping for `CALIBRATE_TX`, immediate `<1 ms` abort on TX Hold / TOT watchdog,
//!   and guaranteed PTT unkey in all exit paths.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, SampleFormat, SampleRate, Stream, StreamConfig};
use num_complex::Complex64;
use ohf_l2::{
    BusyLevelsSnapshot, BusySensitivitySettings, CatStatusSnapshot, ContinuousTxResult,
    L2RigBackend, RxBurstPacket, RxHealthSnapshot,
};
use ohf_phy::filters::{bessel_i0, sinc_norm};
use ohf_proto::{AudioDeviceInfo, AUDIO_FS_HZ, USB_CARRIER_HZ};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;

use crate::busy::UNKNOWN_BAND;
use crate::detector::MultiSlotBurstDetector;
use crate::ptt::{CatPoller, PttDriver, PttWatchdog, VoxPtt};
use crate::{AudioTapFn, AudioWarningFn};

const RX_BLOCK_SAMPLES: usize = (AUDIO_FS_HZ as usize) / 20; // 2400 samples = 50 ms
const RX_QUEUE_CAPACITY: usize = 256;
const RX_SHED_BLOCKS: usize = 12; // ~600 ms backlog
const RX_SHED_RECENT_WINDOW_SEC: f64 = 30.0;

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio host error: {0}")]
    Host(String),
    #[error("audio device not found: {0}")]
    DeviceNotFound(String),
    #[error("stream config error: {0}")]
    Config(String),
    #[error("audio stream error: {0}")]
    Stream(String),
}

/// Host API human label matching PortAudio naming where practical.
fn host_api_label(host: &Host) -> String {
    let id = host.id();
    let name = id.name();
    if name.is_empty() {
        format!("{id:?}")
    } else {
        name.to_owned()
    }
}

/// Enumerate all available input & output audio devices with stable `"<name>, <host API>"` IDs.
pub fn probe_audio_devices() -> Result<(Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>), AudioError> {
    let host = cpal::default_host();
    let api = host_api_label(&host);

    let default_in_name = host.default_input_device().and_then(|d| d.name().ok());
    let default_out_name = host.default_output_device().and_then(|d| d.name().ok());

    struct RawDev {
        index: u32,
        name: String,
        hostapi: String,
        is_in: bool,
        is_out: bool,
        default_in: bool,
        default_out: bool,
        default_sr: u32,
    }

    let mut raw: Vec<RawDev> = Vec::new();
    let devices = host
        .devices()
        .map_err(|e| AudioError::Host(e.to_string()))?;
    for (idx, dev) in devices.enumerate() {
        let name = dev.name().unwrap_or_else(|_| format!("dev-{idx}"));
        let in_cfg = dev.default_input_config().ok();
        let out_cfg = dev.default_output_config().ok();
        let is_in = in_cfg.is_some();
        let is_out = out_cfg.is_some();
        if !is_in && !is_out {
            continue;
        }
        let default_sr = in_cfg
            .as_ref()
            .map(|c| c.sample_rate().0)
            .or_else(|| out_cfg.as_ref().map(|c| c.sample_rate().0))
            .unwrap_or(AUDIO_FS_HZ);
        let default_in = is_in && default_in_name.as_deref() == Some(name.as_str());
        let default_out = is_out && default_out_name.as_deref() == Some(name.as_str());
        raw.push(RawDev {
            index: idx as u32,
            name,
            hostapi: api.clone(),
            is_in,
            is_out,
            default_in,
            default_out,
            default_sr,
        });
    }

    let make_ids = |is_input: bool| -> BTreeMap<u32, String> {
        let mut cands: Vec<(u32, String)> = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for d in &raw {
            if (is_input && !d.is_in) || (!is_input && !d.is_out) {
                continue;
            }
            let cand = if d.hostapi.is_empty() {
                d.name.clone()
            } else {
                format!("{}, {}", d.name, d.hostapi)
            };
            *counts.entry(cand.clone()).or_insert(0) += 1;
            cands.push((d.index, cand));
        }
        cands
            .into_iter()
            .map(|(idx, cand)| {
                let id = if counts.get(&cand).copied().unwrap_or(0) == 1 {
                    cand
                } else {
                    idx.to_string()
                };
                (idx, id)
            })
            .collect()
    };

    let in_ids = make_ids(true);
    let out_ids = make_ids(false);
    let mut inputs = Vec::new();
    let mut outputs = Vec::new();
    for d in raw {
        if let Some(id) = in_ids.get(&d.index) {
            inputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_in,
                sample_rates: vec![d.default_sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
        if let Some(id) = out_ids.get(&d.index) {
            outputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_out,
                sample_rates: vec![d.default_sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
    }
    Ok((inputs, outputs))
}

fn resolve_device(host: &Host, selector: Option<&str>, is_input: bool) -> Result<Device, AudioError> {
    let sel = selector.map(str::trim).filter(|s| !s.is_empty());
    let Some(query) = sel else {
        let dev = if is_input {
            host.default_input_device()
        } else {
            host.default_output_device()
        };
        return dev.ok_or_else(|| {
            AudioError::DeviceNotFound(
                if is_input {
                    "no default input device"
                } else {
                    "no default output device"
                }
                .into(),
            )
        });
    };

    let api = host_api_label(host);
    let all: Vec<(usize, Device, String)> = host
        .devices()
        .map_err(|e| AudioError::Host(e.to_string()))?
        .enumerate()
        .filter_map(|(idx, d)| {
            let ok = if is_input {
                d.default_input_config().is_ok()
            } else {
                d.default_output_config().is_ok()
            };
            if !ok {
                return None;
            }
            let name = d.name().unwrap_or_else(|_| format!("dev-{idx}"));
            Some((idx, d, name))
        })
        .collect();

    // 1. Exact `"<name>, <host API>"` match
    for (_, dev, name) in &all {
        let full = if api.is_empty() {
            name.clone()
        } else {
            format!("{name}, {api}")
        };
        if full == query || name == query {
            return Ok(dev.clone());
        }
    }

    // 2. Strip trailing `", <host API>"` if saved from PortAudio/another API name
    let query_name = query
        .rsplit_once(", ")
        .map(|(n, _)| n)
        .unwrap_or(query);
    for (_, dev, name) in &all {
        if name == query_name {
            return Ok(dev.clone());
        }
    }

    // 3. Case-insensitive substring match
    let q_low = query_name.to_ascii_lowercase();
    for (_, dev, name) in &all {
        if name.to_ascii_lowercase().contains(&q_low) {
            return Ok(dev.clone());
        }
    }

    // 4. Numeric index fallback
    if let Ok(req_idx) = query.parse::<usize>() {
        for (idx, dev, _) in &all {
            if *idx == req_idx {
                return Ok(dev.clone());
            }
        }
    }

    Err(AudioError::DeviceNotFound(query.to_owned()))
}

/// Select the best supported stream config: prefer 48 kHz, mono (or lowest channel count), F32.
fn pick_stream_config(device: &Device, is_input: bool) -> Result<(StreamConfig, SampleFormat), AudioError> {
    let default_cfg = if is_input {
        device.default_input_config()
    } else {
        device.default_output_config()
    }
    .map_err(|e| AudioError::Config(e.to_string()))?;

    let target_sr = SampleRate(AUDIO_FS_HZ);
    let mut best: Option<(StreamConfig, SampleFormat, i32)> = None;

    let try_ranges = |ranges: Vec<cpal::SupportedStreamConfigRange>| {
        let mut chosen: Option<(StreamConfig, SampleFormat, i32)> = None;
        for r in ranges {
            let sr = if r.min_sample_rate() <= target_sr && target_sr <= r.max_sample_rate() {
                target_sr
            } else {
                r.max_sample_rate()
            };
            let fmt = r.sample_format();
            if !matches!(fmt, SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16) {
                continue;
            }
            let ch = r.channels();
            let mut score = 0i32;
            if sr.0 == AUDIO_FS_HZ {
                score += 1000;
            }
            if fmt == SampleFormat::F32 {
                score += 200;
            } else if fmt == SampleFormat::I16 {
                score += 100;
            }
            if ch == 1 {
                score += 50;
            } else if ch == 2 {
                score += 30;
            }
            let cfg = r.with_sample_rate(sr).config();
            if chosen.as_ref().is_none_or(|c| score > c.2) {
                chosen = Some((cfg, fmt, score));
            }
        }
        chosen
    };

    if is_input {
        if let Ok(ranges) = device.supported_input_configs() {
            best = try_ranges(ranges.collect());
        }
    } else if let Ok(ranges) = device.supported_output_configs() {
        best = try_ranges(ranges.collect());
    }

    if let Some((cfg, fmt, _)) = best {
        return Ok((cfg, fmt));
    }
    let fmt = default_cfg.sample_format();
    Ok((default_cfg.config(), fmt))
}

/// Streaming Kaiser-windowed sinc resampler for non-48 kHz devices (e.g. 44.1 kHz <-> 48 kHz).
pub struct SincResampler {
    fs_in: u64,
    fs_out: u64,
    ratio_in_per_out: f64,
    cutoff: f64,
    half_taps: usize,
    beta: f64,
    inv_i0_beta: f64,
    hist: Vec<f64>,
    /// Exact rational input position: `hist_idx + phase_num / fs_out`, preventing float phase drift
    /// across chunk drains and long sessions.
    hist_idx: usize,
    phase_num: u64,
}

impl SincResampler {
    pub fn new(fs_in: u32, fs_out: u32) -> Self {
        let fs_in_u = (fs_in.max(1)) as u64;
        let fs_out_u = (fs_out.max(1)) as u64;
        let ratio = (fs_in_u as f64) / (fs_out_u as f64);
        let cutoff = if ratio > 1.0 { 0.92 / ratio } else { 0.92 };
        let beta = 6.5;
        Self {
            fs_in: fs_in_u,
            fs_out: fs_out_u,
            ratio_in_per_out: ratio,
            cutoff,
            half_taps: 16,
            beta,
            inv_i0_beta: 1.0 / bessel_i0(beta),
            hist: Vec::new(),
            hist_idx: 0,
            phase_num: 0,
        }
    }

    pub fn process(&mut self, input: &[f64]) -> Vec<f64> {
        if self.fs_in == self.fs_out {
            return input.to_vec();
        }
        if input.is_empty() {
            return Vec::new();
        }
        self.hist.extend_from_slice(input);
        let ht = self.half_taps as isize;
        let limit = (self.hist.len() as isize) - ht - 2;
        if limit <= 0 {
            return Vec::new();
        }
        let pos_f = (self.hist_idx as f64) + (self.phase_num as f64) / (self.fs_out as f64);
        let est_out = (((limit as f64) - pos_f) / self.ratio_in_per_out).max(0.0) as usize + 2;
        let mut out = Vec::with_capacity(est_out);
        while (self.hist_idx as isize) < limit {
            let center = self.hist_idx as isize;
            let frac = (self.phase_num as f64) / (self.fs_out as f64);
            let mut acc = 0.0_f64;
            let mut wsum = 0.0_f64;
            for k in -ht..=(ht + 1) {
                let idx = center + k;
                if idx >= 0 && (idx as usize) < self.hist.len() {
                    let x = (k as f64) - frac;
                    let u = x / (self.half_taps as f64);
                    if u.abs() <= 1.0 {
                        let win = bessel_i0(self.beta * (1.0 - u * u).max(0.0).sqrt())
                            * self.inv_i0_beta;
                        let h = self.cutoff * sinc_norm(self.cutoff * x) * win;
                        acc += self.hist[idx as usize] * h;
                        wsum += h;
                    }
                }
            }
            out.push(if wsum.abs() > 1e-9 { acc / wsum } else { acc });
            self.phase_num += self.fs_in;
            self.hist_idx += (self.phase_num / self.fs_out) as usize;
            self.phase_num %= self.fs_out;
        }
        let consumed = (self.hist_idx as isize - ht - 1).max(0) as usize;
        if consumed > 0 && consumed <= self.hist.len() {
            self.hist.drain(..consumed);
            self.hist_idx -= consumed;
        }
        out
    }

    pub fn resample_buffer(input: &[f64], fs_in: u32, fs_out: u32) -> Vec<f64> {
        if fs_in == fs_out || input.is_empty() {
            return input.to_vec();
        }
        let mut rs = Self::new(fs_in, fs_out);
        let mut padded = Vec::with_capacity(input.len() + 40);
        padded.extend_from_slice(&[0.0; 18]);
        padded.extend_from_slice(input);
        padded.extend_from_slice(&[0.0; 22]);
        rs.process(&padded)
    }
}

/// Configuration for [`SoundcardRigBackend`].
pub struct SoundcardConfig {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub ptt: Option<Arc<dyn PttDriver>>,
    pub ptt_lead_ms: f64,
    pub ptt_tail_ms: f64,
    pub tx_gain: f64,
    pub tx_timeout_sec: f64,
    pub narrow_slots_hz: Vec<f64>,
    pub manual_freq_hz: Option<f64>,
    pub busy_sensitivity: Option<BusySensitivitySettings>,
}

impl Default for SoundcardConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            ptt: None,
            ptt_lead_ms: 120.0,
            ptt_tail_ms: 120.0,
            tx_gain: 0.5,
            tx_timeout_sec: 25.0,
            narrow_slots_hz: Vec::new(),
            manual_freq_hz: None,
            busy_sensitivity: None,
        }
    }
}

struct RxBurstQueue {
    queue: Mutex<VecDeque<RxBurstPacket>>,
    cv: Condvar,
}

impl RxBurstQueue {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, pkt: RxBurstPacket) {
        let mut q = self.queue.lock().unwrap();
        if q.len() >= 32 {
            q.pop_front();
        }
        q.push_back(pkt);
        self.cv.notify_one();
    }

    fn pop_timeout(&self, timeout: Duration) -> Option<RxBurstPacket> {
        let mut q = self.queue.lock().unwrap();
        if let Some(p) = q.pop_front() {
            return Some(p);
        }
        let (mut q, _) = self.cv.wait_timeout(q, timeout).unwrap();
        q.pop_front()
    }
}

struct RxHealthState {
    input_overflows: AtomicU64,
    rx_queue_drops: AtomicU64,
    rx_scans_shed: AtomicU64,
    rx_backlog_blocks: AtomicUsize,
    shed_times: Mutex<VecDeque<Instant>>,
    reported: Mutex<RxReportState>,
}

struct RxReportState {
    counts: [u64; 3],
    times: [Option<Instant>; 3],
}

impl RxHealthState {
    fn new() -> Self {
        Self {
            input_overflows: AtomicU64::new(0),
            rx_queue_drops: AtomicU64::new(0),
            rx_scans_shed: AtomicU64::new(0),
            rx_backlog_blocks: AtomicUsize::new(0),
            shed_times: Mutex::new(VecDeque::new()),
            reported: Mutex::new(RxReportState {
                counts: [0; 3],
                times: [None; 3],
            }),
        }
    }

    fn note_backlog(&self, depth: usize) -> bool {
        self.rx_backlog_blocks.store(depth, Ordering::Relaxed);
        if depth < RX_SHED_BLOCKS {
            return false;
        }
        let total = self.rx_scans_shed.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        let cutoff = now
            .checked_sub(Duration::from_secs_f64(RX_SHED_RECENT_WINDOW_SEC))
            .unwrap_or(now);
        let mut times = self.shed_times.lock().unwrap();
        while times.front().is_some_and(|&t| t < cutoff) {
            times.pop_front();
        }
        times.push_back(now);
        drop(times);
        if total == 1 || total.is_multiple_of(100) {
            println!(
                "[ohf-rx] Backpressure: shedding idle preamble scans to drain RX backlog (depth={depth} x 50 ms, total_shed={total})"
            );
        }
        true
    }

    fn recent_sheds(&self) -> u64 {
        let now = Instant::now();
        let cutoff = now
            .checked_sub(Duration::from_secs_f64(RX_SHED_RECENT_WINDOW_SEC))
            .unwrap_or(now);
        let mut times = self.shed_times.lock().unwrap();
        while times.front().is_some_and(|&t| t < cutoff) {
            times.pop_front();
        }
        times.len() as u64
    }

    fn report_events(&self, on_warning: &Option<AudioWarningFn>) {
        let now = Instant::now();
        let kinds = [
            ("audio_overflow", self.input_overflows.load(Ordering::Relaxed), 1.0),
            ("rx_queue_overflow", self.rx_queue_drops.load(Ordering::Relaxed), 1.0),
            ("rx_scans_shed", self.rx_scans_shed.load(Ordering::Relaxed), 5.0),
        ];
        let mut rep = self.reported.lock().unwrap();
        for (i, (kind, count, min_gap)) in kinds.into_iter().enumerate() {
            let prev = rep.counts[i];
            if count == prev {
                continue;
            }
            if prev != 0 {
                if let Some(last_t) = rep.times[i] {
                    if now.duration_since(last_t).as_secs_f64() < min_gap {
                        continue;
                    }
                }
            }
            rep.counts[i] = count;
            rep.times[i] = Some(now);
            if kind == "audio_overflow" && (prev == 0 || count / 20 != prev / 20) {
                println!("[ohf-rx] WARNING: audio input overflow (count={count})");
            } else if kind == "rx_queue_overflow" && (prev == 0 || count / 20 != prev / 20) {
                println!(
                    "[ohf-rx] WARNING: RX audio backlog overflow — lost 50 ms audio block(s) (count={count})! CPU cannot keep up with RX scanning."
                );
            }
            if let Some(ref cb) = on_warning {
                let mut info = JsonMap::new();
                info.insert("count".into(), json!(count));
                info.insert("new".into(), json!(count - prev));
                info.insert(
                    "backlog_blocks".into(),
                    json!(self.rx_backlog_blocks.load(Ordering::Relaxed)),
                );
                cb(kind, info);
            }
        }
    }

    fn snapshot(&self) -> RxHealthSnapshot {
        RxHealthSnapshot {
            rx_audio_drops: self.input_overflows.load(Ordering::Relaxed)
                + self.rx_queue_drops.load(Ordering::Relaxed),
            rx_queue_depth: self.rx_backlog_blocks.load(Ordering::Relaxed) as u32,
            rx_scans_shed: self.rx_scans_shed.load(Ordering::Relaxed),
            rx_scans_shed_recent: self.recent_sheds(),
        }
    }
}

/// Cross-platform live 48 kHz soundcard backend powered by `cpal`.
pub struct SoundcardRigBackend {
    output_device: Device,
    ptt: Arc<PttWatchdog>,
    cat: CatPoller,
    ptt_lead_ms: f64,
    ptt_tail_ms: f64,
    tx_gain_bits: Arc<AtomicU64>,
    manual_freq_hz: Mutex<Option<f64>>,
    narrow_slots_hz: Vec<f32>,

    closed: Arc<AtomicBool>,
    tx_active: Arc<AtomicBool>,
    tx_abort: Arc<AtomicBool>,
    tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    last_tx_aborted: AtomicBool,
    last_tx_keyed: AtomicBool,
    tx_lock: Mutex<()>,

    detector: Arc<Mutex<MultiSlotBurstDetector>>,
    channel_busy_flag: Arc<AtomicBool>,
    burst_active_flag: Arc<AtomicBool>,

    rx_q: Arc<RxBurstQueue>,
    raw_rx_depth: Arc<AtomicUsize>,
    rx_health: Arc<RxHealthState>,
    levels: Arc<Mutex<(VecDeque<f64>, VecDeque<f64>)>>,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>>,

    in_stream_thread: Mutex<Option<JoinHandle<()>>>,
    proc_thread: Mutex<Option<JoinHandle<()>>>,
}

impl SoundcardRigBackend {
    pub fn open(cfg: SoundcardConfig) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let in_dev = resolve_device(&host, cfg.input_device.as_deref(), true)?;
        let out_dev = resolve_device(&host, cfg.output_device.as_deref(), false)?;
        let (in_cfg, in_fmt) = pick_stream_config(&in_dev, true)?;

        let closed = Arc::new(AtomicBool::new(false));
        let tx_active = Arc::new(AtomicBool::new(false));
        let tx_abort = Arc::new(AtomicBool::new(false));
        let tx_abort_cv = Arc::new((Mutex::new(()), Condvar::new()));

        let abort_wd = Arc::clone(&tx_abort);
        let cv_wd = Arc::clone(&tx_abort_cv);
        let raw_ptt = cfg.ptt.unwrap_or_else(|| Arc::new(VoxPtt));
        let ptt = Arc::new(
            PttWatchdog::new(
                raw_ptt,
                cfg.tx_timeout_sec,
                Some(Arc::new(move || {
                    abort_wd.store(true, Ordering::SeqCst);
                    let _g = cv_wd.0.lock().unwrap();
                    cv_wd.1.notify_all();
                })),
            )
            .map_err(|e| AudioError::Stream(format!("PTT watchdog could not start: {e}")))?,
        );
        let ptt_trait: Arc<dyn PttDriver> = ptt.clone();
        let cat = CatPoller::new(ptt_trait);

        let tx_gain = if cfg.tx_gain.is_finite() {
            cfg.tx_gain.clamp(0.05, 1.0)
        } else {
            0.5
        };
        let tx_gain_bits = Arc::new(AtomicU64::new(tx_gain.to_bits()));

        let detector = Arc::new(Mutex::new(MultiSlotBurstDetector::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &cfg.narrow_slots_hz,
            true,
            if cfg.narrow_slots_hz.is_empty() {
                0.25
            } else {
                0.35
            },
            cfg.busy_sensitivity,
        )));
        let channel_busy_flag = Arc::new(AtomicBool::new(false));
        let burst_active_flag = Arc::new(AtomicBool::new(false));

        let rx_q = Arc::new(RxBurstQueue::new());
        let (raw_tx, raw_rx) = mpsc::sync_channel::<Vec<f64>>(RX_QUEUE_CAPACITY);
        let raw_rx_depth = Arc::new(AtomicUsize::new(0));
        let rx_health = Arc::new(RxHealthState::new());
        let levels = Arc::new(Mutex::new((VecDeque::new(), VecDeque::new())));
        let on_audio_tap: Arc<Mutex<Option<AudioTapFn>>> = Arc::new(Mutex::new(None));
        let on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>> = Arc::new(Mutex::new(None));

        // Build input callback state
        let in_channels = in_cfg.channels as usize;
        let in_sr = in_cfg.sample_rate.0;

        let closed_c = Arc::clone(&closed);
        let tx_act_c = Arc::clone(&tx_active);
        let raw_tx_c = raw_tx;
        let depth_c = Arc::clone(&raw_rx_depth);
        let health_c = Arc::clone(&rx_health);
        let levels_c = Arc::clone(&levels);
        let tap_c = Arc::clone(&on_audio_tap);

        let make_callback_handler = move || {
            let mut accum: Vec<f64> = Vec::with_capacity(RX_BLOCK_SAMPLES * 2);
            let mut resampler = if in_sr != AUDIO_FS_HZ {
                Some(SincResampler::new(in_sr, AUDIO_FS_HZ))
            } else {
                None
            };

            move |mono_samples: &[f64]| {
                if closed_c.load(Ordering::Relaxed) || tx_act_c.load(Ordering::Relaxed) {
                    accum.clear();
                    return;
                }
                if let Some(ref mut rs) = resampler {
                    let converted = rs.process(mono_samples);
                    accum.extend_from_slice(&converted);
                } else {
                    accum.extend_from_slice(mono_samples);
                }
                while accum.len() >= RX_BLOCK_SAMPLES {
                    let blk: Vec<f64> = accum.drain(..RX_BLOCK_SAMPLES).collect();
                    if let Some(cb) = tap_c.lock().unwrap().clone() {
                        cb(&blk, false);
                    }
                    let mut pk = 0.0_f64;
                    let mut sum_sq = 0.0_f64;
                    for &s in &blk {
                        let a = s.abs();
                        if a > pk {
                            pk = a;
                        }
                        sum_sq += s * s;
                    }
                    let rm = (sum_sq / (blk.len() as f64)).sqrt();
                    {
                        let mut lv = levels_c.lock().unwrap();
                        lv.0.push_back(pk);
                        lv.1.push_back(rm);
                        if lv.0.len() > 12 {
                            lv.0.pop_front();
                            lv.1.pop_front();
                        }
                    }
                    match raw_tx_c.try_send(blk) {
                        Ok(()) => {
                            depth_c.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            health_c.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        };

        let health_err = Arc::clone(&rx_health);
        let err_cb = move |_err: cpal::StreamError| {
            health_err.input_overflows.fetch_add(1, Ordering::Relaxed);
        };

        // Own the cpal input `Stream` on its own dedicated thread so `Stream` is created, played,
        // and dropped on the exact same thread (satisfies WASAPI/CoreAudio/ALSA thread affinity
        // without needing any `unsafe impl Send/Sync`).
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let closed_in = Arc::clone(&closed);
        let cv_in = Arc::clone(&tx_abort_cv);
        let in_stream_thread = thread::Builder::new()
            .name("ohf-rig-in".into())
            .spawn(move || {
                let build_res = match in_fmt {
                    SampleFormat::F32 => {
                        let mut handle = make_callback_handler();
                        let mut mono = Vec::new();
                        in_dev.build_input_stream(
                            &in_cfg,
                            move |data: &[f32], _| {
                                mono.clear();
                                if in_channels <= 1 {
                                    mono.extend(data.iter().map(|&s| s as f64));
                                } else {
                                    let inv = 1.0 / (in_channels as f64);
                                    for frame in data.chunks_exact(in_channels) {
                                        let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                                        mono.push(sum * inv);
                                    }
                                }
                                handle(&mono);
                            },
                            err_cb,
                            None,
                        )
                    }
                    SampleFormat::I16 => {
                        let mut handle = make_callback_handler();
                        let mut mono = Vec::new();
                        in_dev.build_input_stream(
                            &in_cfg,
                            move |data: &[i16], _| {
                                mono.clear();
                                if in_channels <= 1 {
                                    mono.extend(data.iter().map(|&s| (s as f64) / 32768.0));
                                } else {
                                    let inv = 1.0 / ((in_channels as f64) * 32768.0);
                                    for frame in data.chunks_exact(in_channels) {
                                        let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                                        mono.push(sum * inv);
                                    }
                                }
                                handle(&mono);
                            },
                            err_cb,
                            None,
                        )
                    }
                    SampleFormat::U16 => {
                        let mut handle = make_callback_handler();
                        let mut mono = Vec::new();
                        in_dev.build_input_stream(
                            &in_cfg,
                            move |data: &[u16], _| {
                                mono.clear();
                                if in_channels <= 1 {
                                    mono.extend(
                                        data.iter().map(|&s| ((s as f64) - 32768.0) / 32768.0),
                                    );
                                } else {
                                    let inv = 1.0 / ((in_channels as f64) * 32768.0);
                                    for frame in data.chunks_exact(in_channels) {
                                        let sum: f64 =
                                            frame.iter().map(|&s| (s as f64) - 32768.0).sum();
                                        mono.push(sum * inv);
                                    }
                                }
                                handle(&mono);
                            },
                            err_cb,
                            None,
                        )
                    }
                    other => {
                        let _ = init_tx.send(Err(AudioError::Config(format!(
                            "unsupported input sample format: {other:?}"
                        ))));
                        return;
                    }
                };
                let stream = match build_res {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = init_tx.send(Err(AudioError::Stream(e.to_string())));
                        return;
                    }
                };
                if let Err(e) = stream.play() {
                    let _ = init_tx.send(Err(AudioError::Stream(e.to_string())));
                    return;
                }
                let _ = init_tx.send(Ok(()));
                let mut g = cv_in.0.lock().unwrap();
                while !closed_in.load(Ordering::Relaxed) {
                    let (ng, _) = cv_in.1.wait_timeout(g, Duration::from_millis(200)).unwrap();
                    g = ng;
                }
                drop(stream);
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        match init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                closed.store(true, Ordering::SeqCst);
                let _ = in_stream_thread.join();
                ptt.close();
                return Err(e);
            }
            Err(_) => {
                closed.store(true, Ordering::SeqCst);
                let _ = in_stream_thread.join();
                ptt.close();
                return Err(AudioError::Stream("input audio thread exited during init".into()));
            }
        }

        // Spawn RX DSP worker thread
        let closed_w = Arc::clone(&closed);
        let tx_act_w = Arc::clone(&tx_active);
        let det_w = Arc::clone(&detector);
        let busy_w = Arc::clone(&channel_busy_flag);
        let burst_w = Arc::clone(&burst_active_flag);
        let rx_q_w = Arc::clone(&rx_q);
        let depth_w = Arc::clone(&raw_rx_depth);
        let health_w = Arc::clone(&rx_health);
        let warn_w = Arc::clone(&on_audio_warning);

        let proc_thread = thread::Builder::new()
            .name("ohf-rig-rx".into())
            .spawn(move || {
                while !closed_w.load(Ordering::Relaxed) {
                    let warn_cb = warn_w.lock().unwrap().clone();
                    health_w.report_events(&warn_cb);
                    let blk = match raw_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(b) => {
                            let prev = depth_w.load(Ordering::Relaxed);
                            if prev > 0 {
                                depth_w.fetch_sub(1, Ordering::Relaxed);
                            }
                            b
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if tx_act_w.load(Ordering::Relaxed) {
                        let mut d = det_w.lock().unwrap();
                        d.reset();
                        busy_w.store(false, Ordering::Relaxed);
                        burst_w.store(false, Ordering::Relaxed);
                        continue;
                    }
                    let depth = depth_w.load(Ordering::Relaxed);
                    let shed = health_w.note_backlog(depth);
                    let pkts = {
                        let mut d = det_w.lock().unwrap();
                        let out = d.push(&blk, shed);
                        busy_w.store(d.is_channel_busy(), Ordering::Relaxed);
                        burst_w.store(d.is_burst_active(), Ordering::Relaxed);
                        out
                    };
                    for pkt in pkts {
                        rx_q_w.push(pkt);
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let narrow_slots_f32: Vec<f32> = if cfg.narrow_slots_hz.is_empty() {
            Vec::new()
        } else {
            cfg.narrow_slots_hz.iter().map(|&f| f as f32).collect()
        };

        Ok(Self {
            output_device: out_dev,
            ptt,
            cat,
            ptt_lead_ms: cfg.ptt_lead_ms,
            ptt_tail_ms: cfg.ptt_tail_ms,
            tx_gain_bits,
            manual_freq_hz: Mutex::new(cfg.manual_freq_hz.filter(|&f| f.is_finite() && f > 0.0)),
            narrow_slots_hz: narrow_slots_f32,
            closed,
            tx_active,
            tx_abort,
            tx_abort_cv,
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            last_tx_aborted: AtomicBool::new(false),
            last_tx_keyed: AtomicBool::new(false),
            tx_lock: Mutex::new(()),
            detector,
            channel_busy_flag,
            burst_active_flag,
            rx_q,
            raw_rx_depth,
            rx_health,
            levels,
            on_audio_tap,
            on_audio_warning,
            in_stream_thread: Mutex::new(Some(in_stream_thread)),
            proc_thread: Mutex::new(Some(proc_thread)),
        })
    }

    pub fn set_audio_tap(&self, tap: Option<AudioTapFn>) {
        *self.on_audio_tap.lock().unwrap() = tap;
    }

    pub fn set_audio_warning(&self, cb: Option<AudioWarningFn>) {
        *self.on_audio_warning.lock().unwrap() = cb;
    }

    fn wait_abortable(&self, dur: Duration) -> bool {
        if dur.is_zero() {
            return self.tx_abort.load(Ordering::SeqCst);
        }
        let deadline = Instant::now() + dur;
        let mut g = self.tx_abort_cv.0.lock().unwrap();
        while !self.tx_abort.load(Ordering::SeqCst) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (ng, _) = self.tx_abort_cv.1.wait_timeout(g, rem).unwrap();
            g = ng;
        }
        self.tx_abort.load(Ordering::SeqCst)
    }

    fn play_oneshot_buffer(&self, samples_48k: &[f64]) -> Result<(), AudioError> {
        let (out_cfg, out_fmt) = pick_stream_config(&self.output_device, false)?;
        let out_sr = out_cfg.sample_rate.0;
        let out_ch = out_cfg.channels as usize;
        let buf: Arc<Vec<f32>> = Arc::new(
            SincResampler::resample_buffer(samples_48k, AUDIO_FS_HZ, out_sr)
                .into_iter()
                .map(|v| v as f32)
                .collect(),
        );
        let pos = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let abort_c = Arc::clone(&self.tx_abort);
        let closed_c = Arc::clone(&self.closed);
        let cv_c = Arc::clone(&self.tx_abort_cv);

        let build_stream = || -> Result<Stream, cpal::BuildStreamError> {
            let err_cb = |_| {};
            match out_fmt {
                SampleFormat::F32 => {
                    let buf_c = Arc::clone(&buf);
                    let pos_c = Arc::clone(&pos);
                    let done_c = Arc::clone(&done);
                    let abort_cb = Arc::clone(&abort_c);
                    let closed_cb = Arc::clone(&closed_c);
                    let cv_cb = Arc::clone(&cv_c);
                    self.output_device.build_output_stream(
                        &out_cfg,
                        move |data: &mut [f32], _| {
                            let frames = data.len() / out_ch.max(1);
                            if abort_cb.load(Ordering::Relaxed)
                                || closed_cb.load(Ordering::Relaxed)
                                || done_c.load(Ordering::Relaxed)
                            {
                                data.fill(0.0);
                                if !done_c.swap(true, Ordering::SeqCst) {
                                    let _g = cv_cb.0.lock().unwrap();
                                    cv_cb.1.notify_all();
                                }
                                return;
                            }
                            let p0 = pos_c.load(Ordering::Relaxed);
                            let n = buf_c.len();
                            for f in 0..frames {
                                let s = if p0 + f < n { buf_c[p0 + f] } else { 0.0 };
                                for ch in 0..out_ch.max(1) {
                                    data[f * out_ch.max(1) + ch] = s;
                                }
                            }
                            let next = (p0 + frames).min(n);
                            pos_c.store(next, Ordering::Relaxed);
                            if next >= n && !done_c.swap(true, Ordering::SeqCst) {
                                let _g = cv_cb.0.lock().unwrap();
                                cv_cb.1.notify_all();
                            }
                        },
                        err_cb,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let buf_c = Arc::clone(&buf);
                    let pos_c = Arc::clone(&pos);
                    let done_c = Arc::clone(&done);
                    let abort_cb = Arc::clone(&abort_c);
                    let closed_cb = Arc::clone(&closed_c);
                    let cv_cb = Arc::clone(&cv_c);
                    self.output_device.build_output_stream(
                        &out_cfg,
                        move |data: &mut [i16], _| {
                            let frames = data.len() / out_ch.max(1);
                            if abort_cb.load(Ordering::Relaxed)
                                || closed_cb.load(Ordering::Relaxed)
                                || done_c.load(Ordering::Relaxed)
                            {
                                data.fill(0);
                                if !done_c.swap(true, Ordering::SeqCst) {
                                    let _g = cv_cb.0.lock().unwrap();
                                    cv_cb.1.notify_all();
                                }
                                return;
                            }
                            let p0 = pos_c.load(Ordering::Relaxed);
                            let n = buf_c.len();
                            for f in 0..frames {
                                let s = if p0 + f < n {
                                    (buf_c[p0 + f] * 32767.0).round().clamp(-32768.0, 32767.0) as i16
                                } else {
                                    0
                                };
                                for ch in 0..out_ch.max(1) {
                                    data[f * out_ch.max(1) + ch] = s;
                                }
                            }
                            let next = (p0 + frames).min(n);
                            pos_c.store(next, Ordering::Relaxed);
                            if next >= n && !done_c.swap(true, Ordering::SeqCst) {
                                let _g = cv_cb.0.lock().unwrap();
                                cv_cb.1.notify_all();
                            }
                        },
                        err_cb,
                        None,
                    )
                }
                SampleFormat::U16 => {
                    let buf_c = Arc::clone(&buf);
                    let pos_c = Arc::clone(&pos);
                    let done_c = Arc::clone(&done);
                    let abort_cb = Arc::clone(&abort_c);
                    let closed_cb = Arc::clone(&closed_c);
                    let cv_cb = Arc::clone(&cv_c);
                    self.output_device.build_output_stream(
                        &out_cfg,
                        move |data: &mut [u16], _| {
                            let frames = data.len() / out_ch.max(1);
                            if abort_cb.load(Ordering::Relaxed)
                                || closed_cb.load(Ordering::Relaxed)
                                || done_c.load(Ordering::Relaxed)
                            {
                                data.fill(32768);
                                if !done_c.swap(true, Ordering::SeqCst) {
                                    let _g = cv_cb.0.lock().unwrap();
                                    cv_cb.1.notify_all();
                                }
                                return;
                            }
                            let p0 = pos_c.load(Ordering::Relaxed);
                            let n = buf_c.len();
                            for f in 0..frames {
                                let s = if p0 + f < n {
                                    ((buf_c[p0 + f] * 32767.0) + 32768.0)
                                        .round()
                                        .clamp(0.0, 65535.0) as u16
                                } else {
                                    32768
                                };
                                for ch in 0..out_ch.max(1) {
                                    data[f * out_ch.max(1) + ch] = s;
                                }
                            }
                            let next = (p0 + frames).min(n);
                            pos_c.store(next, Ordering::Relaxed);
                            if next >= n && !done_c.swap(true, Ordering::SeqCst) {
                                let _g = cv_cb.0.lock().unwrap();
                                cv_cb.1.notify_all();
                            }
                        },
                        err_cb,
                        None,
                    )
                }
                _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
            }
        };

        let stream = build_stream().map_err(|e| AudioError::Stream(e.to_string()))?;
        stream.play().map_err(|e| AudioError::Stream(e.to_string()))?;

        let hard_deadline = Instant::now()
            + Duration::from_secs_f64((buf.len() as f64) / (out_sr as f64) + 3.0);
        let mut g = self.tx_abort_cv.0.lock().unwrap();
        while !done.load(Ordering::SeqCst) && !self.tx_abort.load(Ordering::SeqCst) {
            let Some(rem) = hard_deadline.checked_duration_since(Instant::now()) else {
                println!("[ohf-tx] WARNING: TX OutputStream wait timed out; forcing clean TX recovery.");
                break;
            };
            let (ng, _) = self
                .tx_abort_cv
                .1
                .wait_timeout(g, rem.min(Duration::from_millis(50)))
                .unwrap();
            g = ng;
        }
        drop(g);
        drop(stream);
        Ok(())
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        {
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        if self.tx_active.load(Ordering::SeqCst) {
            self.abort_tx();
        }
        if let Some(h) = self.in_stream_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        self.ptt.close();
        if let Some(h) = self.proc_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for SoundcardRigBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl L2RigBackend for SoundcardRigBackend {
    fn rx_turnaround_guard(&self) -> Duration {
        // Peer rigs hold PTT + RX-mute for 250 ms tail_n + 180 ms ptt_tail + 80 ms post-PTT
        // (~510 ms + OS buffer drain). Waiting 380 ms from burst-end (+ 120 ms ptt_lead +
        // 100 ms lead_n = 600 ms total, overlapping with LDPC encode) ensures reply preambles
        // never clip into the peer's unkeying window.
        Duration::from_millis(380)
    }

    fn post_sack_yield(&self) -> Duration {
        // After SACKing a non-FIN DATA_BURST or sending a HARQ NACK, yield briefly so the peer's
        // next burst starts cleanly and engages BUSY LBT rather than colliding head-on with our
        // own queued chat/data.
        Duration::from_millis(1800)
    }

    fn transmit(&self, _baseband_iq: &[Complex64], usb_audio: &[f64]) {
        {
            let _g = self.tx_lock.lock().unwrap();
            self.tx_active.store(true, Ordering::SeqCst);
            if self.tx_stopped.load(Ordering::SeqCst) {
                self.tx_abort.store(true, Ordering::SeqCst);
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            } else {
                self.tx_abort.store(false, Ordering::SeqCst);
                self.last_tx_aborted.store(false, Ordering::SeqCst);
            }
        }
        let wd_before = self.ptt.trip_count();
        let mut ptt_attempted = false;
        self.last_tx_keyed.store(false, Ordering::SeqCst);

        {
            self.detector.lock().unwrap().reset();
            self.channel_busy_flag.store(false, Ordering::Relaxed);
            self.burst_active_flag.store(false, Ordering::Relaxed);
        }

        let gain = self.get_tx_gain();
        let lead_n = (0.10 * (AUDIO_FS_HZ as f64)) as usize;
        let tail_n = (0.25 * (AUDIO_FS_HZ as f64)) as usize;
        let mut out = Vec::with_capacity(lead_n + usb_audio.len() + tail_n);
        out.resize(lead_n, 0.0);
        for &s in usb_audio {
            out.push((s * gain).clamp(-0.99, 0.99));
        }
        out.resize(out.len() + tail_n, 0.0);

        let can_key = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
                false
            } else {
                ptt_attempted = true;
                self.last_tx_keyed.store(true, Ordering::SeqCst);
                let _ = self.ptt.set_ptt(true);
                true
            }
        };

        if can_key {
            if self.ptt_lead_ms > 0.0 {
                self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
            }
            if !self.tx_abort.load(Ordering::SeqCst) {
                if let Some(cb) = self.on_audio_tap.lock().unwrap().clone() {
                    cb(&out, true);
                }
                if let Err(e) = self.play_oneshot_buffer(&out) {
                    eprintln!("[ohf-tx] Output audio error: {e}");
                }
            }
            if !self.tx_abort.load(Ordering::SeqCst) {
                let tail_ms = self.ptt_tail_ms.max(180.0);
                self.wait_abortable(Duration::from_secs_f64(tail_ms / 1000.0));
            }
        }

        if self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
        if ptt_attempted {
            let _ = self.ptt.set_ptt(false);
            thread::sleep(Duration::from_millis(80));
        }
        {
            self.detector.lock().unwrap().reset();
            self.channel_busy_flag.store(false, Ordering::Relaxed);
            self.burst_active_flag.store(false, Ordering::Relaxed);
        }
        self.tx_active.store(false, Ordering::SeqCst);
    }

    fn transmit_continuous(&self, loop_audio: &[f64], max_sec: f64) -> ContinuousTxResult {
        if loop_audio.is_empty() {
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }
        let limit = max_sec.min(self.get_tx_timeout_sec()).max(0.2);
        {
            let _g = self.tx_lock.lock().unwrap();
            self.tx_active.store(true, Ordering::SeqCst);
            if self.tx_stopped.load(Ordering::SeqCst) {
                self.tx_abort.store(true, Ordering::SeqCst);
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            } else {
                self.tx_abort.store(false, Ordering::SeqCst);
                self.last_tx_aborted.store(false, Ordering::SeqCst);
            }
        }
        let wd_before = self.ptt.trip_count();
        self.last_tx_keyed.store(false, Ordering::SeqCst);
        self.detector.lock().unwrap().reset();

        let ptt_attempted = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
                false
            } else {
                self.last_tx_keyed.store(true, Ordering::SeqCst);
                let _ = self.ptt.set_ptt(true);
                true
            }
        };

        if !ptt_attempted {
            self.tx_active.store(false, Ordering::SeqCst);
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }

        let t0 = Instant::now();
        let mut timed_out = false;
        if self.ptt_lead_ms > 0.0 {
            self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
        }

        if !self.tx_abort.load(Ordering::SeqCst) {
            if let Ok((out_cfg, out_fmt)) = pick_stream_config(&self.output_device, false) {
                let out_sr = out_cfg.sample_rate.0;
                let out_ch = out_cfg.channels as usize;
                let base = Arc::new(SincResampler::resample_buffer(loop_audio, AUDIO_FS_HZ, out_sr));
                let pos = Arc::new(AtomicUsize::new(0));
                let lead_left = Arc::new(AtomicUsize::new((0.04 * (out_sr as f64)) as usize));
                let prev_gain = Arc::new(Mutex::new(self.get_tx_gain()));
                let gain_bits = Arc::clone(&self.tx_gain_bits);
                let abort_c = Arc::clone(&self.tx_abort);
                let closed_c = Arc::clone(&self.closed);
                let tap_c = Arc::clone(&self.on_audio_tap);
                let deadline = t0 + Duration::from_secs_f64(limit);
                let timed_out_flag = Arc::new(AtomicBool::new(false));
                let to_c = Arc::clone(&timed_out_flag);
                let cv_c = Arc::clone(&self.tx_abort_cv);

                let stream_res = match out_fmt {
                    SampleFormat::F32 => {
                        let base_c = Arc::clone(&base);
                        let pos_c = Arc::clone(&pos);
                        let lead_c = Arc::clone(&lead_left);
                        let pg_c = Arc::clone(&prev_gain);
                        let gb_c = Arc::clone(&gain_bits);
                        let ab_c = Arc::clone(&abort_c);
                        let cl_c = Arc::clone(&closed_c);
                        let tp_c = Arc::clone(&tap_c);
                        let to_cb = Arc::clone(&to_c);
                        let cv_cb = Arc::clone(&cv_c);
                        let mut tap_buf = Vec::new();
                        self.output_device.build_output_stream(
                            &out_cfg,
                            move |data: &mut [f32], _| {
                                let frames = data.len() / out_ch.max(1);
                                if ab_c.load(Ordering::Relaxed) || cl_c.load(Ordering::Relaxed) {
                                    data.fill(0.0);
                                    return;
                                }
                                if Instant::now() >= deadline {
                                    to_cb.store(true, Ordering::SeqCst);
                                    data.fill(0.0);
                                    let _g = cv_cb.0.lock().unwrap();
                                    cv_cb.1.notify_all();
                                    return;
                                }
                                let ll = lead_c.load(Ordering::Relaxed);
                                if ll >= frames {
                                    lead_c.store(ll - frames, Ordering::Relaxed);
                                    data.fill(0.0);
                                    return;
                                }
                                let target_g = f64::from_bits(gb_c.load(Ordering::Relaxed));
                                let mut pg = pg_c.lock().unwrap();
                                let start_g = *pg;
                                *pg = target_g;
                                drop(pg);

                                let mut p = pos_c.load(Ordering::Relaxed);
                                let denom = (frames.saturating_sub(ll).saturating_sub(1)).max(1) as f64;
                                tap_buf.clear();
                                for f in 0..frames {
                                    let s = if f < ll {
                                        0.0
                                    } else {
                                        let raw = base_c[p];
                                        p = (p + 1) % base_c.len();
                                        let frac = ((f - ll) as f64) / denom;
                                        let g = start_g + (target_g - start_g) * frac;
                                        (raw * g).clamp(-0.99, 0.99)
                                    };
                                    tap_buf.push(s);
                                    for ch in 0..out_ch.max(1) {
                                        data[f * out_ch.max(1) + ch] = s as f32;
                                    }
                                }
                                lead_c.store(0, Ordering::Relaxed);
                                pos_c.store(p, Ordering::Relaxed);
                                if let Some(cb) = tp_c.lock().unwrap().clone() {
                                    cb(&tap_buf, true);
                                }
                            },
                            |_| {},
                            None,
                        )
                    }
                    _ => {
                        let base_c = Arc::clone(&base);
                        let pos_c = Arc::clone(&pos);
                        let lead_c = Arc::clone(&lead_left);
                        let pg_c = Arc::clone(&prev_gain);
                        let gb_c = Arc::clone(&gain_bits);
                        let ab_c = Arc::clone(&abort_c);
                        let cl_c = Arc::clone(&closed_c);
                        let tp_c = Arc::clone(&tap_c);
                        let to_cb = Arc::clone(&to_c);
                        let cv_cb = Arc::clone(&cv_c);
                        let mut tap_buf = Vec::new();
                        self.output_device.build_output_stream(
                            &out_cfg,
                            move |data: &mut [i16], _| {
                                let frames = data.len() / out_ch.max(1);
                                if ab_c.load(Ordering::Relaxed) || cl_c.load(Ordering::Relaxed) {
                                    data.fill(0);
                                    return;
                                }
                                if Instant::now() >= deadline {
                                    to_cb.store(true, Ordering::SeqCst);
                                    data.fill(0);
                                    let _g = cv_cb.0.lock().unwrap();
                                    cv_cb.1.notify_all();
                                    return;
                                }
                                let ll = lead_c.load(Ordering::Relaxed);
                                if ll >= frames {
                                    lead_c.store(ll - frames, Ordering::Relaxed);
                                    data.fill(0);
                                    return;
                                }
                                let target_g = f64::from_bits(gb_c.load(Ordering::Relaxed));
                                let mut pg = pg_c.lock().unwrap();
                                let start_g = *pg;
                                *pg = target_g;
                                drop(pg);
                                let mut p = pos_c.load(Ordering::Relaxed);
                                let denom = (frames.saturating_sub(ll).saturating_sub(1)).max(1) as f64;
                                tap_buf.clear();
                                for f in 0..frames {
                                    let s = if f < ll {
                                        0.0
                                    } else {
                                        let raw = base_c[p];
                                        p = (p + 1) % base_c.len();
                                        let frac = ((f - ll) as f64) / denom;
                                        let g = start_g + (target_g - start_g) * frac;
                                        (raw * g).clamp(-0.99, 0.99)
                                    };
                                    tap_buf.push(s);
                                    let q = (s * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
                                    for ch in 0..out_ch.max(1) {
                                        data[f * out_ch.max(1) + ch] = q;
                                    }
                                }
                                lead_c.store(0, Ordering::Relaxed);
                                pos_c.store(p, Ordering::Relaxed);
                                if let Some(cb) = tp_c.lock().unwrap().clone() {
                                    cb(&tap_buf, true);
                                }
                            },
                            |_| {},
                            None,
                        )
                    }
                };

                if let Ok(stream) = stream_res {
                    if stream.play().is_ok() {
                        let mut g = self.tx_abort_cv.0.lock().unwrap();
                        while !self.tx_abort.load(Ordering::SeqCst)
                            && !timed_out_flag.load(Ordering::SeqCst)
                        {
                            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                                timed_out_flag.store(true, Ordering::SeqCst);
                                break;
                            };
                            let (ng, _) = self
                                .tx_abort_cv
                                .1
                                .wait_timeout(g, rem.min(Duration::from_millis(50)))
                                .unwrap();
                            g = ng;
                        }
                        drop(g);
                        timed_out = timed_out_flag.load(Ordering::SeqCst);
                    }
                    drop(stream);
                }
            }
        }

        let aborted = self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before;
        if aborted {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
        let _ = self.ptt.set_ptt(false);
        thread::sleep(Duration::from_millis(80));
        self.detector.lock().unwrap().reset();
        self.channel_busy_flag.store(false, Ordering::Relaxed);
        self.burst_active_flag.store(false, Ordering::Relaxed);
        self.tx_active.store(false, Ordering::SeqCst);

        ContinuousTxResult {
            keyed: true,
            aborted,
            elapsed_sec: ((t0.elapsed().as_secs_f64() * 1000.0).round()) / 1000.0,
            timed_out,
        }
    }

    fn receive(&self, timeout: Duration) -> Option<RxBurstPacket> {
        self.rx_q.pop_timeout(timeout)
    }

    fn is_channel_busy(&self) -> bool {
        self.channel_busy_flag.load(Ordering::Relaxed)
    }

    fn is_burst_active(&self) -> bool {
        self.burst_active_flag.load(Ordering::Relaxed)
    }

    fn is_tx_active(&self) -> bool {
        self.tx_active.load(Ordering::SeqCst)
    }

    fn was_tx_aborted(&self) -> bool {
        self.last_tx_aborted.load(Ordering::SeqCst)
    }

    fn was_tx_keyed(&self) -> bool {
        self.last_tx_keyed.load(Ordering::SeqCst)
    }

    fn abort_tx(&self) {
        self.last_tx_aborted.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        {
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        let _ = self.ptt.set_ptt(false);
    }

    fn stop_tx(&self) {
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.abort_tx();
    }

    fn clear_tx_stop(&self) {
        self.tx_stopped.store(false, Ordering::SeqCst);
        self.last_tx_aborted.store(false, Ordering::SeqCst);
        self.tx_abort.store(false, Ordering::SeqCst);
    }

    fn set_tx_inhibit(&self, enabled: bool) {
        self.tx_inhibit.store(enabled, Ordering::SeqCst);
        if enabled {
            self.tx_abort.store(true, Ordering::SeqCst);
            let _g = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
    }

    fn notify_peer_frame_decoded(&self) {
        let mut d = self.detector.lock().unwrap();
        d.clear_busy_hang();
        self.channel_busy_flag.store(false, Ordering::Relaxed);
    }

    fn get_dial_freq_hz(&self) -> Option<f64> {
        let cat_f = self.cat.refresh(self.tx_active.load(Ordering::Relaxed));
        cat_f.or_else(|| *self.manual_freq_hz.lock().unwrap())
    }

    fn cached_dial_freq_hz(&self) -> Option<f64> {
        self.cat
            .cached_freq_hz()
            .or_else(|| *self.manual_freq_hz.lock().unwrap())
    }

    fn set_manual_freq_hz(&self, freq_hz: Option<f64>) {
        let valid = freq_hz.filter(|&f| f.is_finite() && f > 0.0);
        *self.manual_freq_hz.lock().unwrap() = valid;
    }

    fn set_dial_freq_hz(&self, freq_hz: f64) -> (bool, String) {
        if !freq_hz.is_finite() || !(100_000.0..=1_500_000_000.0).contains(&freq_hz) {
            return (
                false,
                format!("Frequency {freq_hz} Hz is outside valid 0.1-1500 MHz range"),
            );
        }
        if self.tx_active.load(Ordering::SeqCst) {
            return (false, "Cannot QSY while transmitting".to_owned());
        }
        if self.ptt.supports_cat() {
            if self.cat.set_freq(freq_hz, false) {
                return (true, "cat".to_owned());
            }
            return (
                false,
                "CAT QSY failed (check transceiver CAT connection)".to_owned(),
            );
        }
        *self.manual_freq_hz.lock().unwrap() = Some(freq_hz);
        (true, "manual".to_owned())
    }

    fn has_live_cat_freq(&self) -> bool {
        self.cat.refresh(self.tx_active.load(Ordering::Relaxed)).is_some()
    }

    fn get_tx_gain(&self) -> f64 {
        f64::from_bits(self.tx_gain_bits.load(Ordering::Relaxed))
    }

    fn set_tx_gain(&self, gain: f64) -> f64 {
        if !gain.is_finite() {
            return self.get_tx_gain();
        }
        let clamped = gain.clamp(0.05, 1.0);
        self.tx_gain_bits.store(clamped.to_bits(), Ordering::Relaxed);
        clamped
    }

    fn get_tx_timeout_sec(&self) -> f64 {
        self.ptt.max_tx_sec()
    }

    fn reset_busy_baseline(&self, band: Option<&str>) {
        let mut d = self.detector.lock().unwrap();
        let b = band.unwrap_or(UNKNOWN_BAND);
        d.busy_detector.request_band_context(Some(b), false);
        d.busy_detector.request_adaptive_reset();
    }

    fn request_busy_band_context(&self, band: &str, initial: bool) {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector.request_band_context(Some(band), initial);
    }

    fn request_busy_sensitivity(
        &self,
        offset_db: f64,
        votes_needed: usize,
        votes_window: usize,
    ) -> bool {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector
            .request_sensitivity(offset_db, votes_needed, votes_window);
        true
    }

    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        self.narrow_slots_hz.clone()
    }

    fn cat_status(&self) -> CatStatusSnapshot {
        self.cat.status()
    }

    fn rx_health(&self) -> RxHealthSnapshot {
        let mut snap = self.rx_health.snapshot();
        snap.rx_queue_depth = self.raw_rx_depth.load(Ordering::Relaxed) as u32;
        snap
    }

    fn busy_levels(&self) -> BusyLevelsSnapshot {
        let d = self.detector.lock().unwrap();
        d.busy_detector.busy_levels_snapshot()
    }

    fn take_busy_period_stats(&self) -> Option<JsonValue> {
        let mut d = self.detector.lock().unwrap();
        Some(d.busy_detector.take_period_stats())
    }

    fn test_ptt(&self, duration_ms: u16) -> bool {
        if self.tx_active.load(Ordering::SeqCst)
            || self.tx_inhibit.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
        {
            return false;
        }
        let dur = Duration::from_millis((duration_ms as u64).clamp(100, 1000));
        self.tx_abort.store(false, Ordering::SeqCst);
        self.tx_active.store(true, Ordering::SeqCst);
        let keyed = {
            let _g = self.tx_lock.lock().unwrap();
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                false
            } else {
                self.ptt.set_ptt(true).unwrap_or(false)
            }
        };
        if keyed {
            self.wait_abortable(dur);
        }
        let _ = self.ptt.set_ptt(false);
        self.tx_active.store(false, Ordering::SeqCst);
        keyed && !self.tx_abort.load(Ordering::SeqCst)
    }

    fn probe_rx_level(&self, duration: Duration) -> Option<(f64, f64)> {
        thread::sleep(duration.max(Duration::from_millis(150)));
        let lv = self.levels.lock().unwrap();
        if lv.0.is_empty() {
            return Some((0.0, 0.0));
        }
        let pk = lv
            .0
            .iter()
            .copied()
            .fold(0.0_f64, |acc, v| acc.max(v));
        let rm = lv.1.iter().sum::<f64>() / (lv.1.len() as f64);
        Some((pk, rm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    fn sine_wave(fs: u32, freq_hz: f64, n_samples: usize) -> Vec<f64> {
        (0..n_samples)
            .map(|i| (TAU * freq_hz * (i as f64) / (fs as f64)).sin())
            .collect()
    }

    fn measure_tone_hz(samples: &[f64], fs: u32) -> f64 {
        // Rising zero-crossing count over interior steady-state region
        let skip = samples.len() / 5;
        let slice = &samples[skip..samples.len() - skip];
        let mut crossings = Vec::new();
        for i in 1..slice.len() {
            if slice[i - 1] <= 0.0 && slice[i] > 0.0 {
                let frac = -slice[i - 1] / (slice[i] - slice[i - 1]);
                crossings.push((i - 1) as f64 + frac);
            }
        }
        assert!(crossings.len() >= 10, "too few zero crossings: {}", crossings.len());
        let span = crossings.last().unwrap() - crossings.first().unwrap();
        let cycles = (crossings.len() - 1) as f64;
        (cycles / span) * (fs as f64)
    }

    fn steady_rms(samples: &[f64]) -> f64 {
        let skip = samples.len() / 5;
        let slice = &samples[skip..samples.len() - skip];
        let mean_sq = slice.iter().map(|&x| x * x).sum::<f64>() / (slice.len() as f64);
        mean_sq.sqrt()
    }

    #[test]
    fn sinc_resampler_identity_empty_upsample_downsample_and_streaming() {
        // 1. Identity (48k -> 48k) returns exact input
        let mut id = SincResampler::new(48_000, 48_000);
        let inp = vec![0.1, -0.25, 0.5, -0.75];
        assert_eq!(id.process(&inp), inp);
        assert!(id.process(&[]).is_empty());

        // 2. Upsample 44.1 kHz -> 48 kHz preserves 1 kHz sine tone frequency and RMS
        let tone_44k = sine_wave(44_100, 1000.0, 4410); // 100 ms
        let mut up = SincResampler::new(44_100, 48_000);
        assert!(up.process(&[]).is_empty());
        let out_up = up.process(&tone_44k);
        assert!(
            (out_up.len() as isize - 4800).abs() < 40,
            "unexpected upsampled length: {}",
            out_up.len()
        );
        let freq_up = measure_tone_hz(&out_up, 48_000);
        assert!(
            (freq_up - 1000.0).abs() < 2.0,
            "upsampled tone freq {freq_up:.2} Hz != 1000 Hz"
        );
        let rms_up = steady_rms(&out_up);
        assert!(
            (rms_up - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "upsampled RMS {rms_up:.4} drifted from 1/sqrt(2)"
        );

        // 3. Streaming chunk-by-chunk matches single-shot bit-for-bit
        let mut up_stream = SincResampler::new(44_100, 48_000);
        let mut out_stream = Vec::new();
        for chunk in tone_44k.chunks(257) {
            out_stream.extend(up_stream.process(chunk));
        }
        assert_eq!(out_stream.len(), out_up.len());
        let max_diff = out_stream
            .iter()
            .zip(&out_up)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f64, f64::max);
        assert!(max_diff < 1e-12, "streaming diverged from single-shot by {max_diff}");

        // 4. Downsample 96 kHz -> 48 kHz preserves 1.5 kHz sine tone frequency and RMS
        let tone_96k = sine_wave(96_000, 1500.0, 9600); // 100 ms
        let mut down = SincResampler::new(96_000, 48_000);
        let out_down = down.process(&tone_96k);
        assert!(
            (out_down.len() as isize - 4800).abs() < 40,
            "unexpected downsampled length: {}",
            out_down.len()
        );
        let freq_down = measure_tone_hz(&out_down, 48_000);
        assert!(
            (freq_down - 1500.0).abs() < 2.0,
            "downsampled tone freq {freq_down:.2} Hz != 1500 Hz"
        );
        let rms_down = steady_rms(&out_down);
        assert!(
            (rms_down - std::f64::consts::FRAC_1_SQRT_2).abs() < 0.02,
            "downsampled RMS {rms_down:.4} drifted from 1/sqrt(2)"
        );
    }
}
