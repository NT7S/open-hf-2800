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
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{Device, Host, SampleFormat, SampleRate, Stream, StreamConfig};
use num_complex::Complex64;
use ohf_l2::{
    burst_overlaps_session, BusyLevelsSnapshot, BusySensitivitySettings, CatStatusSnapshot,
    ContinuousTxResult, L2RigBackend, RxBurstPacket, RxHealthSnapshot, RxProbeResult,
};
use ohf_phy::filters::{bessel_i0, sinc_norm};
use ohf_phy::simd::dot_f64;
use ohf_proto::{AudioDeviceInfo, AUDIO_FS_HZ, USB_CARRIER_HZ};
use serde_json::{json, Map as JsonMap, Value as JsonValue};
use thiserror::Error;

use crate::busy::UNKNOWN_BAND;
use crate::detector::MultiSlotBurstDetector;
use crate::ptt::{CatPoller, PttDriver, PttWatchdog, VoxPtt};
use crate::{AudioTapFn, AudioWarningFn};

const RX_BLOCK_SAMPLES: usize = (AUDIO_FS_HZ as usize) / 20; // 2400 samples = 50 ms
const RX_QUEUE_CAPACITY: usize = 256;
/// Blocks buffered for the RX audio tap (waterfall + OHFD) worker, independent of the detector
/// queue so a detector backlog never drops tap audio (PR #97 review). 256 x 50 ms = 12.8 s.
const RX_TAP_QUEUE_CAPACITY: usize = 256;
const RX_SHED_BLOCKS: usize = 12; // ~600 ms backlog
const RX_SHED_RECENT_WINDOW_SEC: f64 = 30.0;
const RX_STALL_TIMEOUT_MS: u64 = 2_500;
const RX_REOPEN_BASE_COOLDOWN_MS: u64 = 3_000;
const RX_REOPEN_MAX_COOLDOWN_MS: u64 = 15_000;
const RX_SILENT_WARN_MS: u64 = 5_000;
/// Flat digital silence threshold (`1e-5` ≈ `-100 dBFS`, ~0.3 LSB on 16-bit PCM).
const RX_SILENT_PEAK_THRESH: f64 = 1e-5;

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

struct RawProbedDevice {
    index: u32,
    name: String,
    hostapi: String,
    in_sr: Option<u32>,
    out_sr: Option<u32>,
    default_in: bool,
    default_out: bool,
}

fn build_device_lists_from_raw(
    raw: Vec<RawProbedDevice>,
) -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) {
    let make_ids = |is_input: bool| -> BTreeMap<u32, String> {
        let mut cands: Vec<(u32, String)> = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for d in &raw {
            if (is_input && d.in_sr.is_none()) || (!is_input && d.out_sr.is_none()) {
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
        if let (Some(id), Some(sr)) = (in_ids.get(&d.index), d.in_sr) {
            inputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_in,
                sample_rates: vec![sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
        if let (Some(id), Some(sr)) = (out_ids.get(&d.index), d.out_sr) {
            outputs.push(AudioDeviceInfo {
                id: id.clone(),
                name: d.name.clone(),
                is_default: d.default_out,
                sample_rates: vec![sr],
                hostapi: (!d.hostapi.is_empty()).then(|| d.hostapi.clone()),
                index: Some(d.index),
            });
        }
    }
    (inputs, outputs)
}

/// Enumerate all available input & output audio devices with stable `"<name>, <host API>"` IDs.
pub fn probe_audio_devices() -> Result<(Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>), AudioError> {
    let host = cpal::default_host();
    let api = host_api_label(&host);

    let default_in_name = host.default_input_device().and_then(|d| d.name().ok());
    let default_out_name = host.default_output_device().and_then(|d| d.name().ok());

    let mut raw: Vec<RawProbedDevice> = Vec::new();
    let devices = host
        .devices()
        .map_err(|e| AudioError::Host(e.to_string()))?;
    for (idx, dev) in devices.enumerate() {
        let name = dev.name().unwrap_or_else(|_| format!("dev-{idx}"));
        let in_sr = probe_device_direction_sr(&dev, true);
        let out_sr = probe_device_direction_sr(&dev, false);
        if in_sr.is_none() && out_sr.is_none() {
            continue;
        }
        let default_in = in_sr.is_some() && default_in_name.as_deref() == Some(name.as_str());
        let default_out = out_sr.is_some() && default_out_name.as_deref() == Some(name.as_str());
        raw.push(RawProbedDevice {
            index: idx as u32,
            name,
            hostapi: api.clone(),
            in_sr,
            out_sr,
            default_in,
            default_out,
        });
    }

    #[cfg(target_os = "linux")]
    let (mut inputs, mut outputs) = build_device_lists_from_raw(raw);
    #[cfg(not(target_os = "linux"))]
    let (inputs, outputs) = build_device_lists_from_raw(raw);

    #[cfg(target_os = "linux")]
    {
        let has_pipewire_alsa = inputs.iter().any(|d| d.name == "pipewire")
            || outputs.iter().any(|d| d.name == "pipewire");
        if has_pipewire_alsa {
            let pw_nodes = crate::pipewire::query_pipewire_nodes();
            if !pw_nodes.is_empty() {
                let (mut pw_in, mut pw_out) = crate::pipewire::nodes_to_device_infos(&pw_nodes);
                pw_in.append(&mut inputs);
                pw_out.append(&mut outputs);
                inputs = pw_in;
                outputs = pw_out;
            }
        }
    }

    Ok((inputs, outputs))
}

enum AudioTarget {
    Cpal(Device),
    #[cfg(target_os = "linux")]
    AlsaDirect {
        pcm_name: String,
    },
}

fn resolve_audio_target(
    host: &Host,
    selector: Option<&str>,
    is_input: bool,
) -> Result<AudioTarget, AudioError> {
    // Tests only: open a raw ALSA PCM by name (e.g. `alsa-pcm:null`, which needs no hardware and
    // is not listed by cpal) through the same direct-ALSA path used for PipeWire nodes and
    // explicit ALSA PCM selectors.
    #[cfg(all(test, target_os = "linux"))]
    if let Some(pcm) = selector.and_then(|q| q.trim().strip_prefix("alsa-pcm:")) {
        return Ok(AudioTarget::AlsaDirect { pcm_name: pcm.to_owned() });
    }
    #[cfg(all(test, not(target_os = "linux")))]
    if selector.and_then(|q| q.trim().strip_prefix("alsa-pcm:")).is_some() {
        return Err(AudioError::DeviceNotFound(
            "alsa-pcm: test selector is Linux-only".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    if let Some(q) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        if crate::pipewire::selector_may_be_pipewire(q) {
            let pw_nodes = crate::pipewire::query_pipewire_nodes();
            match crate::pipewire::resolve_pipewire_selector(q, &pw_nodes, is_input) {
                crate::pipewire::PipeWireMatch::Node(node) => {
                    let pcm_name = crate::pipewire::format_alsa_pipewire_pcm(&node.node_name)?;
                    return Ok(AudioTarget::AlsaDirect { pcm_name });
                }
                crate::pipewire::PipeWireMatch::ExplicitNotFound(msg)
                | crate::pipewire::PipeWireMatch::Ambiguous(msg) => {
                    return Err(AudioError::DeviceNotFound(msg));
                }
                crate::pipewire::PipeWireMatch::NotPipeWire => {}
            }
        }
        // `cpal 0.16` enumerates ALSA cards by long name and opens `plughw:<card>` (device 0),
        // dropping ALSA hint PCM names (`hw:CODEC,0`, `plughw:CARD=CODEC,DEV=0, ALSA`,
        // `plughw:Loopback,1,0`, `dsnoop:`, `dmix:`, `sysdefault:`). Open explicit ALSA PCM
        // selectors directly via `alsa::PCM` so saved configs, headless `modemd.env` files, and
        // multi-device cards such as `snd-aloop` device 1 keep working seamlessly.
        if let Some(res) = crate::pipewire::parse_explicit_alsa_pcm(q) {
            let pcm_name = res?;
            return Ok(AudioTarget::AlsaDirect { pcm_name });
        }
    }
    resolve_device(host, selector, is_input).map(AudioTarget::Cpal)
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
            probe_device_direction_sr(&d, is_input)?;
            let name = d.name().unwrap_or_else(|_| format!("dev-{idx}"));
            Some((idx, d, name))
        })
        .collect();

    resolve_device_from_list(&all, &api, query)
}

/// Pure candidate matching used by `resolve_device`:
/// 1. Exact `"<name>, <host API>"` or bare `<name>` match.
/// 2. Exact match after stripping trailing `", <host API>"` (PortAudio / cross-API settings).
/// 3. Exact numeric device index (BEFORE substring matching, so `"2"` matches index `2` rather
///    than accidentally substring-matching `"BlackHole 2ch"` or `"(hw:2,0)"`).
/// 4. Case-insensitive word-by-word match against `"<name>, <host API>"` (matches GUI/TUI
///    `audio_select::substring_matches`, so typing single-spaced `"USB Audio CODEC"` matches
///    macOS/BurrBrown double-spaced `"USB AUDIO  CODEC"`).
fn match_device_candidate(all: &[(usize, String)], api: &str, query: &str) -> Option<usize> {
    let query = query.trim();
    if query.is_empty() {
        return None;
    }

    // 1. Exact `"<name>, <host API>"` or bare `<name>` match
    for (pos, (_, name)) in all.iter().enumerate() {
        let full = if api.is_empty() {
            name.clone()
        } else {
            format!("{name}, {api}")
        };
        if full == query || name == query {
            return Some(pos);
        }
    }

    // 2. Strip trailing `", <host API>"` if saved from PortAudio/another API name
    let query_name = query
        .rsplit_once(", ")
        .map(|(n, _)| n.trim())
        .unwrap_or(query);
    for (pos, (_, name)) in all.iter().enumerate() {
        if name == query_name {
            return Some(pos);
        }
    }

    // 3. Exact numeric index match (before substring search so `"2"` never hits `"BlackHole 2ch"`)
    if let Ok(req_idx) = query.parse::<usize>() {
        for (pos, (idx, _)) in all.iter().enumerate() {
            if *idx == req_idx {
                return Some(pos);
            }
        }
        return None;
    }

    // 4. Case-insensitive all-words match against `"<name>, <host API>"`
    let words: Vec<String> = query_name
        .split_whitespace()
        .map(|w| w.to_ascii_lowercase())
        .collect();
    if !words.is_empty() {
        for (pos, (_, name)) in all.iter().enumerate() {
            let haystack = if api.is_empty() {
                name.to_ascii_lowercase()
            } else {
                format!("{name}, {api}").to_ascii_lowercase()
            };
            if words.iter().all(|w| haystack.contains(w.as_str())) {
                return Some(pos);
            }
        }
    }

    None
}

fn resolve_device_from_list(
    all: &[(usize, Device, String)],
    api: &str,
    query: &str,
) -> Result<Device, AudioError> {
    let entries: Vec<(usize, String)> = all.iter().map(|(i, _, n)| (*i, n.clone())).collect();
    match_device_candidate(&entries, api, query)
        .map(|pos| all[pos].1.clone())
        .ok_or_else(|| AudioError::DeviceNotFound(query.to_owned()))
}

fn is_usable_sample_format(fmt: SampleFormat) -> bool {
    matches!(fmt, SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16)
}

fn pick_best_from_ranges(
    ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
) -> Option<(StreamConfig, SampleFormat)> {
    let target_sr = SampleRate(AUDIO_FS_HZ);
    let mut chosen: Option<(StreamConfig, SampleFormat, i32)> = None;
    for r in ranges {
        let min_sr = r.min_sample_rate();
        let max_sr = r.max_sample_rate();
        let ch = r.channels();
        if ch == 0 || min_sr > max_sr || max_sr.0 == 0 {
            continue;
        }
        let fmt = r.sample_format();
        if !is_usable_sample_format(fmt) {
            continue;
        }
        // Clamp target 48 kHz into [min_sr, max_sr] so 96..=192 kHz selects 96 kHz (not 192 kHz).
        let sr = target_sr.clamp(min_sr, max_sr);
        let mut score = match sr.0 {
            AUDIO_FS_HZ => 1000,
            44_100 | 96_000 => 600,
            32_000.. => 400,
            16_000.. => 200,
            _ => 0,
        };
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
    chosen.map(|(cfg, fmt, _)| (cfg, fmt))
}

/// Probe whether `device` supports usable audio I/O in the requested direction and return the
/// sample rate that [`pick_stream_config`] will open.
///
/// Queries `supported_{input,output}_configs()` first via `pick_best_from_ranges`, so the listed
/// sample rate agrees with the opened rate (e.g. 48 kHz on ALSA instead of ALSA's 44.1 kHz
/// `default_config` preference) and 24-bit macOS CoreAudio interfaces resolve on the first call.
/// On Linux ALSA, any error or empty usable set returns `None` immediately so error paths never
/// trigger a second ALSA probe. On non-Linux hosts, falls back to `default_{input,output}_config`
/// only when `supported_*_configs()` returned `Ok` with no usable range.
fn probe_device_direction_sr(device: &Device, is_input: bool) -> Option<u32> {
    let supported_res = if is_input {
        device.supported_input_configs().map(pick_best_from_ranges)
    } else {
        device.supported_output_configs().map(pick_best_from_ranges)
    };
    match supported_res {
        Ok(Some((cfg, _))) => Some(cfg.sample_rate.0),
        Err(_) => None,
        Ok(None) => {
            #[cfg(target_os = "linux")]
            {
                None
            }
            #[cfg(not(target_os = "linux"))]
            {
                let default_res = if is_input {
                    device.default_input_config()
                } else {
                    device.default_output_config()
                };
                match default_res {
                    Ok(cfg) if is_usable_sample_format(cfg.sample_format()) => {
                        Some(cfg.sample_rate().0)
                    }
                    _ => None,
                }
            }
        }
    }
}

/// Select the best supported stream config: prefer 48 kHz, mono (or lowest channel count), F32.
fn pick_stream_config(device: &Device, is_input: bool) -> Result<(StreamConfig, SampleFormat), AudioError> {
    let supported = if is_input {
        device.supported_input_configs().ok().and_then(pick_best_from_ranges)
    } else {
        device.supported_output_configs().ok().and_then(pick_best_from_ranges)
    };
    if let Some((cfg, fmt)) = supported {
        return Ok((cfg, fmt));
    }

    let default_cfg = if is_input {
        device.default_input_config()
    } else {
        device.default_output_config()
    }
    .map_err(|e| AudioError::Config(e.to_string()))?;

    let fmt = default_cfg.sample_format();
    if !is_usable_sample_format(fmt) {
        return Err(AudioError::Config(format!(
            "no usable stream format (default is {fmt:?})"
        )));
    }
    Ok((default_cfg.config(), fmt))
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Streaming Kaiser-windowed sinc resampler for non-48 kHz devices (e.g. 44.1 kHz <-> 48 kHz).
pub struct SincResampler {
    fs_in: u64,
    fs_out: u64,
    gcd_fs: u64,
    ratio_in_per_out: f64,
    cutoff: f64,
    half_taps: usize,
    beta: f64,
    inv_i0_beta: f64,
    /// Optional precomputed normalized polyphase FIR table (`n_phases * (2*half_taps + 2)`) for
    /// exact rational ratios with `fs_out / gcd <= 512` (covers 44.1k <-> 48k, 22.05k, 96k, etc.).
    polyphase_taps: Option<Vec<f64>>,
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
        let gcd_fs = gcd_u64(fs_in_u, fs_out_u);
        let ratio = (fs_in_u as f64) / (fs_out_u as f64);
        let cutoff = if ratio > 1.0 { 0.92 / ratio } else { 0.92 };
        let half_taps = 16usize;
        let beta = 6.5;
        let inv_i0_beta = 1.0 / bessel_i0(beta);

        let n_phases = fs_out_u / gcd_fs;
        let n_taps = 2 * half_taps + 2;
        let polyphase_taps = if fs_in_u != fs_out_u && n_phases <= 512 {
            let mut tbl = vec![0.0_f64; (n_phases as usize) * n_taps];
            let ht = half_taps as isize;
            for p in 0..(n_phases as usize) {
                let frac = (p as f64) / (n_phases as f64);
                let row = &mut tbl[p * n_taps..(p + 1) * n_taps];
                let mut wsum = 0.0_f64;
                for (ti, k) in (-ht..=(ht + 1)).enumerate() {
                    let x = (k as f64) - frac;
                    let u = x / (half_taps as f64);
                    if u.abs() <= 1.0 {
                        let win =
                            bessel_i0(beta * (1.0 - u * u).max(0.0).sqrt()) * inv_i0_beta;
                        let h = cutoff * sinc_norm(cutoff * x) * win;
                        row[ti] = h;
                        wsum += h;
                    }
                }
                if wsum.abs() > 1e-9 {
                    let inv_w = 1.0 / wsum;
                    for v in row.iter_mut() {
                        *v *= inv_w;
                    }
                }
            }
            Some(tbl)
        } else {
            None
        };

        Self {
            fs_in: fs_in_u,
            fs_out: fs_out_u,
            gcd_fs,
            ratio_in_per_out: ratio,
            cutoff,
            half_taps,
            beta,
            inv_i0_beta,
            polyphase_taps,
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
        let n_taps = 2 * self.half_taps + 2;
        let hist_len = self.hist.len() as isize;
        let limit = hist_len - ht - 2;
        if limit <= 0 {
            return Vec::new();
        }
        let pos_f = (self.hist_idx as f64) + (self.phase_num as f64) / (self.fs_out as f64);
        let est_out = (((limit as f64) - pos_f) / self.ratio_in_per_out).max(0.0) as usize + 2;
        let mut out = Vec::with_capacity(est_out);
        while (self.hist_idx as isize) < limit {
            let center = self.hist_idx as isize;
            if let Some(ref tbl) = self.polyphase_taps {
                if center >= ht && (center + ht + 1) < hist_len {
                    let phase_idx = (self.phase_num / self.gcd_fs) as usize;
                    let taps = &tbl[phase_idx * n_taps..(phase_idx + 1) * n_taps];
                    let start = (center - ht) as usize;
                    out.push(dot_f64(&self.hist[start..start + n_taps], taps));
                    self.phase_num += self.fs_in;
                    self.hist_idx += (self.phase_num / self.fs_out) as usize;
                    self.phase_num %= self.fs_out;
                    continue;
                }
            }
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
    pub busy_ml_mode: crate::ml_busy::BusyMlMode,
}

impl Default for SoundcardConfig {
    fn default() -> Self {
        Self {
            input_device: None,
            output_device: None,
            ptt: None,
            ptt_lead_ms: 60.0,
            ptt_tail_ms: 40.0,
            tx_gain: 0.5,
            tx_timeout_sec: 25.0,
            narrow_slots_hz: Vec::new(),
            manual_freq_hz: None,
            busy_sensitivity: None,
            busy_ml_mode: crate::ml_busy::BusyMlMode::Classic,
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

    fn has_pending(&self) -> bool {
        !self.queue.lock().unwrap().is_empty()
    }
}

struct RxHealthState {
    opened_at: Instant,
    input_overflows: AtomicU64,
    input_stream_error: AtomicBool,
    rx_queue_drops: AtomicU64,
    /// Blocks the RX audio tap worker could not take (its own queue full).
    rx_tap_drops: AtomicU64,
    rx_scans_shed: AtomicU64,
    rx_backlog_blocks: AtomicUsize,
    rx_callbacks: AtomicU64,
    rx_samples_seen: AtomicU64,
    last_callback_ms: AtomicU64,
    last_nonzero_rx_ms: AtomicU64,
    last_tx_end_ms: AtomicU64,
    rx_stalls: AtomicU64,
    rx_reopen_count: AtomicU64,
    rx_stalled: AtomicBool,
    rx_silent: AtomicBool,
    shed_times: Mutex<VecDeque<Instant>>,
    reported: Mutex<RxReportState>,
}

struct RxReportState {
    counts: [u64; 3],
    times: [Option<Instant>; 3],
}

#[derive(Debug, Default, Clone, Copy)]
struct ProbeAccum {
    peak: f64,
    sum_sq: f64,
    samples: u64,
}

fn classify_rx_probe(
    callbacks: u64,
    samples: u64,
    accum: ProbeAccum,
    levels_peak: Option<f64>,
    levels_rms: Option<f64>,
) -> RxProbeResult {
    if callbacks == 0 || samples == 0 {
        return RxProbeResult::NoCallbacks;
    }
    let (peak, rms) = if accum.samples > 0 {
        (accum.peak, (accum.sum_sq / (accum.samples as f64)).sqrt())
    } else {
        (levels_peak.unwrap_or(0.0), levels_rms.unwrap_or(0.0))
    };
    RxProbeResult::Samples {
        peak,
        rms,
        callbacks,
        samples,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RxWatchdogAction {
    None,
    Reopen { reason: &'static str, stalled_ms: u64 },
    SilentAlert { silent_ms: u64 },
}

/// Deterministic RX input stall & flat-silence watchdog shared by cpal and ALSA capture threads.
///
/// Triggers an input stream reopen if no callbacks arrive for `stall_timeout_ms` (~2.5 s) while
/// not transmitting (or immediately on an OS `StreamError`), and flags flat digital silence if
/// callbacks are arriving with near-zero amplitude for `silent_timeout_ms` (~5 s).
struct RxStallWatchdog {
    stall_timeout_ms: u64,
    silent_timeout_ms: u64,
    reopen_base_ms: u64,
    reopen_max_ms: u64,
    idle_rx_since_ms: Option<u64>,
    last_tx_active_ms: u64,
    last_reopen_ms: Option<u64>,
    reopen_backoff_ms: u64,
    reopen_pending_cb: bool,
    silent_notified: bool,
    last_stalled: bool,
    last_silent: bool,
}

impl RxStallWatchdog {
    fn new(
        stall_timeout_ms: u64,
        silent_timeout_ms: u64,
        reopen_base_ms: u64,
        reopen_max_ms: u64,
    ) -> Self {
        Self {
            stall_timeout_ms,
            silent_timeout_ms,
            reopen_base_ms,
            reopen_max_ms: reopen_max_ms.max(reopen_base_ms),
            idle_rx_since_ms: None,
            last_tx_active_ms: 0,
            last_reopen_ms: None,
            reopen_backoff_ms: reopen_base_ms,
            reopen_pending_cb: false,
            silent_notified: false,
            last_stalled: false,
            last_silent: false,
        }
    }

    /// Re-anchor `last_reopen_ms` after the old input stream has been torn down (and/or after a
    /// failed reopen attempt) so a dying callback from the old stream can never satisfy
    /// `last_cb_ms > last_reopen_ms` and falsely report recovery.
    fn note_reopen_anchor(&mut self, now_ms: u64) {
        self.last_reopen_ms = Some(now_ms);
    }

    fn evaluate(
        &mut self,
        now_ms: u64,
        tx_active: bool,
        stream_error: bool,
        last_cb_ms: u64,
        last_nonzero_ms: u64,
        last_tx_end_ms: u64,
    ) -> (bool, bool, RxWatchdogAction) {
        if tx_active {
            self.last_tx_active_ms = self.last_tx_active_ms.max(now_ms);
            self.idle_rx_since_ms = None;
            // Clear stalled only if a genuine callback actually arrived after the last reopen;
            // otherwise hold the prior (stalled, silent) flags across TX so Auto-CQ/beacons
            // never emit a false "RX recovered" notice on every key-down.
            if self.reopen_pending_cb && self.last_reopen_ms.is_some_and(|r| last_cb_ms > r) {
                self.reopen_pending_cb = false;
                self.reopen_backoff_ms = self.reopen_base_ms;
                self.last_stalled = false;
            }
            return (self.last_stalled, self.last_silent, RxWatchdogAction::None);
        }
        let idle_since = *self.idle_rx_since_ms.get_or_insert_with(|| {
            // Anchor the post-TX grace window to when TX actually ended (not the arbitrary time of
            // the first subsequent watchdog poll) so stall detection triggers on schedule.
            let tx_end = last_tx_end_ms.max(self.last_tx_active_ms);
            if tx_end > 0 && tx_end <= now_ms {
                tx_end
            } else {
                now_ms
            }
        });
        let reopen_anchor = self.last_reopen_ms.unwrap_or(0);
        let grace_base = idle_since.max(last_tx_end_ms).max(reopen_anchor);

        if stream_error {
            self.silent_notified = false;
            self.last_stalled = true;
            self.last_silent = false;
            // Respect exponential backoff if a previous reopen just happened, preventing a
            // tight 5 Hz reopen/alert storm when a broken device errors immediately on open.
            if let Some(prev_reopen) = self.last_reopen_ms {
                if now_ms.saturating_sub(prev_reopen) < self.reopen_backoff_ms {
                    self.reopen_pending_cb = true;
                    return (true, false, RxWatchdogAction::None);
                }
            }
            let stalled_ms = now_ms.saturating_sub(last_cb_ms.max(grace_base));
            self.last_reopen_ms = Some(now_ms);
            if self.reopen_pending_cb {
                self.reopen_backoff_ms = (self.reopen_backoff_ms.saturating_mul(2))
                    .clamp(self.reopen_base_ms, self.reopen_max_ms);
            } else {
                self.reopen_backoff_ms = self.reopen_base_ms;
                self.reopen_pending_cb = true;
            }
            return (
                true,
                false,
                RxWatchdogAction::Reopen {
                    reason: "stream_error",
                    stalled_ms,
                },
            );
        }

        // If we already reopened and still haven't received a single callback since, stay stalled
        // without flickering and retry reopening on backoff.
        if self.reopen_pending_cb {
            if self.last_reopen_ms.is_some_and(|r| last_cb_ms > r) {
                self.reopen_pending_cb = false;
                self.reopen_backoff_ms = self.reopen_base_ms;
                self.last_stalled = false;
            } else {
                let waited = self
                    .last_reopen_ms
                    .map(|r| now_ms.saturating_sub(r))
                    .unwrap_or(0);
                self.last_stalled = true;
                self.last_silent = false;
                if waited >= self.reopen_backoff_ms {
                    let stalled_ms = now_ms.saturating_sub(last_cb_ms);
                    self.last_reopen_ms = Some(now_ms);
                    self.reopen_backoff_ms = (self.reopen_backoff_ms.saturating_mul(2))
                        .clamp(self.reopen_base_ms, self.reopen_max_ms);
                    return (
                        true,
                        false,
                        RxWatchdogAction::Reopen {
                            reason: "callback_stall",
                            stalled_ms,
                        },
                    );
                }
                return (true, false, RxWatchdogAction::None);
            }
        }

        let since_cb = now_ms.saturating_sub(last_cb_ms.max(grace_base));
        if since_cb >= self.stall_timeout_ms {
            self.last_reopen_ms = Some(now_ms);
            self.reopen_pending_cb = true;
            self.reopen_backoff_ms = self.reopen_base_ms;
            self.silent_notified = false;
            self.last_stalled = true;
            self.last_silent = false;
            return (
                true,
                false,
                RxWatchdogAction::Reopen {
                    reason: "callback_stall",
                    stalled_ms: since_cb,
                },
            );
        }

        self.reopen_backoff_ms = self.reopen_base_ms;
        self.last_stalled = false;
        let since_nz = now_ms.saturating_sub(last_nonzero_ms.max(grace_base));
        if since_nz >= self.silent_timeout_ms {
            self.last_silent = true;
            if !self.silent_notified {
                self.silent_notified = true;
                return (
                    false,
                    true,
                    RxWatchdogAction::SilentAlert {
                        silent_ms: since_nz,
                    },
                );
            }
            return (false, true, RxWatchdogAction::None);
        }

        self.silent_notified = false;
        self.last_silent = false;
        (false, false, RxWatchdogAction::None)
    }
}

impl RxHealthState {
    fn new() -> Self {
        Self {
            opened_at: Instant::now(),
            input_overflows: AtomicU64::new(0),
            input_stream_error: AtomicBool::new(false),
            rx_queue_drops: AtomicU64::new(0),
            rx_tap_drops: AtomicU64::new(0),
            rx_scans_shed: AtomicU64::new(0),
            rx_backlog_blocks: AtomicUsize::new(0),
            rx_callbacks: AtomicU64::new(0),
            rx_samples_seen: AtomicU64::new(0),
            last_callback_ms: AtomicU64::new(0),
            last_nonzero_rx_ms: AtomicU64::new(0),
            last_tx_end_ms: AtomicU64::new(0),
            rx_stalls: AtomicU64::new(0),
            rx_reopen_count: AtomicU64::new(0),
            rx_stalled: AtomicBool::new(false),
            rx_silent: AtomicBool::new(false),
            shed_times: Mutex::new(VecDeque::new()),
            reported: Mutex::new(RxReportState {
                counts: [0; 3],
                times: [None; 3],
            }),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.opened_at.elapsed().as_millis() as u64
    }

    fn note_rx_callback(&self, n_samples: usize) {
        if n_samples == 0 {
            return;
        }
        self.rx_callbacks.fetch_add(1, Ordering::Relaxed);
        self.rx_samples_seen
            .fetch_add(n_samples as u64, Ordering::Relaxed);
        self.last_callback_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn note_rx_level(&self, peak: f64) {
        if peak >= RX_SILENT_PEAK_THRESH {
            self.last_nonzero_rx_ms
                .store(self.elapsed_ms(), Ordering::Relaxed);
            self.rx_silent.store(false, Ordering::Relaxed);
        }
    }

    fn note_tx_end(&self) {
        self.last_tx_end_ms
            .store(self.elapsed_ms(), Ordering::Relaxed);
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
                + self.rx_queue_drops.load(Ordering::Relaxed)
                + self.rx_tap_drops.load(Ordering::Relaxed),
            rx_queue_depth: self.rx_backlog_blocks.load(Ordering::Relaxed) as u32,
            rx_scans_shed: self.rx_scans_shed.load(Ordering::Relaxed),
            rx_scans_shed_recent: self.recent_sheds(),
            rx_audio_stalls: self.rx_stalls.load(Ordering::Relaxed),
            rx_audio_stalled: self.rx_stalled.load(Ordering::Relaxed),
            rx_audio_silent: self.rx_silent.load(Ordering::Relaxed),
        }
    }
}

enum TxJob {
    OneShot {
        buf: Arc<Vec<f32>>,
        pos: usize,
        done: Arc<AtomicBool>,
    },
    Continuous {
        base: Arc<Vec<f64>>,
        pos: usize,
        lead_left: usize,
        prev_gain: f64,
        deadline: Instant,
        timed_out: Arc<AtomicBool>,
    },
}

/// Shared state driving the persistent TX output audio stream.
///
/// The output stream stays open from [`SoundcardRigBackend::open`] until [`SoundcardRigBackend::close`]
/// so PipeWire / PulseAudio / `pavucontrol` keep the application's Playback volume slider
/// continuously visible and adjustable without keying PTT, and per-over stream open/close pops
/// and latency are eliminated. While idle, the callback hits an atomic fast-path (`active == false`)
/// and outputs exact digital zeros (`0.0` / `0` / `32768`) without locking.
struct TxOutputShared {
    active: AtomicBool,
    out_sr: AtomicU32,
    stream_error: AtomicBool,
    job: Mutex<Option<TxJob>>,
    tx_gain_bits: Arc<AtomicU64>,
    tx_abort: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
}

impl TxOutputShared {
    fn new(
        tx_gain_bits: Arc<AtomicU64>,
        tx_abort: Arc<AtomicBool>,
        closed: Arc<AtomicBool>,
        tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
        on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    ) -> Self {
        Self {
            active: AtomicBool::new(false),
            out_sr: AtomicU32::new(AUDIO_FS_HZ),
            stream_error: AtomicBool::new(false),
            job: Mutex::new(None),
            tx_gain_bits,
            tx_abort,
            closed,
            tx_abort_cv,
            on_audio_tap,
        }
    }

    fn sample_rate(&self) -> u32 {
        let sr = self.out_sr.load(Ordering::Relaxed);
        if sr == 0 {
            AUDIO_FS_HZ
        } else {
            sr
        }
    }

    fn notify_waiters(&self) {
        let _g = self.tx_abort_cv.0.lock().unwrap_or_else(|e| e.into_inner());
        self.tx_abort_cv.1.notify_all();
    }

    fn start_oneshot(&self, buf: Arc<Vec<f32>>, done: Arc<AtomicBool>) {
        if buf.is_empty() {
            done.store(true, Ordering::SeqCst);
            self.notify_waiters();
            return;
        }
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(TxJob::OneShot { buf, pos: 0, done });
        self.active.store(true, Ordering::Release);
    }

    fn start_continuous(
        &self,
        base: Arc<Vec<f64>>,
        lead_left: usize,
        start_gain: f64,
        deadline: Instant,
        timed_out: Arc<AtomicBool>,
    ) {
        if base.is_empty() {
            timed_out.store(true, Ordering::SeqCst);
            self.notify_waiters();
            return;
        }
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(TxJob::Continuous {
            base,
            pos: 0,
            lead_left,
            prev_gain: start_gain,
            deadline,
            timed_out,
        });
        self.active.store(true, Ordering::Release);
    }

    fn clear_job(&self) {
        let mut g = self.job.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
        self.active.store(false, Ordering::Release);
    }

    fn render_mono_frames(&self, out_mono: &mut Vec<f32>, frames: usize, tap_buf: &mut Vec<f64>) {
        out_mono.clear();
        out_mono.resize(frames, 0.0);
        if frames == 0 || !self.active.load(Ordering::Acquire) {
            return;
        }

        let mut should_notify = false;
        let mut tap_cb_to_call: Option<AudioTapFn> = None;
        tap_buf.clear();

        {
            let mut guard = self.job.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_abort.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
                if let Some(TxJob::OneShot { done, .. }) = guard.take() {
                    if !done.swap(true, Ordering::SeqCst) {
                        should_notify = true;
                    }
                }
                self.active.store(false, Ordering::Release);
            } else {
                let mut clear_now = false;
                match guard.as_mut() {
                    None => {
                        self.active.store(false, Ordering::Release);
                    }
                    Some(TxJob::OneShot { buf, pos, done }) => {
                        let p0 = *pos;
                        let n = buf.len();
                        let avail = n.saturating_sub(p0).min(frames);
                        out_mono[..avail].copy_from_slice(&buf[p0..p0 + avail]);
                        let next = (p0 + frames).min(n);
                        *pos = next;
                        if next >= n {
                            if !done.swap(true, Ordering::SeqCst) {
                                should_notify = true;
                            }
                            clear_now = true;
                        }
                    }
                    Some(TxJob::Continuous {
                        base,
                        pos,
                        lead_left,
                        prev_gain,
                        deadline,
                        timed_out,
                    }) => {
                        if Instant::now() >= *deadline {
                            timed_out.store(true, Ordering::SeqCst);
                            should_notify = true;
                            clear_now = true;
                        } else if *lead_left >= frames {
                            *lead_left -= frames;
                        } else {
                            let ll = *lead_left;
                            *lead_left = 0;
                            let target_g = f64::from_bits(self.tx_gain_bits.load(Ordering::Relaxed));
                            let start_g = *prev_gain;
                            *prev_gain = target_g;
                            let denom =
                                (frames.saturating_sub(ll).saturating_sub(1)).max(1) as f64;
                            let base_len = base.len();
                            let mut p = *pos;
                            tap_buf.reserve(frames);
                            for (f, dst) in out_mono.iter_mut().enumerate().take(frames) {
                                let s = if f < ll {
                                    0.0
                                } else {
                                    let raw = base[p];
                                    p = (p + 1) % base_len;
                                    let frac = ((f - ll) as f64) / denom;
                                    let g = start_g + (target_g - start_g) * frac;
                                    (raw * g).clamp(-0.99, 0.99)
                                };
                                tap_buf.push(s);
                                *dst = s as f32;
                            }
                            *pos = p;
                            tap_cb_to_call = self
                                .on_audio_tap
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                        }
                    }
                }
                if clear_now {
                    *guard = None;
                    self.active.store(false, Ordering::Release);
                }
            }
        }

        if should_notify {
            self.notify_waiters();
        }
        if let Some(cb) = tap_cb_to_call {
            cb(tap_buf, true);
        }
    }

    fn fill_f32(
        &self,
        data: &mut [f32],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(0.0);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        if ch == 1 {
            data[..frames].copy_from_slice(&mono[..frames]);
        } else {
            for (f, &s) in mono.iter().enumerate().take(frames) {
                let base = f * ch;
                for c in 0..ch {
                    data[base + c] = s;
                }
            }
        }
    }

    fn fill_i16(
        &self,
        data: &mut [i16],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(0);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        for (f, &s) in mono.iter().enumerate().take(frames) {
            let q = ((s as f64) * 32767.0).round().clamp(-32768.0, 32767.0) as i16;
            let base = f * ch;
            for c in 0..ch {
                data[base + c] = q;
            }
        }
    }

    fn fill_u16(
        &self,
        data: &mut [u16],
        out_ch: usize,
        mono: &mut Vec<f32>,
        tap_buf: &mut Vec<f64>,
    ) {
        let ch = out_ch.max(1);
        let frames = data.len() / ch;
        if !self.active.load(Ordering::Acquire) {
            data.fill(32768);
            return;
        }
        self.render_mono_frames(mono, frames, tap_buf);
        for (f, &s) in mono.iter().enumerate().take(frames) {
            let q = (((s as f64) * 32767.0) + 32768.0)
                .round()
                .clamp(0.0, 65535.0) as u16;
            let base = f * ch;
            for c in 0..ch {
                data[base + c] = q;
            }
        }
    }
}

fn build_cpal_output_stream(
    out_dev: &Device,
    tx_out: &Arc<TxOutputShared>,
) -> Result<(Stream, u32), AudioError> {
    let (out_cfg, out_fmt) = pick_stream_config(out_dev, false)?;
    let out_sr = out_cfg.sample_rate.0;
    let out_ch = out_cfg.channels as usize;
    tx_out.out_sr.store(out_sr, Ordering::Relaxed);

    let err_out = Arc::clone(tx_out);
    let err_cb = move |err: cpal::StreamError| {
        eprintln!("[ohf-tx] Persistent output stream error: {err}");
        err_out.stream_error.store(true, Ordering::SeqCst);
        err_out.notify_waiters();
    };

    let stream = match out_fmt {
        SampleFormat::F32 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [f32], _| {
                    out_c.fill_f32(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        SampleFormat::I16 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [i16], _| {
                    out_c.fill_i16(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        SampleFormat::U16 => {
            let out_c = Arc::clone(tx_out);
            let mut mono = Vec::new();
            let mut tap_buf = Vec::new();
            out_dev.build_output_stream(
                &out_cfg,
                move |data: &mut [u16], _| {
                    out_c.fill_u16(data, out_ch, &mut mono, &mut tap_buf);
                },
                err_cb,
                None,
            )
        }
        other => {
            return Err(AudioError::Config(format!(
                "unsupported output sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Stream(e.to_string()))?;

    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    tx_out.stream_error.store(false, Ordering::SeqCst);
    Ok((stream, out_sr))
}

#[cfg(target_os = "linux")]
struct AlsaStreamMeta {
    rate: u32,
    channels: usize,
    is_f32: bool,
    period_frames: usize,
}

#[cfg(target_os = "linux")]
fn open_alsa_pcm(
    pcm_name: &str,
    dir: alsa::Direction,
) -> Result<(alsa::PCM, AlsaStreamMeta), AudioError> {
    use alsa::pcm::{Access, Format, HwParams};
    use alsa::ValueOr;

    let pcm = alsa::PCM::new(pcm_name, dir, false).map_err(|e| {
        if matches!(e.errno(), libc::ENOENT | libc::ENODEV) {
            AudioError::DeviceNotFound(format!("ALSA PCM '{pcm_name}': {e}"))
        } else {
            AudioError::Stream(format!("ALSA open {pcm_name}: {e}"))
        }
    })?;
    let hwp = HwParams::any(&pcm).map_err(|e| AudioError::Config(e.to_string()))?;
    hwp.set_access(Access::RWInterleaved)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    // Use non-mutating `test_format` / `test_channels` before `set_*` so raw `hw:` devices that
    // only support S16_LE or stereo never get left with an empty `HwParams` mask on fallback.
    let is_f32 = if hwp.test_format(Format::float()).is_ok() {
        hwp.set_format(Format::float())
            .map_err(|e| AudioError::Config(e.to_string()))?;
        true
    } else {
        hwp.set_format(Format::s16())
            .map_err(|e| AudioError::Config(e.to_string()))?;
        false
    };
    let channels = if hwp.test_channels(1).is_ok() {
        hwp.set_channels(1)
            .map_err(|e| AudioError::Config(e.to_string()))?;
        1usize
    } else {
        hwp.set_channels_near(1)
            .map_err(|e| AudioError::Config(e.to_string()))? as usize
    };
    let rate = hwp
        .set_rate_near(AUDIO_FS_HZ, ValueOr::Nearest)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    let target_period = ((rate as i64) / 50).max(256); // ~20 ms
    let _ = hwp.set_period_size_near(target_period, ValueOr::Nearest);
    let _ = hwp.set_buffer_size_near(target_period * 4);
    pcm.hw_params(&hwp)
        .map_err(|e| AudioError::Config(e.to_string()))?;
    drop(hwp);

    let applied = pcm
        .hw_params_current()
        .map_err(|e| AudioError::Config(e.to_string()))?;
    let period_frames = applied
        .get_period_size()
        .ok()
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&n| (64..=16_384).contains(&n))
        .unwrap_or(960);
    drop(applied);

    pcm.prepare()
        .map_err(|e| AudioError::Stream(format!("ALSA prepare {pcm_name}: {e}")))?;

    Ok((
        pcm,
        AlsaStreamMeta {
            rate,
            channels: channels.max(1),
            is_f32,
            period_frames,
        },
    ))
}

type RxSampleHandler = Box<dyn FnMut(&[f64]) + Send>;

fn build_cpal_input_stream(
    in_dev: &Device,
    health_in: &Arc<RxHealthState>,
    cv_in: &Arc<(Mutex<()>, Condvar)>,
    make_handler: &impl Fn(u32) -> RxSampleHandler,
) -> Result<Stream, AudioError> {
    let (in_cfg, in_fmt) = pick_stream_config(in_dev, true)?;
    let in_channels = in_cfg.channels as usize;
    let in_sr = in_cfg.sample_rate.0;
    let health_err = Arc::clone(health_in);
    let cv_err = Arc::clone(cv_in);
    let err_cb = move |err: cpal::StreamError| {
        eprintln!("[ohf-rx] Input stream error: {err}");
        health_err.input_overflows.fetch_add(1, Ordering::Relaxed);
        health_err.input_stream_error.store(true, Ordering::SeqCst);
        let _g = cv_err.0.lock().unwrap_or_else(|e| e.into_inner());
        cv_err.1.notify_all();
    };
    let stream = match in_fmt {
        SampleFormat::F32 => {
            let mut handle = make_handler(in_sr);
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
            let mut handle = make_handler(in_sr);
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
            let mut handle = make_handler(in_sr);
            let mut mono = Vec::new();
            in_dev.build_input_stream(
                &in_cfg,
                move |data: &[u16], _| {
                    mono.clear();
                    if in_channels <= 1 {
                        mono.extend(data.iter().map(|&s| ((s as f64) - 32768.0) / 32768.0));
                    } else {
                        let inv = 1.0 / ((in_channels as f64) * 32768.0);
                        for frame in data.chunks_exact(in_channels) {
                            let sum: f64 = frame.iter().map(|&s| (s as f64) - 32768.0).sum();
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
            return Err(AudioError::Config(format!(
                "unsupported input sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| AudioError::Stream(e.to_string()))?;
    stream
        .play()
        .map_err(|e| AudioError::Stream(e.to_string()))?;
    health_in.input_stream_error.store(false, Ordering::SeqCst);
    Ok(stream)
}

fn emit_rx_warning(
    warn_slot: &Arc<Mutex<Option<AudioWarningFn>>>,
    kind: &str,
    info: JsonMap<String, JsonValue>,
) {
    let cb = warn_slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(f) = cb {
        f(kind, info);
    }
}

#[cfg(target_os = "linux")]
fn run_alsa_capture_thread(
    pcm_name: String,
    closed: Arc<AtomicBool>,
    tx_active: Arc<AtomicBool>,
    rx_health: Arc<RxHealthState>,
    on_warning: Arc<Mutex<Option<AudioWarningFn>>>,
    init_tx: mpsc::SyncSender<Result<(), AudioError>>,
    make_handler: impl Fn(u32) -> RxSampleHandler,
) {
    use alsa::pcm::State;

    let (mut pcm, mut meta) = match open_alsa_pcm(&pcm_name, alsa::Direction::Capture) {
        Ok(v) => v,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    if let Err(e) = pcm.start() {
        let _ = init_tx.send(Err(AudioError::Stream(format!(
            "ALSA capture start {pcm_name}: {e}"
        ))));
        return;
    }
    let _ = init_tx.send(Ok(()));

    let mut handle = make_handler(meta.rate);
    let mut raw_f32: Vec<f32> = Vec::new();
    let mut raw_i16: Vec<i16> = Vec::new();
    let mut mono: Vec<f64> = Vec::new();
    let mut watchdog = RxStallWatchdog::new(
        RX_STALL_TIMEOUT_MS,
        RX_SILENT_WARN_MS,
        RX_REOPEN_BASE_COOLDOWN_MS,
        RX_REOPEN_MAX_COOLDOWN_MS,
    );

    while !closed.load(Ordering::Relaxed) {
        let (stalled, silent, action) = watchdog.evaluate(
            rx_health.elapsed_ms(),
            tx_active.load(Ordering::SeqCst),
            false,
            rx_health.last_callback_ms.load(Ordering::Relaxed),
            rx_health.last_nonzero_rx_ms.load(Ordering::Relaxed),
            rx_health.last_tx_end_ms.load(Ordering::Relaxed),
        );
        rx_health.rx_stalled.store(stalled, Ordering::Relaxed);
        rx_health.rx_silent.store(silent, Ordering::Relaxed);
        match action {
            RxWatchdogAction::Reopen { reason, stalled_ms } => {
                let stalls = rx_health.rx_stalls.fetch_add(1, Ordering::Relaxed) + 1;
                let reopens = rx_health.rx_reopen_count.fetch_add(1, Ordering::Relaxed) + 1;
                eprintln!(
                    "[ohf-rx] WARNING: ALSA capture stall ({reason}, {stalled_ms} ms without callbacks); reopening {pcm_name}..."
                );
                let mut info = JsonMap::new();
                info.insert("reason".into(), json!(reason));
                info.insert("stalled_ms".into(), json!(stalled_ms));
                info.insert("stalls".into(), json!(stalls));
                info.insert("reopen_count".into(), json!(reopens));
                emit_rx_warning(&on_warning, "rx_audio_stall", info);
                let mut reopened = false;
                if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Capture) {
                    watchdog.note_reopen_anchor(rx_health.elapsed_ms());
                    if new_pcm.start().is_ok() {
                        if new_meta.rate != meta.rate {
                            handle = make_handler(new_meta.rate);
                        }
                        pcm = new_pcm;
                        meta = new_meta;
                        reopened = true;
                    }
                }
                if !reopened {
                    watchdog.note_reopen_anchor(rx_health.elapsed_ms());
                }
            }
            RxWatchdogAction::SilentAlert { silent_ms } => {
                eprintln!(
                    "[ohf-rx] WARNING: RX audio callbacks active but flat silent (< -100 dBFS) for {silent_ms} ms; check audio input / virtual audio routing."
                );
                let mut info = JsonMap::new();
                info.insert("silent_ms".into(), json!(silent_ms));
                info.insert(
                    "reopen_count".into(),
                    json!(rx_health.rx_reopen_count.load(Ordering::Relaxed)),
                );
                emit_rx_warning(&on_warning, "rx_audio_silent", info);
            }
            RxWatchdogAction::None => {}
        }

        match pcm.wait(Some(100)) {
            Ok(false) => continue,
            Ok(true) => {}
            Err(e) => {
                if e.errno() == libc::EPIPE {
                    rx_health.input_overflows.fetch_add(1, Ordering::Relaxed);
                }
                if pcm.try_recover(e, true).is_ok() {
                    if pcm.state() == State::Prepared {
                        let _ = pcm.start();
                    }
                    continue;
                }
                if !closed.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                    if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Capture)
                    {
                        if new_pcm.start().is_ok() {
                            if new_meta.rate != meta.rate {
                                handle = make_handler(new_meta.rate);
                            }
                            pcm = new_pcm;
                            meta = new_meta;
                        }
                    }
                }
                continue;
            }
        }

        let ch = meta.channels;
        let samples_needed = meta.period_frames * ch;
        let read_res = if meta.is_f32 {
            raw_f32.resize(samples_needed, 0.0);
            match pcm.io_f32() {
                Ok(io) => io.readi(&mut raw_f32).map(|frames| {
                    mono.clear();
                    let n = frames * ch;
                    if ch <= 1 {
                        mono.extend(raw_f32[..n].iter().map(|&s| s as f64));
                    } else {
                        let inv = 1.0 / (ch as f64);
                        for frame in raw_f32[..n].chunks_exact(ch) {
                            let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                            mono.push(sum * inv);
                        }
                    }
                }),
                Err(e) => Err(e),
            }
        } else {
            raw_i16.resize(samples_needed, 0);
            match pcm.io_i16() {
                Ok(io) => io.readi(&mut raw_i16).map(|frames| {
                    mono.clear();
                    let n = frames * ch;
                    if ch <= 1 {
                        mono.extend(raw_i16[..n].iter().map(|&s| (s as f64) / 32768.0));
                    } else {
                        let inv = 1.0 / ((ch as f64) * 32768.0);
                        for frame in raw_i16[..n].chunks_exact(ch) {
                            let sum: f64 = frame.iter().map(|&s| s as f64).sum();
                            mono.push(sum * inv);
                        }
                    }
                }),
                Err(e) => Err(e),
            }
        };

        match read_res {
            Ok(()) => {
                if !mono.is_empty() {
                    handle(&mono);
                }
            }
            Err(e) => {
                if e.errno() == libc::EPIPE {
                    rx_health.input_overflows.fetch_add(1, Ordering::Relaxed);
                }
                if pcm.try_recover(e, true).is_ok() {
                    if pcm.state() == State::Prepared {
                        let _ = pcm.start();
                    }
                } else if !closed.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(250));
                    if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Capture)
                    {
                        if new_pcm.start().is_ok() {
                            if new_meta.rate != meta.rate {
                                handle = make_handler(new_meta.rate);
                            }
                            pcm = new_pcm;
                            meta = new_meta;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn run_alsa_playback_thread(
    pcm_name: String,
    closed: Arc<AtomicBool>,
    tx_out: Arc<TxOutputShared>,
    init_tx: mpsc::SyncSender<Result<(), AudioError>>,
) {
    use alsa::pcm::State;

    let (mut pcm, mut meta) = match open_alsa_pcm(&pcm_name, alsa::Direction::Playback) {
        Ok(v) => v,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            return;
        }
    };
    tx_out.out_sr.store(meta.rate, Ordering::Relaxed);
    tx_out.stream_error.store(false, Ordering::SeqCst);
    let _ = init_tx.send(Ok(()));

    let mut mono_buf: Vec<f32> = Vec::new();
    let mut tap_buf: Vec<f64> = Vec::new();
    let mut out_f32: Vec<f32> = Vec::new();
    let mut out_i16: Vec<i16> = Vec::new();

    while !closed.load(Ordering::Relaxed) {
        // Reopen immediately if a TX playback timeout flagged `stream_error` externally.
        if tx_out.stream_error.load(Ordering::SeqCst) {
            eprintln!("[ohf-tx] ALSA output stream ({pcm_name}) flagged for recovery; reopening...");
            thread::sleep(Duration::from_millis(250));
            if closed.load(Ordering::Relaxed) {
                break;
            }
            if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Playback) {
                tx_out.out_sr.store(new_meta.rate, Ordering::Relaxed);
                tx_out.stream_error.store(false, Ordering::SeqCst);
                pcm = new_pcm;
                meta = new_meta;
            }
            continue;
        }

        let ch = meta.channels;
        let frames = meta.period_frames;
        let total_samples = frames * ch;

        if meta.is_f32 {
            out_f32.resize(total_samples, 0.0);
            tx_out.fill_f32(&mut out_f32, ch, &mut mono_buf, &mut tap_buf);
        } else {
            out_i16.resize(total_samples, 0);
            tx_out.fill_i16(&mut out_i16, ch, &mut mono_buf, &mut tap_buf);
        }

        let mut written_frames = 0usize;
        let mut need_reopen = false;
        while written_frames < frames && !closed.load(Ordering::Relaxed) {
            if tx_out.stream_error.load(Ordering::SeqCst) {
                need_reopen = true;
                break;
            }
            if pcm.state() == State::Running {
                match pcm.wait(Some(100)) {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(e) => {
                        if pcm.try_recover(e, true).is_err() {
                            need_reopen = true;
                            break;
                        }
                        continue;
                    }
                }
            }
            let sample_off = written_frames * ch;
            let write_res = if meta.is_f32 {
                pcm.io_f32().and_then(|io| io.writei(&out_f32[sample_off..]))
            } else {
                pcm.io_i16().and_then(|io| io.writei(&out_i16[sample_off..]))
            };
            match write_res {
                Ok(0) => thread::sleep(Duration::from_millis(5)),
                Ok(n) => written_frames += n,
                Err(e) => {
                    if pcm.try_recover(e, true).is_err() {
                        need_reopen = true;
                        break;
                    }
                }
            }
        }

        if need_reopen && !closed.load(Ordering::Relaxed) {
            tx_out.stream_error.store(true, Ordering::SeqCst);
            eprintln!("[ohf-tx] ALSA output stream ({pcm_name}) lost; attempting reopen...");
            thread::sleep(Duration::from_millis(250));
            if let Ok((new_pcm, new_meta)) = open_alsa_pcm(&pcm_name, alsa::Direction::Playback) {
                tx_out.out_sr.store(new_meta.rate, Ordering::Relaxed);
                tx_out.stream_error.store(false, Ordering::SeqCst);
                pcm = new_pcm;
                meta = new_meta;
            }
        }
    }
}

/// Cross-platform live 48 kHz soundcard backend powered by `cpal` (plus direct Linux `pipewire-alsa`
/// node routing via `alsa`).
pub struct SoundcardRigBackend {
    tx_out: Arc<TxOutputShared>,
    ptt: Arc<PttWatchdog>,
    cat: CatPoller,
    ptt_lead_ms: f64,
    ptt_tail_ms: f64,
    tx_gain_bits: Arc<AtomicU64>,
    manual_freq_hz: Mutex<Option<f64>>,
    narrow_slots_hz: Mutex<Vec<f32>>,

    closed: Arc<AtomicBool>,
    tx_active: Arc<AtomicBool>,
    qsy_in_progress: Arc<AtomicUsize>,
    tx_abort: Arc<AtomicBool>,
    tx_abort_cv: Arc<(Mutex<()>, Condvar)>,
    tx_inhibit: AtomicBool,
    tx_stopped: AtomicBool,
    last_tx_aborted: AtomicBool,
    last_tx_keyed: AtomicBool,
    tx_audio_errors: Arc<AtomicU64>,
    /// Set after warning about an unconfirmed PTT key; cleared by the next confirmed key.
    ptt_unconfirmed_warned: AtomicBool,
    last_tx_error: Arc<Mutex<Option<String>>>,
    active_tx_audio_error: Arc<Mutex<Option<String>>>,
    tx_lock: Mutex<()>,
    /// `true` while the burst that owns the transmitter is an OHFD beacon, so
    /// [`Self::abort_long_beacon`] can never abort an engine (L2) frame by mistake.
    beacon_owns_tx: AtomicBool,

    detector: Arc<Mutex<MultiSlotBurstDetector>>,
    channel_busy_flag: Arc<AtomicBool>,
    burst_active_flag: Arc<AtomicBool>,
    /// `(center_hz, narrow)` of each burst being captured, published with `burst_active_flag` (#62).
    burst_spans: Arc<Mutex<Vec<(f64, bool)>>>,

    rx_q: Arc<RxBurstQueue>,
    raw_rx_depth: Arc<AtomicUsize>,
    rx_health: Arc<RxHealthState>,
    levels: Arc<Mutex<(VecDeque<f64>, VecDeque<f64>)>>,
    clip_probe_active: Arc<AtomicBool>,
    clip_probe_buf: Arc<Mutex<Vec<f64>>>,
    probe_accum: Arc<Mutex<ProbeAccum>>,
    on_audio_tap: Arc<Mutex<Option<AudioTapFn>>>,
    on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>>,

    in_stream_thread: Mutex<Option<JoinHandle<()>>>,
    out_stream_thread: Mutex<Option<JoinHandle<()>>>,
    proc_thread: Mutex<Option<JoinHandle<()>>>,
    tap_thread: Mutex<Option<JoinHandle<()>>>,
}

impl SoundcardRigBackend {
    pub fn open(cfg: SoundcardConfig) -> Result<Self, AudioError> {
        let host = cpal::default_host();
        let in_target = resolve_audio_target(&host, cfg.input_device.as_deref(), true)?;
        let out_target = resolve_audio_target(&host, cfg.output_device.as_deref(), false)?;

        let closed = Arc::new(AtomicBool::new(false));
        let tx_active = Arc::new(AtomicBool::new(false));
        let qsy_in_progress = Arc::new(AtomicUsize::new(0));
        let tx_abort = Arc::new(AtomicBool::new(false));
        let tx_abort_cv = Arc::new((Mutex::new(()), Condvar::new()));
        let tx_audio_errors = Arc::new(AtomicU64::new(0));
        let last_tx_error = Arc::new(Mutex::new(None::<String>));
        let active_tx_audio_error = Arc::new(Mutex::new(None::<String>));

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

        let detector = {
            let mut msd = MultiSlotBurstDetector::new(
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
            );
            msd.busy_detector.set_ml_mode(cfg.busy_ml_mode);
            Arc::new(Mutex::new(msd))
        };
        let channel_busy_flag = Arc::new(AtomicBool::new(false));
        let burst_active_flag = Arc::new(AtomicBool::new(false));
        let burst_spans = Arc::new(Mutex::new(Vec::<(f64, bool)>::new()));

        let rx_q = Arc::new(RxBurstQueue::new());
        let (raw_tx, raw_rx) = mpsc::sync_channel::<Vec<f64>>(RX_QUEUE_CAPACITY);
        let (tap_tx, tap_rx) = mpsc::sync_channel::<Vec<f64>>(RX_TAP_QUEUE_CAPACITY);
        let raw_rx_depth = Arc::new(AtomicUsize::new(0));
        let rx_health = Arc::new(RxHealthState::new());
        let levels = Arc::new(Mutex::new((VecDeque::new(), VecDeque::new())));
        let clip_probe_active = Arc::new(AtomicBool::new(false));
        let clip_probe_buf = Arc::new(Mutex::new(Vec::new()));
        let probe_accum = Arc::new(Mutex::new(ProbeAccum::default()));
        let on_audio_tap: Arc<Mutex<Option<AudioTapFn>>> = Arc::new(Mutex::new(None));
        let on_audio_warning: Arc<Mutex<Option<AudioWarningFn>>> = Arc::new(Mutex::new(None));

        let tx_out = Arc::new(TxOutputShared::new(
            Arc::clone(&tx_gain_bits),
            Arc::clone(&tx_abort),
            Arc::clone(&closed),
            Arc::clone(&tx_abort_cv),
            Arc::clone(&on_audio_tap),
        ));

        let closed_c = Arc::clone(&closed);
        let tx_act_c = Arc::clone(&tx_active);
        let raw_tx_c = raw_tx;
        let tap_tx_c = tap_tx;
        let depth_c = Arc::clone(&raw_rx_depth);
        let health_c = Arc::clone(&rx_health);
        let levels_c = Arc::clone(&levels);
        let clip_act_c = Arc::clone(&clip_probe_active);
        let clip_buf_c = Arc::clone(&clip_probe_buf);
        let probe_c = Arc::clone(&probe_accum);

        let make_callback_handler = move |in_sr: u32| -> RxSampleHandler {
            let closed_h = Arc::clone(&closed_c);
            let tx_act_h = Arc::clone(&tx_act_c);
            let raw_tx_h = raw_tx_c.clone();
            let tap_tx_h = tap_tx_c.clone();
            let depth_h = Arc::clone(&depth_c);
            let health_h = Arc::clone(&health_c);
            let levels_h = Arc::clone(&levels_c);
            let clip_act_h = Arc::clone(&clip_act_c);
            let clip_buf_h = Arc::clone(&clip_buf_c);
            let probe_h = Arc::clone(&probe_c);
            let mut accum: Vec<f64> = Vec::with_capacity(RX_BLOCK_SAMPLES * 2);
            let mut resampler = if in_sr != AUDIO_FS_HZ {
                Some(SincResampler::new(in_sr, AUDIO_FS_HZ))
            } else {
                None
            };

            Box::new(move |mono_samples: &[f64]| {
                if closed_h.load(Ordering::Relaxed) {
                    accum.clear();
                    return;
                }
                // Record live OS capture callbacks before checking `tx_active` so the RX stall
                // watchdog and startup probe always observe genuine callback liveness.
                health_h.note_rx_callback(mono_samples.len());
                if tx_act_h.load(Ordering::Relaxed) {
                    accum.clear();
                    return;
                }
                // Rail-clip probe reads the device's raw samples: the resampler's band limiting rings
                // around flat tops and hides upstream clipping (PR #92 review).
                if clip_act_h.load(Ordering::Acquire) {
                    if let Ok(mut buf) = clip_buf_h.try_lock() {
                        if buf.len() < (in_sr as usize) * 2 {
                            buf.extend_from_slice(mono_samples);
                        }
                    }
                }
                if !mono_samples.is_empty() {
                    let mut cb_pk = 0.0_f64;
                    let mut cb_sq = 0.0_f64;
                    for &s in mono_samples {
                        let a = s.abs();
                        if a > cb_pk {
                            cb_pk = a;
                        }
                        cb_sq += s * s;
                    }
                    health_h.note_rx_level(cb_pk);
                    if let Ok(mut pa) = probe_h.try_lock() {
                        if cb_pk > pa.peak {
                            pa.peak = cb_pk;
                        }
                        pa.sum_sq += cb_sq;
                        pa.samples = pa.samples.saturating_add(mono_samples.len() as u64);
                    }
                }
                if let Some(ref mut rs) = resampler {
                    let converted = rs.process(mono_samples);
                    accum.extend_from_slice(&converted);
                } else {
                    accum.extend_from_slice(mono_samples);
                }
                while accum.len() >= RX_BLOCK_SAMPLES {
                    let blk: Vec<f64> = accum.drain(..RX_BLOCK_SAMPLES).collect();
                    let mut pk = 0.0_f64;
                    let mut sum_sq = 0.0_f64;
                    for &s in &blk {
                        let a = s.abs();
                        if a > pk {
                            pk = a;
                        }
                        sum_sq += s * s;
                    }
                    health_h.note_rx_level(pk);
                    let rm = (sum_sq / (blk.len() as f64)).sqrt();
                    {
                        let mut lv = levels_h.lock().unwrap_or_else(|e| e.into_inner());
                        lv.0.push_back(pk);
                        lv.1.push_back(rm);
                        if lv.0.len() > 12 {
                            lv.0.pop_front();
                            lv.1.pop_front();
                        }
                    }
                    // Every captured RX block goes to the tap worker on its own queue: the waterfall and the coherent OHFD receiver must not lose
                    // blocks when the burst detector falls behind (PR #97 review).
                    if tap_tx_h.try_send(blk.clone()).is_err() {
                        health_h.rx_tap_drops.fetch_add(1, Ordering::Relaxed);
                    }
                    match raw_tx_h.try_send(blk) {
                        Ok(()) => {
                            depth_h.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(_) => {
                            health_h.rx_queue_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            })
        };

        // Own the input stream on its own dedicated thread so `Stream`/`PCM` is created, played,
        // recovered on error/stall, and dropped on the exact same thread (satisfies WASAPI/CoreAudio/ALSA
        // thread affinity without needing any `unsafe impl Send/Sync`).
        let (in_init_tx, in_init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let closed_in = Arc::clone(&closed);
        let tx_act_in = Arc::clone(&tx_active);
        let cv_in = Arc::clone(&tx_abort_cv);
        let health_in = Arc::clone(&rx_health);
        let warn_in = Arc::clone(&on_audio_warning);
        let in_stream_thread = thread::Builder::new()
            .name("ohf-rig-in".into())
            .spawn(move || {
                let make_handler = make_callback_handler;
                match in_target {
                    AudioTarget::Cpal(in_dev) => {
                        let mut stream_opt =
                            match build_cpal_input_stream(&in_dev, &health_in, &cv_in, &make_handler)
                            {
                                Ok(s) => Some(s),
                                Err(e) => {
                                    let _ = in_init_tx.send(Err(e));
                                    return;
                                }
                            };
                        let _ = in_init_tx.send(Ok(()));
                        let mut watchdog = RxStallWatchdog::new(
                            RX_STALL_TIMEOUT_MS,
                            RX_SILENT_WARN_MS,
                            RX_REOPEN_BASE_COOLDOWN_MS,
                            RX_REOPEN_MAX_COOLDOWN_MS,
                        );
                        let mut g = cv_in.0.lock().unwrap_or_else(|e| e.into_inner());
                        while !closed_in.load(Ordering::Relaxed) {
                            let (ng, _) = cv_in
                                .1
                                .wait_timeout(g, Duration::from_millis(200))
                                .unwrap_or_else(|e| e.into_inner());
                            g = ng;
                            if closed_in.load(Ordering::Relaxed) {
                                break;
                            }
                            let tx_act = tx_act_in.load(Ordering::SeqCst);
                            // Only consume `input_stream_error` when not transmitting so an OS
                            // stream error arriving mid-TX is handled right after TX ends.
                            let stream_err = if tx_act {
                                false
                            } else {
                                health_in.input_stream_error.swap(false, Ordering::SeqCst)
                            };
                            let (stalled, silent, action) = watchdog.evaluate(
                                health_in.elapsed_ms(),
                                tx_act,
                                stream_err,
                                health_in.last_callback_ms.load(Ordering::Relaxed),
                                health_in.last_nonzero_rx_ms.load(Ordering::Relaxed),
                                health_in.last_tx_end_ms.load(Ordering::Relaxed),
                            );
                            health_in.rx_stalled.store(stalled, Ordering::Relaxed);
                            health_in.rx_silent.store(silent, Ordering::Relaxed);
                            match action {
                                RxWatchdogAction::Reopen { reason, stalled_ms } => {
                                    drop(g);
                                    let stalls =
                                        health_in.rx_stalls.fetch_add(1, Ordering::Relaxed) + 1;
                                    let reopens =
                                        health_in.rx_reopen_count.fetch_add(1, Ordering::Relaxed)
                                            + 1;
                                    eprintln!(
                                        "[ohf-rx] WARNING: RX audio stall ({reason}, {stalled_ms} ms without callbacks); reopening input stream (attempt #{reopens})..."
                                    );
                                    let mut info = JsonMap::new();
                                    info.insert("reason".into(), json!(reason));
                                    info.insert("stalled_ms".into(), json!(stalled_ms));
                                    info.insert("stalls".into(), json!(stalls));
                                    info.insert("reopen_count".into(), json!(reopens));
                                    emit_rx_warning(&warn_in, "rx_audio_stall", info);

                                    stream_opt.take();
                                    thread::sleep(Duration::from_millis(200));
                                    // Anchor `last_reopen_ms` after tearing down the old stream so
                                    // any final callback from the dying stream can never satisfy
                                    // `last_cb_ms > last_reopen_ms` and falsely claim recovery.
                                    watchdog.note_reopen_anchor(health_in.elapsed_ms());
                                    if !closed_in.load(Ordering::Relaxed) {
                                        match build_cpal_input_stream(
                                            &in_dev,
                                            &health_in,
                                            &cv_in,
                                            &make_handler,
                                        ) {
                                            Ok(new_stream) => {
                                                eprintln!(
                                                    "[ohf-rx] Input audio stream reopened (attempt #{reopens})."
                                                );
                                                stream_opt = Some(new_stream);
                                            }
                                            Err(e) => {
                                                eprintln!(
                                                    "[ohf-rx] Input audio stream reopen failed: {e}"
                                                );
                                                watchdog.note_reopen_anchor(health_in.elapsed_ms());
                                            }
                                        }
                                    }
                                    g = cv_in.0.lock().unwrap_or_else(|e| e.into_inner());
                                }
                                RxWatchdogAction::SilentAlert { silent_ms } => {
                                    drop(g);
                                    eprintln!(
                                        "[ohf-rx] WARNING: RX audio callbacks active but flat silent (< -100 dBFS) for {silent_ms} ms; check audio input mute/routing or rig AF level."
                                    );
                                    let mut info = JsonMap::new();
                                    info.insert("silent_ms".into(), json!(silent_ms));
                                    info.insert(
                                        "reopen_count".into(),
                                        json!(health_in.rx_reopen_count.load(Ordering::Relaxed)),
                                    );
                                    emit_rx_warning(&warn_in, "rx_audio_silent", info);
                                    g = cv_in.0.lock().unwrap_or_else(|e| e.into_inner());
                                }
                                RxWatchdogAction::None => {}
                            }
                        }
                        drop(g);
                        drop(stream_opt);
                    }
                    #[cfg(target_os = "linux")]
                    AudioTarget::AlsaDirect { pcm_name } => {
                        run_alsa_capture_thread(
                            pcm_name,
                            closed_in,
                            tx_act_in,
                            health_in,
                            warn_in,
                            in_init_tx,
                            make_handler,
                        );
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        match in_init_rx.recv() {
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

        // Spawn persistent TX output stream thread (mirrors `in_stream_thread`).
        let (out_init_tx, out_init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let closed_out = Arc::clone(&closed);
        let cv_out = Arc::clone(&tx_abort_cv);
        let tx_out_thread = Arc::clone(&tx_out);
        let out_stream_thread = thread::Builder::new()
            .name("ohf-rig-out".into())
            .spawn(move || match out_target {
                AudioTarget::Cpal(out_dev) => {
                    let mut stream_opt = match build_cpal_output_stream(&out_dev, &tx_out_thread) {
                        Ok((s, _)) => Some(s),
                        Err(e) => {
                            let _ = out_init_tx.send(Err(e));
                            return;
                        }
                    };
                    let _ = out_init_tx.send(Ok(()));
                    let mut g = cv_out.0.lock().unwrap();
                    while !closed_out.load(Ordering::Relaxed) {
                        let (ng, _) =
                            cv_out.1.wait_timeout(g, Duration::from_millis(200)).unwrap();
                        g = ng;
                        if closed_out.load(Ordering::Relaxed) {
                            break;
                        }
                        if tx_out_thread.stream_error.load(Ordering::SeqCst) {
                            drop(g);
                            stream_opt.take();
                            thread::sleep(Duration::from_millis(250));
                            if !closed_out.load(Ordering::Relaxed) {
                                if let Ok((new_stream, _)) =
                                    build_cpal_output_stream(&out_dev, &tx_out_thread)
                                {
                                    stream_opt = Some(new_stream);
                                }
                            }
                            g = cv_out.0.lock().unwrap();
                        }
                    }
                    drop(g);
                    drop(stream_opt);
                }
                #[cfg(target_os = "linux")]
                AudioTarget::AlsaDirect { pcm_name } => {
                    run_alsa_playback_thread(pcm_name, closed_out, tx_out_thread, out_init_tx);
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        match out_init_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                closed.store(true, Ordering::SeqCst);
                {
                    let _g = tx_abort_cv.0.lock().unwrap();
                    tx_abort_cv.1.notify_all();
                }
                let _ = in_stream_thread.join();
                let _ = out_stream_thread.join();
                ptt.close();
                return Err(e);
            }
            Err(_) => {
                closed.store(true, Ordering::SeqCst);
                {
                    let _g = tx_abort_cv.0.lock().unwrap();
                    tx_abort_cv.1.notify_all();
                }
                let _ = in_stream_thread.join();
                let _ = out_stream_thread.join();
                ptt.close();
                return Err(AudioError::Stream(
                    "output audio thread exited during init".into(),
                ));
            }
        }

        // Spawn RX DSP worker thread
        let closed_w = Arc::clone(&closed);
        let tx_act_w = Arc::clone(&tx_active);
        let det_w = Arc::clone(&detector);
        let busy_w = Arc::clone(&channel_busy_flag);
        let burst_w = Arc::clone(&burst_active_flag);
        let spans_w = Arc::clone(&burst_spans);
        let rx_q_w = Arc::clone(&rx_q);
        let depth_w = Arc::clone(&raw_rx_depth);
        let health_w = Arc::clone(&rx_health);
        let warn_w = Arc::clone(&on_audio_warning);

        // RX audio tap worker (waterfall + OHFD): runs the tap off the real-time capture callback
        // so telemetry/OHFD locks can never stall capture, and off the detector worker so a
        // detector backlog can never starve it.
        let tap_w = Arc::clone(&on_audio_tap);
        let closed_tap = Arc::clone(&closed);
        let tap_thread = thread::Builder::new()
            .name("ohf-rig-tap".into())
            .spawn(move || {
                while !closed_tap.load(Ordering::Relaxed) {
                    let blk = match tap_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok(b) => b,
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };
                    if let Some(cb) = tap_w.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                        cb(&blk, false);
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let proc_thread = thread::Builder::new()
            .name("ohf-rig-rx".into())
            .spawn(move || {
                while !closed_w.load(Ordering::Relaxed) {
                    let warn_cb = warn_w.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
                        let mut d = det_w.lock().unwrap_or_else(|e| e.into_inner());
                        d.reset();
                        busy_w.store(false, Ordering::Relaxed);
                        burst_w.store(false, Ordering::Relaxed);
                        spans_w.lock().unwrap_or_else(|e| e.into_inner()).clear();
                        continue;
                    }
                    let depth = depth_w.load(Ordering::Relaxed);
                    let shed = health_w.note_backlog(depth);
                    let pkts = {
                        let mut d = det_w.lock().unwrap_or_else(|e| e.into_inner());
                        let out = d.push(&blk, shed);
                        busy_w.store(d.is_channel_busy(), Ordering::Relaxed);
                        *spans_w.lock().unwrap_or_else(|e| e.into_inner()) =
                            d.active_burst_spans();
                        burst_w.store(d.is_burst_active(), Ordering::Relaxed);
                        out
                    };
                    for pkt in pkts {
                        rx_q_w.push(pkt);
                    }
                }
            })
            .map_err(|e| AudioError::Stream(e.to_string()))?;

        let narrow_slots_f32: Vec<f32> = detector
            .lock()
            .unwrap()
            .narrow_slots_hz
            .iter()
            .map(|&f| f as f32)
            .collect();

        Ok(Self {
            tx_out,
            ptt,
            cat,
            ptt_lead_ms: cfg.ptt_lead_ms,
            ptt_tail_ms: cfg.ptt_tail_ms,
            tx_gain_bits,
            manual_freq_hz: Mutex::new(cfg.manual_freq_hz.filter(|&f| f.is_finite() && f > 0.0)),
            narrow_slots_hz: Mutex::new(narrow_slots_f32),
            closed,
            tx_active,
            qsy_in_progress,
            tx_abort,
            tx_abort_cv,
            tx_inhibit: AtomicBool::new(false),
            tx_stopped: AtomicBool::new(false),
            last_tx_aborted: AtomicBool::new(false),
            last_tx_keyed: AtomicBool::new(false),
            tx_audio_errors,
            ptt_unconfirmed_warned: AtomicBool::new(false),
            last_tx_error,
            active_tx_audio_error,
            tx_lock: Mutex::new(()),
            beacon_owns_tx: AtomicBool::new(false),
            detector,
            channel_busy_flag,
            burst_active_flag,
            burst_spans,
            rx_q,
            raw_rx_depth,
            rx_health,
            levels,
            clip_probe_active,
            clip_probe_buf,
            probe_accum,
            on_audio_tap,
            on_audio_warning,
            in_stream_thread: Mutex::new(Some(in_stream_thread)),
            out_stream_thread: Mutex::new(Some(out_stream_thread)),
            proc_thread: Mutex::new(Some(proc_thread)),
            tap_thread: Mutex::new(Some(tap_thread)),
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

    fn wait_for_output_stream_ready(&self) -> Result<(), AudioError> {
        if !self.tx_out.stream_error.load(Ordering::SeqCst) {
            return Ok(());
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        while self.tx_out.stream_error.load(Ordering::SeqCst) {
            if self.tx_abort.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
                return Err(AudioError::Stream("TX aborted while output stream recovering".into()));
            }
            if Instant::now() >= deadline {
                return Err(AudioError::Stream("persistent output stream unavailable".into()));
            }
            thread::sleep(Duration::from_millis(25));
        }
        Ok(())
    }

    fn record_tx_audio_error(&self, stage: &str, err_msg: &str, publish: bool) {
        let total = self.tx_audio_errors.fetch_add(1, Ordering::Relaxed) + 1;
        *self
            .active_tx_audio_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(err_msg.to_owned());
        if publish {
            *self
                .last_tx_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(err_msg.to_owned());
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        }
        eprintln!("[ohf-tx] TX audio error ({stage}): {err_msg} (total={total})");
        let mut info = JsonMap::new();
        info.insert("stage".into(), json!(stage));
        info.insert("error".into(), json!(err_msg));
        info.insert("count".into(), json!(total));
        emit_rx_warning(&self.on_audio_warning, "tx_audio_error", info);
    }

    fn clear_tx_audio_error(&self, publish: bool) {
        *self
            .active_tx_audio_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        if publish {
            *self
                .last_tx_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    /// Key PTT for a burst. An unconfirmed key (`Ok(false)`) still transmits, as before PR #97:
    /// CI-V without an ACK in time (or an Icom that NAKs `1C 00` and is keyed by VOX), rigctld
    /// answering anything but `RPRT 0`, or a Kenwood CAT write failure can all return it while
    /// the rig is keyed some other way. Only a driver error refuses the burst. The operator is
    /// warned once per run of unconfirmed keys (PR #97 review).
    fn key_ptt_for_tx(&self) -> Result<(), String> {
        let outcome = classify_ptt_key(self.ptt.set_ptt(true));
        match &outcome {
            PttKeyOutcome::Keyed => {
                self.ptt_unconfirmed_warned.store(false, Ordering::SeqCst);
            }
            PttKeyOutcome::Unconfirmed => {
                if !self.ptt_unconfirmed_warned.swap(true, Ordering::SeqCst) {
                    eprintln!(
                        "[ohf-tx] WARNING: PTT key not confirmed by the rig; sending audio anyway (VOX or rig may still key)."
                    );
                    let mut info = JsonMap::new();
                    info.insert("stage".into(), json!("ptt_key"));
                    emit_rx_warning(&self.on_audio_warning, "ptt_unconfirmed", info);
                }
            }
            PttKeyOutcome::Failed(_) => {}
        }
        match outcome {
            PttKeyOutcome::Keyed | PttKeyOutcome::Unconfirmed => Ok(()),
            PttKeyOutcome::Failed(e) => Err(e),
        }
    }

    fn try_acquire_tx_guard(&self) -> Option<TxActiveGuard<'_>> {
        let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.qsy_in_progress.load(Ordering::SeqCst) > 0 {
            return None;
        }
        if self
            .tx_active
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        Some(TxActiveGuard {
            backend: self,
            ptt_keyed: false,
        })
    }

    fn play_oneshot_buffer(&self, samples_48k: &[f64]) -> Result<(), AudioError> {
        if samples_48k.is_empty()
            || self.tx_abort.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        self.wait_for_output_stream_ready()?;
        let out_sr = self.tx_out.sample_rate();
        let buf: Arc<Vec<f32>> = Arc::new(
            SincResampler::resample_buffer(samples_48k, AUDIO_FS_HZ, out_sr)
                .into_iter()
                .map(|v| v as f32)
                .collect(),
        );
        let done = Arc::new(AtomicBool::new(false));
        self.tx_out.start_oneshot(Arc::clone(&buf), Arc::clone(&done));

        let hard_deadline = Instant::now()
            + Duration::from_secs_f64((buf.len() as f64) / (out_sr as f64) + 3.0);
        let mut timed_out = false;
        let mut stream_failed = false;
        let mut g = self.tx_abort_cv.0.lock().unwrap_or_else(|e| e.into_inner());
        while !done.load(Ordering::SeqCst)
            && !self.tx_abort.load(Ordering::SeqCst)
            && !self.closed.load(Ordering::SeqCst)
        {
            if self.tx_out.stream_error.load(Ordering::SeqCst) {
                stream_failed = true;
                break;
            }
            let Some(rem) = hard_deadline.checked_duration_since(Instant::now()) else {
                eprintln!(
                    "[ohf-tx] WARNING: TX OutputStream wait timed out; forcing output stream recovery."
                );
                timed_out = true;
                break;
            };
            let (ng, _) = self
                .tx_abort_cv
                .1
                .wait_timeout(g, rem.min(Duration::from_millis(50)))
                .unwrap_or_else(|e| e.into_inner());
            g = ng;
        }
        drop(g);
        self.tx_out.clear_job();
        if stream_failed {
            return Err(AudioError::Stream(
                "TX output stream error during playback".into(),
            ));
        }
        if timed_out {
            // Trigger output stream reopen in `out_stream_thread` so subsequent bursts recover.
            self.tx_out.stream_error.store(true, Ordering::SeqCst);
            self.tx_out.notify_waiters();
            return Err(AudioError::Stream(
                "TX output stream timed out waiting for playback completion".into(),
            ));
        }
        Ok(())
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.tx_stopped.store(true, Ordering::SeqCst);
        self.tx_abort.store(true, Ordering::SeqCst);
        self.tx_out.clear_job();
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
        if let Some(h) = self.out_stream_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        self.ptt.close();
        if let Some(h) = self.proc_thread.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.tap_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }

    /// Transmit a long constant-envelope deep-SNR beacon (`OHFD30`/`OHFD60`/`OHFD120`),
    /// temporarily extending the [`PttWatchdog`] TOT to `duration + 5 s` (max `125 s`) via an
    /// RAII guard so the safety watchdog always remains active and restores automatically.
    /// Returns `true` if this call actually keyed PTT, or `false` if skipped (busy/aborted/held).
    ///
    /// `abort` is the caller's own per-beacon abort request (PR #100 review): it is checked when
    /// this call claims the transmitter, so an operator abort that lands before keying is never
    /// wiped by the claim's reset of the shared `tx_abort` flag. Pair it with
    /// [`Self::abort_long_beacon`] to stop a beacon that is already on air.
    pub fn transmit_long_beacon(&self, usb_audio: &[f64], abort: &AtomicBool) -> bool {
        if usb_audio.is_empty()
            || abort.load(Ordering::SeqCst)
            || self.tx_active.load(Ordering::SeqCst)
            || self.tx_inhibit.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
        {
            return false;
        }
        let dur_sec = (usb_audio.len() as f64) / (AUDIO_FS_HZ as f64);
        let _guard = self.ptt.with_extended_timeout(dur_sec + 5.0);
        // Use this call's own outcome: the shared `last_tx_*` flags belong to the engine thread.
        let out = self.transmit_burst(usb_audio, Some(abort));
        out.started && out.keyed && !out.aborted
    }

    /// Stop the OHFD beacon currently on air (unkey PTT and wake the playback wait). Does nothing
    /// when the transmitter is idle or owned by an engine frame, and never touches the engine's
    /// `last_tx_*` status. Set the beacon's `abort` flag *before* calling this: together with the
    /// check in `transmit_burst` that guarantees a beacon about to key sees the request.
    ///
    /// Serialized under `tx_lock` against `transmit_burst()`'s ownership claim, keying, and
    /// release so an abort racing with beacon completion can never touch a subsequent L2 frame.
    pub fn abort_long_beacon(&self) {
        let _g = self.tx_lock.lock().unwrap();
        if !self.beacon_owns_tx.load(Ordering::SeqCst) {
            return;
        }
        self.tx_abort.store(true, Ordering::SeqCst);
        {
            let _cv = self.tx_abort_cv.0.lock().unwrap();
            self.tx_abort_cv.1.notify_all();
        }
        let _ = self.ptt.set_ptt(false);
    }

    /// One-shot burst playback shared by the engine's `transmit()` and `transmit_long_beacon()`.
    ///
    /// Returns this call's own outcome. With `beacon_abort = Some(..)` (OHFD beacons running on
    /// their own thread) the shared `last_tx_keyed` / `last_tx_aborted` flags the engine reads
    /// after its own `transmit()` are left untouched, so a beacon can never overwrite an engine
    /// frame's status.
    fn transmit_burst(&self, usb_audio: &[f64], beacon_abort: Option<&AtomicBool>) -> BurstOutcome {
        let publish = beacon_abort.is_none();
        let mut keyed = false;
        let mut aborted;
        let mut tx_guard = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.qsy_in_progress.load(Ordering::SeqCst) > 0
                || self
                    .tx_active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                // Refuse overlapping TX (or TX colliding with an in-flight CAT QSY) rather than
                // clobbering `tx_out` or unkeying an active TX. The refused caller sees
                // "not keyed, aborted" so it retries cleanly.
                return BurstOutcome {
                    started: false,
                    keyed: false,
                    aborted: true,
                };
            }
            aborted = self.tx_stopped.load(Ordering::SeqCst);
            self.tx_abort.store(aborted, Ordering::SeqCst);
            if let Some(req) = beacon_abort {
                // Publish ownership, then re-check the beacon's own abort request (both SeqCst).
                // `abort_long_beacon` sets the request first and checks ownership second, so
                // either it sees this burst and sets `tx_abort`, or this load sees its request.
                self.beacon_owns_tx.store(true, Ordering::SeqCst);
                if req.load(Ordering::SeqCst) {
                    aborted = true;
                    self.tx_abort.store(true, Ordering::SeqCst);
                }
            }
            if publish {
                self.last_tx_aborted.store(aborted, Ordering::SeqCst);
                *self
                    .last_tx_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
            }
            TxActiveGuard {
                backend: self,
                ptt_keyed: false,
            }
        };
        let wd_before = self.ptt.trip_count();
        let mut ptt_attempted = false;
        let mut had_tx_error = false;
        if publish {
            self.last_tx_keyed.store(false, Ordering::SeqCst);
        }

        {
            self.detector
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reset();
            self.channel_busy_flag.store(false, Ordering::Relaxed);
            self.burst_active_flag.store(false, Ordering::Relaxed);
            self.burst_spans
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }

        let gain = self.get_tx_gain();
        let is_vox = self.ptt.is_vox();
        // Persistent output stream only needs a minimal 20 ms leading zero frame (avoiding
        // double-counting with ptt_lead_ms or burning 100 ms of silent zeros on VOX); tail_n
        // flushes the OS DAC ring buffer cleanly before PTT release.
        let lead_n = (0.02 * (AUDIO_FS_HZ as f64)) as usize;
        let tail_n = ((if is_vox { 0.15 } else { 0.16 }) * (AUDIO_FS_HZ as f64)) as usize;
        let mut out = Vec::with_capacity(lead_n + usb_audio.len() + tail_n);
        out.resize(lead_n, 0.0);
        for &s in usb_audio {
            out.push((s * gain).clamp(-0.99, 0.99));
        }
        out.resize(out.len() + tail_n, 0.0);

        let mut ptt_key_err: Option<String> = None;
        let can_key = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                aborted = true;
                if publish {
                    self.last_tx_aborted.store(true, Ordering::SeqCst);
                }
                false
            } else {
                ptt_attempted = true;
                tx_guard.ptt_keyed = true;
                match self.key_ptt_for_tx() {
                    Ok(()) => {
                        keyed = true;
                        if publish {
                            self.last_tx_keyed.store(true, Ordering::SeqCst);
                        }
                        true
                    }
                    Err(e) => {
                        aborted = true;
                        had_tx_error = true;
                        ptt_key_err = Some(e);
                        false
                    }
                }
            }
        };
        if let Some(err) = ptt_key_err {
            self.record_tx_audio_error("ptt_key", &err, publish);
        }

        if can_key {
            if self.ptt_lead_ms > 0.0 {
                self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
            }
            if !self.tx_abort.load(Ordering::SeqCst) {
                if let Some(cb) = self
                    .on_audio_tap
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
                {
                    cb(&out, true);
                }
                if let Err(e) = self.play_oneshot_buffer(&out) {
                    aborted = true;
                    had_tx_error = true;
                    self.record_tx_audio_error("oneshot_playback", &e.to_string(), publish);
                }
            }
            if !had_tx_error && !self.tx_abort.load(Ordering::SeqCst) && self.ptt_tail_ms > 0.0 {
                self.wait_abortable(Duration::from_secs_f64(self.ptt_tail_ms / 1000.0));
            }
        }

        if self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before {
            aborted = true;
            if publish {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            }
        }
        if !aborted && !had_tx_error && keyed {
            self.clear_tx_audio_error(publish);
        }
        if ptt_attempted {
            let _ = self.ptt.set_ptt(false);
            tx_guard.ptt_keyed = false;
            if !is_vox {
                thread::sleep(Duration::from_millis(40));
            }
        }
        // `tx_guard` drop resets detector/flags, marks `last_tx_end_ms`, and clears
        // `beacon_owns_tx` + `tx_active` under `tx_lock`.
        drop(tx_guard);
        BurstOutcome {
            started: true,
            keyed,
            aborted,
        }
    }

}

/// RAII guard that guarantees `tx_active` is cleared, `tx_out` is silenced, PTT is unkeyed if
/// still keyed, detector transient buffers are reset, and `last_tx_end_ms` is recorded on every
/// return path (including panics).
struct TxActiveGuard<'a> {
    backend: &'a SoundcardRigBackend,
    ptt_keyed: bool,
}

impl Drop for TxActiveGuard<'_> {
    fn drop(&mut self) {
        self.backend.tx_out.clear_job();
        if self.ptt_keyed {
            let _ = catch_unwind(AssertUnwindSafe(|| {
                let _ = self.backend.ptt.set_ptt(false);
            }));
            self.ptt_keyed = false;
        }
        {
            let mut d = self
                .backend
                .detector
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            d.reset();
        }
        self.backend
            .channel_busy_flag
            .store(false, Ordering::Relaxed);
        self.backend
            .burst_active_flag
            .store(false, Ordering::Relaxed);
        self.backend
            .burst_spans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.backend.rx_health.note_tx_end();
        {
            let _g = self
                .backend
                .tx_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            self.backend.beacon_owns_tx.store(false, Ordering::SeqCst);
            self.backend.tx_active.store(false, Ordering::SeqCst);
        }
    }
}

/// How a PTT key attempt ended (PR #97 review).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PttKeyOutcome {
    /// The driver confirmed the key.
    Keyed,
    /// The driver reported no confirmation (`Ok(false)`); the burst still transmits.
    Unconfirmed,
    /// The driver returned an I/O or protocol error; the burst is refused.
    Failed(String),
}

fn classify_ptt_key(res: Result<bool, crate::ptt::PttError>) -> PttKeyOutcome {
    match res {
        Ok(true) => PttKeyOutcome::Keyed,
        Ok(false) => PttKeyOutcome::Unconfirmed,
        Err(e) => PttKeyOutcome::Failed(format!("PTT key failed: {e}")),
    }
}

/// RAII guard preventing TX from keying concurrently while one or more CAT QSYs are in flight.
struct QsyInProgressGuard<'a> {
    count: &'a AtomicUsize,
}

impl<'a> QsyInProgressGuard<'a> {
    fn enter(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self { count }
    }
}

impl Drop for QsyInProgressGuard<'_> {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Per-call result of [`SoundcardRigBackend::transmit_burst`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BurstOutcome {
    /// `false` when refused because another burst already owned the transmitter.
    started: bool,
    keyed: bool,
    aborted: bool,
}

impl Drop for SoundcardRigBackend {
    fn drop(&mut self) {
        self.close();
    }
}

impl L2RigBackend for SoundcardRigBackend {
    fn rx_turnaround_guard(&self) -> Duration {
        // Legacy v0.5/v0.6 peers hold PTT + RX-mute for 250 ms tail_n + 180 ms ptt_tail + 80 ms
        // post-PTT (~510 ms) plus OS audio buffer drain and rigctld PTT-off latency (Issue #110).
        // Keep 680 ms when talking to un-negotiated legacy peers so preambles are never clipped.
        Duration::from_millis(680)
    }

    fn rx_turnaround_guard_fast(&self) -> Duration {
        // Both peers advertised FLAG_FAST_TURN (trimmed TX tail <= 60 ms: ~190 ms VOX / ~240 ms CAT
        // + persistent rigctld socket). Combined with 30 ms wide detector trail + 60 ms TX lead +
        // 20 ms lead_n (490 ms from peer's last payload symbol), 380 ms maintains positive margin
        // even against worst-case 4800-baud CAT T 0 (~150 ms) + 80 ms WASAPI/CoreAudio drain
        // (~470 ms unkey), while still saving 600 ms/RTT vs the 680 ms legacy guard.
        Duration::from_millis(380)
    }

    fn supports_fast_turn(&self) -> bool {
        self.ptt_tail_ms <= 60.0
    }

    fn post_sack_yield(&self) -> Duration {
        // After SACKing a non-FIN DATA_BURST or sending a HARQ NACK, yield briefly so the peer's
        // next burst starts cleanly and engages BUSY LBT rather than colliding head-on with our
        // own queued chat/data.
        Duration::from_millis(1800)
    }

    fn transmit(&self, _baseband_iq: &[Complex64], usb_audio: &[f64]) {
        let out = self.transmit_burst(usb_audio, None);
        if !out.started {
            // Refused because an OHFD beacon, CAT QSY, or another burst owns the transmitter:
            // report not keyed / aborted with NO stale TX error so `engine` retries cleanly.
            self.last_tx_keyed.store(false, Ordering::SeqCst);
            self.last_tx_aborted.store(true, Ordering::SeqCst);
            *self
                .last_tx_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
        }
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
        let mut tx_guard = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.qsy_in_progress.load(Ordering::SeqCst) > 0
                || self
                    .tx_active
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
            {
                *self
                    .last_tx_error
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                return ContinuousTxResult {
                    keyed: false,
                    aborted: true,
                    elapsed_sec: 0.0,
                    timed_out: false,
                };
            }
            if self.tx_stopped.load(Ordering::SeqCst) {
                self.tx_abort.store(true, Ordering::SeqCst);
                self.last_tx_aborted.store(true, Ordering::SeqCst);
            } else {
                self.tx_abort.store(false, Ordering::SeqCst);
                self.last_tx_aborted.store(false, Ordering::SeqCst);
            }
            *self
                .last_tx_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            TxActiveGuard {
                backend: self,
                ptt_keyed: false,
            }
        };
        let wd_before = self.ptt.trip_count();
        self.last_tx_keyed.store(false, Ordering::SeqCst);
        self.detector
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reset();

        let mut cont_ptt_err: Option<String> = None;
        let ptt_attempted = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                self.last_tx_aborted.store(true, Ordering::SeqCst);
                false
            } else {
                tx_guard.ptt_keyed = true;
                match self.key_ptt_for_tx() {
                    Ok(()) => {
                        self.last_tx_keyed.store(true, Ordering::SeqCst);
                        true
                    }
                    Err(e) => {
                        cont_ptt_err = Some(e);
                        false
                    }
                }
            }
        };
        if let Some(err) = cont_ptt_err {
            self.record_tx_audio_error("continuous_ptt_key", &err, true);
        }

        if !ptt_attempted {
            drop(tx_guard);
            return ContinuousTxResult {
                keyed: false,
                aborted: true,
                elapsed_sec: 0.0,
                timed_out: false,
            };
        }

        let t0 = Instant::now();
        let mut timed_out = false;
        let mut had_tx_error = false;
        if self.ptt_lead_ms > 0.0 {
            self.wait_abortable(Duration::from_secs_f64(self.ptt_lead_ms / 1000.0));
        }

        if !self.tx_abort.load(Ordering::SeqCst) {
            if let Err(e) = self.wait_for_output_stream_ready() {
                had_tx_error = true;
                self.record_tx_audio_error("continuous_playback", &e.to_string(), true);
            } else {
                let out_sr = self.tx_out.sample_rate();
                let base = Arc::new(SincResampler::resample_buffer(
                    loop_audio,
                    AUDIO_FS_HZ,
                    out_sr,
                ));
                let lead_left = (0.04 * (out_sr as f64)) as usize;
                let deadline = t0 + Duration::from_secs_f64(limit);
                let timed_out_flag = Arc::new(AtomicBool::new(false));
                self.tx_out.start_continuous(
                    base,
                    lead_left,
                    self.get_tx_gain(),
                    deadline,
                    Arc::clone(&timed_out_flag),
                );

                let mut g = self.tx_abort_cv.0.lock().unwrap_or_else(|e| e.into_inner());
                while !self.tx_abort.load(Ordering::SeqCst)
                    && !self.closed.load(Ordering::SeqCst)
                    && !timed_out_flag.load(Ordering::SeqCst)
                {
                    if self.tx_out.stream_error.load(Ordering::SeqCst) {
                        had_tx_error = true;
                        break;
                    }
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        timed_out_flag.store(true, Ordering::SeqCst);
                        break;
                    };
                    let (ng, _) = self
                        .tx_abort_cv
                        .1
                        .wait_timeout(g, rem.min(Duration::from_millis(50)))
                        .unwrap_or_else(|e| e.into_inner());
                    g = ng;
                }
                drop(g);
                self.tx_out.clear_job();
                if had_tx_error {
                    self.record_tx_audio_error(
                        "continuous_playback",
                        "TX output stream error during calibration playback",
                        true,
                    );
                }
                timed_out = timed_out_flag.load(Ordering::SeqCst);
            }
        }

        let aborted =
            had_tx_error || self.tx_abort.load(Ordering::SeqCst) || self.ptt.trip_count() > wd_before;
        if aborted {
            self.last_tx_aborted.store(true, Ordering::SeqCst);
        } else {
            self.clear_tx_audio_error(true);
        }
        let _ = self.ptt.set_ptt(false);
        tx_guard.ptt_keyed = false;
        thread::sleep(Duration::from_millis(80));
        drop(tx_guard);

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

    fn has_pending_rx(&self) -> bool {
        self.rx_q.has_pending()
    }

    fn is_channel_busy(&self) -> bool {
        self.channel_busy_flag.load(Ordering::Relaxed)
    }

    fn is_burst_active(&self) -> bool {
        self.burst_active_flag.load(Ordering::Relaxed)
    }

    fn is_burst_active_near(&self, carrier_hz: f64, narrow: bool) -> bool {
        if !self.burst_active_flag.load(Ordering::Relaxed) {
            return false;
        }
        let spans = self.burst_spans.lock().unwrap();
        // Flag set but no span published yet: unknown position, so treat it as overlapping.
        spans.is_empty()
            || spans
                .iter()
                .any(|&(hz, n)| burst_overlaps_session(hz, n, carrier_hz, narrow))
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

    fn last_tx_error(&self) -> Option<String> {
        self.last_tx_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn tx_audio_health(&self) -> (u64, Option<String>) {
        (
            self.tx_audio_errors.load(Ordering::Relaxed),
            self.active_tx_audio_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        )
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
        let _qsy_guard = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_active.load(Ordering::SeqCst) {
                return (false, "Cannot QSY while transmitting".to_owned());
            }
            QsyInProgressGuard::enter(&self.qsy_in_progress)
        };
        if self.ptt.supports_cat() {
            if self.cat.set_freq(freq_hz, false) {
                self.detector
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .reset();
                self.channel_busy_flag.store(false, Ordering::Relaxed);
                self.burst_active_flag.store(false, Ordering::Relaxed);
                self.burst_spans
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
                return (true, "cat".to_owned());
            }
            return (
                false,
                "CAT QSY failed (check transceiver CAT connection)".to_owned(),
            );
        }
        *self
            .manual_freq_hz
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(freq_hz);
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

    fn request_busy_ml_mode(&self, mode: &str) -> bool {
        let Some(m) = crate::ml_busy::BusyMlMode::parse(mode) else {
            return false;
        };
        let mut d = self.detector.lock().unwrap();
        d.busy_detector.set_ml_mode(m);
        true
    }

    fn busy_ml_model_version(&self) -> Option<&'static str> {
        Some(crate::ml_busy::ML_BUSY_MODEL_VERSION)
    }

    fn get_narrow_slots_hz(&self) -> Vec<f32> {
        self.narrow_slots_hz.lock().unwrap().clone()
    }

    fn set_narrow_slots_hz(&self, slots_hz: &[f64]) -> Option<Vec<f32>> {
        Some(apply_narrow_slots(
            &self.detector,
            &self.narrow_slots_hz,
            &self.burst_active_flag,
            slots_hz,
        ))
    }

    fn set_busy_exclude_band_hz(&self, band_hz: Option<(f64, f64)>) {
        let mut d = self.detector.lock().unwrap();
        d.busy_detector.set_exclude_band_hz(band_hz);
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
        if self.tx_inhibit.load(Ordering::SeqCst)
            || self.closed.load(Ordering::SeqCst)
            || self.tx_stopped.load(Ordering::SeqCst)
        {
            return false;
        }
        let Some(mut tx_guard) = self.try_acquire_tx_guard() else {
            return false;
        };
        let dur = Duration::from_millis((duration_ms as u64).clamp(100, 1000));
        self.tx_abort.store(false, Ordering::SeqCst);
        let keyed = {
            let _g = self.tx_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.tx_abort.load(Ordering::SeqCst)
                || self.tx_inhibit.load(Ordering::SeqCst)
                || self.closed.load(Ordering::SeqCst)
                || self.tx_stopped.load(Ordering::SeqCst)
            {
                false
            } else {
                tx_guard.ptt_keyed = true;
                self.ptt.set_ptt(true).unwrap_or(false)
            }
        };
        if keyed {
            self.wait_abortable(dur);
        }
        let _ = self.ptt.set_ptt(false);
        tx_guard.ptt_keyed = false;
        let ok = keyed && !self.tx_abort.load(Ordering::SeqCst);
        drop(tx_guard);
        ok
    }

    fn probe_rx_level(&self, duration: Duration) -> Option<RxProbeResult> {
        let cb_before = self.rx_health.rx_callbacks.load(Ordering::Relaxed);
        let samp_before = self.rx_health.rx_samples_seen.load(Ordering::Relaxed);
        {
            let mut lv = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            lv.0.clear();
            lv.1.clear();
        }
        {
            let mut pa = self.probe_accum.lock().unwrap_or_else(|e| e.into_inner());
            *pa = ProbeAccum::default();
        }
        thread::sleep(duration.max(Duration::from_millis(150)));
        let callbacks = self
            .rx_health
            .rx_callbacks
            .load(Ordering::Relaxed)
            .saturating_sub(cb_before);
        let samples = self
            .rx_health
            .rx_samples_seen
            .load(Ordering::Relaxed)
            .saturating_sub(samp_before);
        let accum = *self.probe_accum.lock().unwrap_or_else(|e| e.into_inner());
        let (lv_pk, lv_rm) = {
            let lv = self.levels.lock().unwrap_or_else(|e| e.into_inner());
            if lv.0.is_empty() {
                (None, None)
            } else {
                let pk = lv.0.iter().copied().fold(0.0_f64, |acc, v| acc.max(v));
                let rm = lv.1.iter().sum::<f64>() / (lv.1.len() as f64);
                (Some(pk), Some(rm))
            }
        };
        Some(classify_rx_probe(callbacks, samples, accum, lv_pk, lv_rm))
    }

    fn probe_rx_audio(&self, duration: Duration) -> Option<ohf_l2::RxAudioProbe> {
        {
            let mut buf = self.clip_probe_buf.lock().unwrap();
            buf.clear();
        }
        self.clip_probe_active.store(true, Ordering::SeqCst);
        let level = self.probe_rx_level(duration);
        self.clip_probe_active.store(false, Ordering::SeqCst);
        let samples = {
            let mut buf = self.clip_probe_buf.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *buf)
        };
        let result = level?;
        let rail_clip = if matches!(result, RxProbeResult::Samples { .. }) && samples.len() >= 256 {
            Some(crate::rail_clip::detect_upstream_rail_clipping(&samples))
        } else {
            None
        };
        Some(ohf_l2::RxAudioProbe { result, rail_clip })
    }
}

/// Rebuild the slot detectors and update the reported slot list as one step: the copy is written while
/// the detector lock is still held, so concurrent `SET_NARROW_SLOTS` requests can never leave status
/// reporting different slots from the ones the detector is running.
fn apply_narrow_slots(
    detector: &Mutex<MultiSlotBurstDetector>,
    reported: &Mutex<Vec<f32>>,
    burst_active_flag: &AtomicBool,
    slots_hz: &[f64],
) -> Vec<f32> {
    let mut d = detector.lock().unwrap();
    let applied: Vec<f32> = d.set_narrow_slots(slots_hz).into_iter().map(|f| f as f32).collect();
    burst_active_flag.store(d.is_burst_active(), Ordering::Relaxed);
    *reported.lock().unwrap() = applied.clone();
    applied
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// Opens a backend on ALSA's `null` PCM (real-time sink, no hardware); `None` when unavailable.
    fn open_null_backend() -> Option<SoundcardRigBackend> {
        open_null_backend_with(0.0, None)
    }

    /// As [`open_null_backend`], with a PTT lead time. The `null` sink drains faster than real
    /// time, so tests that need a burst to stay "on air" use the (abortable) lead wait instead.
    fn open_null_backend_with_lead(ptt_lead_ms: f64) -> Option<SoundcardRigBackend> {
        open_null_backend_with(ptt_lead_ms, None)
    }

    /// Linux-only ALSA `null` PCM test helper. Returning `None` immediately on non-Linux avoids
    /// invoking `cpal::default_host()` (WASAPI COM enumeration) concurrently across parallel tests
    /// for a Linux-only selector.
    fn open_null_backend_with(
        ptt_lead_ms: f64,
        ptt: Option<Arc<dyn PttDriver>>,
    ) -> Option<SoundcardRigBackend> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (ptt_lead_ms, ptt);
            None
        }
        #[cfg(target_os = "linux")]
        {
            let cfg = SoundcardConfig {
                input_device: Some("alsa-pcm:null".into()),
                output_device: Some("alsa-pcm:null".into()),
                ptt,
                ptt_lead_ms,
                ptt_tail_ms: 0.0,
                ..Default::default()
            };
            match SoundcardRigBackend::open(cfg) {
                Ok(b) => Some(b),
                Err(e) => {
                    eprintln!("skipping: ALSA null device unavailable ({e})");
                    None
                }
            }
        }
    }

    /// PR #97 review: the waterfall/OHFD tap must keep receiving every captured block when the
    /// burst detector is stalled (its queue overflowing), as it did before the tap moved behind
    /// the detector queue.
    #[test]
    fn rx_tap_keeps_flowing_when_detector_is_stalled_pr97() {
        let Some(be) = open_null_backend() else { return };
        let got = Arc::new(AtomicU64::new(0));
        let g = Arc::clone(&got);
        be.set_audio_tap(Some(Arc::new(move |s: &[f64], is_tx: bool| {
            if !is_tx {
                g.fetch_add(s.len() as u64, Ordering::Relaxed);
            }
        })));
        let wait_growth = |what: &str| {
            let start = got.load(Ordering::Relaxed);
            let t0 = Instant::now();
            while got.load(Ordering::Relaxed) < start + 4 * RX_BLOCK_SAMPLES as u64 {
                assert!(
                    t0.elapsed() < Duration::from_secs(3),
                    "RX tap stopped receiving blocks {what}"
                );
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_growth("at idle");
        {
            // Stall the detector worker.
            let _det = be.detector.lock().unwrap();
            wait_growth("while the detector is stalled");
        }
    }

    /// PR #97 review: a PTT driver that answers `Ok(false)` (CI-V ACK missed or NAK'd on a VOX
    /// rig, rigctld non-zero RPRT, Kenwood CAT write failure) must still transmit, as before the
    /// PR, warning once per run; only a driver `Err` refuses the burst.
    #[test]
    fn unconfirmed_ptt_key_still_transmits_and_warns_once_pr97() {
        struct Ptt(bool);
        impl PttDriver for Ptt {
            fn set_ptt(&self, on: bool) -> Result<bool, crate::ptt::PttError> {
                if on && self.0 {
                    Err(crate::ptt::PttError::Io(std::io::Error::other("port gone")))
                } else {
                    Ok(!on)
                }
            }
        }
        let open = |fail: bool| open_null_backend_with(0.0, Some(Arc::new(Ptt(fail))));
        let Some(be) = open(false) else {
            return;
        };
        let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
        let w = Arc::clone(&warnings);
        be.set_audio_warning(Some(Arc::new(move |k: &str, _| {
            w.lock().unwrap().push(k.to_owned());
        })));
        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize / 5);
        for _ in 0..2 {
            L2RigBackend::transmit(&be, &[], &tone);
            assert!(!be.was_tx_aborted(), "unconfirmed PTT must not abort the burst");
            assert!(be.was_tx_keyed(), "unconfirmed PTT burst must count as sent");
            assert_eq!(be.last_tx_error(), None);
        }
        let n = warnings
            .lock()
            .unwrap()
            .iter()
            .filter(|k| k.as_str() == "ptt_unconfirmed")
            .count();
        assert_eq!(n, 1, "warn once per run of unconfirmed keys: {:?}", warnings.lock().unwrap());
        drop(be);

        let Some(be) = open(true) else { return };
        L2RigBackend::transmit(&be, &[], &tone);
        assert!(be.was_tx_aborted(), "a PTT driver error must refuse the burst");
        assert!(be.last_tx_error().is_some_and(|e| e.contains("PTT key failed")));
    }

    /// Deep-SNR review: an engine `transmit()` refused because an OHFD beacon owns the
    /// transmitter must report "not keyed, aborted" so `account_tx` retries it, and must not
    /// change the beacon's own outcome.
    #[test]
    fn refused_engine_tx_during_ohfd_beacon_reports_aborted_and_beacon_keeps_status() {
        // The ALSA `null` sink drains faster than real time; use a short lead wait so the
        // concurrent engine TX reliably lands while the beacon owns the transmitter.
        let Some(be) = open_null_backend_with_lead(300.0) else { return };
        let be = Arc::new(be);
        // Previous engine TX left "keyed, not aborted" behind.
        be.last_tx_keyed.store(true, Ordering::SeqCst);
        be.last_tx_aborted.store(false, Ordering::SeqCst);

        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize * 2);
        let b2 = Arc::clone(&be);
        let beacon = thread::spawn(move || b2.transmit_long_beacon(&tone, &AtomicBool::new(false)));
        let t0 = Instant::now();
        while !be.tx_active.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "beacon never started");
            thread::sleep(Duration::from_millis(5));
        }

        L2RigBackend::transmit(&*be, &[], &[0.1; 4800]);
        assert!(!be.was_tx_keyed(), "refused engine TX must not report the beacon's keyed state");
        assert!(be.was_tx_aborted(), "refused engine TX must report aborted so it is retried");

        assert!(beacon.join().unwrap(), "beacon completed and must report itself as sent");
        assert!(be.was_tx_aborted(), "beacon must not overwrite the engine's refused-TX status");

        // A beacon on its own must leave the engine's last frame status exactly as it was.
        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize);
        assert!(be.transmit_long_beacon(&tone, &AtomicBool::new(false)));
        assert!(
            !be.was_tx_keyed() && be.was_tx_aborted(),
            "beacon must not publish its keyed/aborted state into the engine's flags"
        );
    }

    /// PR #100 review: an OHFD abort requested before the beacon claims the transmitter must not
    /// be wiped by the claim (beacon never keys), an abort on air must stop the beacon early, and
    /// `abort_long_beacon` must never abort an engine frame that owns the transmitter.
    #[test]
    fn ohfd_abort_is_scoped_to_the_beacon_and_never_lost_before_keying_pr100() {
        // 2 s PTT lead: a keyed burst sits in an abortable wait, i.e. "on air", for 2 s.
        let Some(be) = open_null_backend_with_lead(2_000.0) else { return };
        let be = Arc::new(be);
        let tone = sine_wave(AUDIO_FS_HZ, 1000.0, AUDIO_FS_HZ as usize / 10);

        // (1) Abort requested before keying: the beacon must not key.
        let pre = AtomicBool::new(true);
        assert!(!be.transmit_long_beacon(&tone, &pre), "pre-aborted beacon must not report sent");
        // Same request arriving after the early check but before the claim: exercise the claim's
        // own re-check directly.
        let t0 = Instant::now();
        let out = be.transmit_burst(&tone, Some(&pre));
        assert!(out.started && !out.keyed && out.aborted, "claim must honour the beacon's abort: {out:?}");
        assert!(t0.elapsed() < Duration::from_secs(1), "an aborted claim must not sit in the lead wait");
        assert!(!be.beacon_owns_tx.load(Ordering::SeqCst));

        // (2) Abort while the beacon is keyed stops it well before its 2 s lead even ends.
        let flag = Arc::new(AtomicBool::new(false));
        let (b2, f2, t2) = (Arc::clone(&be), Arc::clone(&flag), tone.clone());
        let t0 = Instant::now();
        let beacon = thread::spawn(move || b2.transmit_long_beacon(&t2, &f2));
        while !be.beacon_owns_tx.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "beacon never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        flag.store(true, Ordering::SeqCst);
        be.abort_long_beacon();
        assert!(!beacon.join().unwrap(), "aborted beacon must not report sent");
        assert!(t0.elapsed() < Duration::from_millis(1_500), "abort must cut the beacon short");
        assert!(!be.beacon_owns_tx.load(Ordering::SeqCst));

        // (3) An engine frame owning the transmitter is untouched by an OHFD abort.
        let (b3, frame) = (Arc::clone(&be), tone.clone());
        let t0 = Instant::now();
        let engine_tx = thread::spawn(move || L2RigBackend::transmit(&*b3, &[], &frame));
        while !be.tx_active.load(Ordering::SeqCst) {
            assert!(t0.elapsed() < Duration::from_secs(3), "engine frame never started");
            thread::sleep(Duration::from_millis(5));
        }
        thread::sleep(Duration::from_millis(100));
        be.abort_long_beacon();
        engine_tx.join().unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(1_900), "engine frame must run its full lead");
        assert!(
            be.was_tx_keyed() && !be.was_tx_aborted(),
            "OHFD abort must not abort an engine frame"
        );
    }

    #[test]
    fn apply_narrow_slots_updates_reported_list_under_detector_lock_issue_69() {
        let detector = Arc::new(Mutex::new(MultiSlotBurstDetector::new(
            AUDIO_FS_HZ as f64,
            USB_CARRIER_HZ as f64,
            &[],
            true,
            0.25,
            None,
        )));
        let reported = Arc::new(Mutex::new(Vec::<f32>::new()));
        let flag = Arc::new(AtomicBool::new(false));

        // Hold the reported list so the update must wait for it: it must still hold the detector
        // lock while it waits, so no other request can rebuild the detector in between.
        let held = reported.lock().unwrap();
        let (d2, r2, f2) = (Arc::clone(&detector), Arc::clone(&reported), Arc::clone(&flag));
        let h = thread::spawn(move || apply_narrow_slots(&d2, &r2, &f2, &[600.0, 1150.0]));
        thread::sleep(Duration::from_millis(300));
        assert!(
            detector.try_lock().is_err(),
            "detector lock must be held until the reported slot list is written"
        );
        drop(held);
        assert_eq!(h.join().unwrap(), vec![600.0, 1150.0]);
        assert_eq!(*reported.lock().unwrap(), vec![600.0, 1150.0]);
        assert_eq!(detector.lock().unwrap().narrow_slots_hz, vec![600.0, 1150.0]);
    }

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

    fn make_tx_out(gain: f64) -> TxOutputShared {
        TxOutputShared::new(
            Arc::new(AtomicU64::new(gain.to_bits())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new((Mutex::new(()), Condvar::new())),
            Arc::new(Mutex::new(None)),
        )
    }

    #[test]
    fn persistent_tx_outputs_exact_silence_while_idle_across_all_sample_formats() {
        let tx = make_tx_out(0.5);
        let mut mono = Vec::new();
        let mut tap = Vec::new();

        let mut f32_buf = vec![0.42_f32; 16];
        tx.fill_f32(&mut f32_buf, 2, &mut mono, &mut tap);
        assert!(f32_buf.iter().all(|&s| s == 0.0));

        let mut i16_buf = vec![1234_i16; 16];
        tx.fill_i16(&mut i16_buf, 2, &mut mono, &mut tap);
        assert!(i16_buf.iter().all(|&s| s == 0));

        let mut u16_buf = vec![99_u16; 16];
        tx.fill_u16(&mut u16_buf, 2, &mut mono, &mut tap);
        assert!(u16_buf.iter().all(|&s| s == 32768));
    }

    #[test]
    fn persistent_tx_oneshot_streams_burst_signals_done_and_returns_to_silence() {
        let tx = make_tx_out(0.5);
        let done = Arc::new(AtomicBool::new(false));
        let burst = Arc::new(vec![0.1_f32, 0.2, 0.3, 0.4, 0.5]);
        tx.start_oneshot(burst, Arc::clone(&done));

        let mut mono = Vec::new();
        let mut tap = Vec::new();

        // First callback reads 3 stereo frames -> [0.1, 0.1, 0.2, 0.2, 0.3, 0.3]
        let mut buf = vec![-1.0_f32; 6];
        tx.fill_f32(&mut buf, 2, &mut mono, &mut tap);
        assert_eq!(buf, vec![0.1, 0.1, 0.2, 0.2, 0.3, 0.3]);
        assert!(!done.load(Ordering::SeqCst));

        // Second callback finishes remaining 2 frames and pads trailing frame with exact 0.0.
        let mut buf2 = vec![-1.0_f32; 6];
        tx.fill_f32(&mut buf2, 2, &mut mono, &mut tap);
        assert_eq!(buf2, vec![0.4, 0.4, 0.5, 0.5, 0.0, 0.0]);
        assert!(done.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));

        // Subsequent idle callbacks remain exact silence.
        let mut idle = vec![9.0_f32; 4];
        tx.fill_f32(&mut idle, 1, &mut mono, &mut tap);
        assert_eq!(idle, vec![0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn persistent_tx_abort_immediately_mutes_to_exact_silence() {
        let tx = make_tx_out(0.5);
        let done = Arc::new(AtomicBool::new(false));
        tx.start_oneshot(Arc::new(vec![0.8_f32; 100]), Arc::clone(&done));

        let mut mono = Vec::new();
        let mut tap = Vec::new();
        let mut first = vec![0.0_f32; 4];
        tx.fill_f32(&mut first, 1, &mut mono, &mut tap);
        assert_eq!(first, vec![0.8; 4]);

        tx.tx_abort.store(true, Ordering::SeqCst);
        let mut after_abort = vec![0.5_f32; 4];
        tx.fill_f32(&mut after_abort, 1, &mut mono, &mut tap);
        assert_eq!(after_abort, vec![0.0; 4]);
        assert!(done.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));
    }

    #[test]
    fn persistent_tx_continuous_ramps_gain_calls_tap_and_expires_cleanly() {
        let tx = make_tx_out(0.25);
        let tapped: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
        let tap_c = Arc::clone(&tapped);
        *tx.on_audio_tap.lock().unwrap() = Some(Arc::new(move |s: &[f64], is_tx: bool| {
            assert!(is_tx);
            tap_c.lock().unwrap().extend_from_slice(s);
        }));

        let timed_out = Arc::new(AtomicBool::new(false));
        let base = Arc::new(vec![1.0_f64; 4]);
        tx.start_continuous(
            base,
            2, // 2 lead-zero frames
            0.25,
            Instant::now() + Duration::from_secs(5),
            Arc::clone(&timed_out),
        );

        // Ramp gain to 0.75 before first callback; first 2 frames are lead zeros, next 3 ramp 0.25 -> 0.50 -> 0.75.
        tx.tx_gain_bits.store(0.75_f64.to_bits(), Ordering::Relaxed);
        let mut mono = Vec::new();
        let mut tap = Vec::new();
        let mut out = vec![0.0_f32; 5];
        tx.fill_f32(&mut out, 1, &mut mono, &mut tap);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert!((out[2] - 0.25).abs() < 1e-6);
        assert!((out[3] - 0.50).abs() < 1e-6);
        assert!((out[4] - 0.75).abs() < 1e-6);
        assert_eq!(tapped.lock().unwrap().len(), 5);
        assert!(!timed_out.load(Ordering::SeqCst));

        // Expired continuous job stops cleanly and writes exact zeros.
        let timed_out2 = Arc::new(AtomicBool::new(false));
        tx.start_continuous(
            Arc::new(vec![1.0_f64; 4]),
            0,
            0.5,
            Instant::now() - Duration::from_millis(1),
            Arc::clone(&timed_out2),
        );
        let mut expired = vec![0.5_f32; 4];
        tx.fill_f32(&mut expired, 1, &mut mono, &mut tap);
        assert_eq!(expired, vec![0.0; 4]);
        assert!(timed_out2.load(Ordering::SeqCst));
        assert!(!tx.active.load(Ordering::Acquire));
    }

    #[test]
    fn sinc_resampler_polyphase_matches_dynamic_reference() {
        for &(fs_in, fs_out) in &[
            (44_100u32, 48_000u32),
            (48_000u32, 44_100u32),
            (96_000u32, 48_000u32),
        ] {
            let mut fast = SincResampler::new(fs_in, fs_out);
            assert!(fast.polyphase_taps.is_some());
            let mut dynamic = SincResampler::new(fs_in, fs_out);
            dynamic.polyphase_taps = None;

            let input: Vec<f64> = (0..4096)
                .map(|i| (0.17 * (i as f64)).sin() + 0.4 * (0.63 * (i as f64)).cos())
                .collect();
            let mut out_fast = Vec::new();
            let mut out_dyn = Vec::new();
            for chunk in input.chunks(513) {
                out_fast.extend_from_slice(&fast.process(chunk));
                out_dyn.extend_from_slice(&dynamic.process(chunk));
            }
            assert_eq!(out_fast.len(), out_dyn.len());
            assert!(out_fast.len() > 1800);
            for (i, (&a, &b)) in out_fast.iter().zip(out_dyn.iter()).enumerate() {
                assert!(
                    (a - b).abs() < 1e-13,
                    "{fs_in}->{fs_out} sample {i} mismatch: fast={a} dyn={b}"
                );
            }
        }
        // Prime ratio exceeding n_phases=512 falls back cleanly to dynamic evaluation.
        let mut prime = SincResampler::new(44_101, 48_000);
        assert!(prime.polyphase_taps.is_none());
        let out_p = prime.process(&vec![0.25_f64; 512]);
        assert!(out_p.len() > 400);
    }

    #[test]
    fn rx_stall_watchdog_reopens_on_stall_ignores_tx_and_flags_flat_silence() {
        let mut wd = RxStallWatchdog::new(2_500, 5_000, 3_000, 15_000);

        // Healthy callbacks with live audio -> no stall, no silence.
        assert_eq!(
            wd.evaluate(1_000, false, false, 980, 980, 0),
            (false, false, RxWatchdogAction::None)
        );
        assert_eq!(
            wd.evaluate(3_000, false, false, 2_980, 2_980, 0),
            (false, false, RxWatchdogAction::None)
        );

        // During TX (even for 10 s with no RX updates) -> never false-trigger stall or silence.
        assert_eq!(
            wd.evaluate(13_000, true, false, 2_980, 2_980, 0),
            (false, false, RxWatchdogAction::None)
        );
        // Right after TX ends (last_tx_end_ms = 13_000), grace window prevents false stall.
        assert_eq!(
            wd.evaluate(14_500, false, false, 2_980, 2_980, 13_000),
            (false, false, RxWatchdogAction::None)
        );

        // 2.5 s after TX ended with still no callbacks -> trigger reopen and report stalled.
        assert_eq!(
            wd.evaluate(15_500, false, false, 2_980, 2_980, 13_000),
            (
                true,
                false,
                RxWatchdogAction::Reopen {
                    reason: "callback_stall",
                    stalled_ms: 2_500,
                }
            )
        );

        // Still no callbacks right after reopen -> stays stalled without flickering, respects backoff.
        assert_eq!(
            wd.evaluate(17_000, false, false, 2_980, 2_980, 13_000),
            (true, false, RxWatchdogAction::None)
        );

        // Callbacks resume after reopen, but with flat digital silence (last_nonzero_ms stays old).
        assert_eq!(
            wd.evaluate(17_500, false, false, 17_480, 2_980, 13_000),
            (false, false, RxWatchdogAction::None)
        );
        // 5 s after reopen with continuous callbacks and zero non-silent blocks -> SilentAlert.
        assert_eq!(
            wd.evaluate(20_500, false, false, 20_480, 2_980, 13_000),
            (
                false,
                true,
                RxWatchdogAction::SilentAlert { silent_ms: 5_000 }
            )
        );
        // Subsequent ticks stay flagged silent without re-spamming the alert.
        assert_eq!(
            wd.evaluate(21_000, false, false, 20_980, 2_980, 13_000),
            (false, true, RxWatchdogAction::None)
        );
        // Once live non-silent audio arrives, silence clears immediately.
        assert_eq!(
            wd.evaluate(21_200, false, false, 21_180, 21_180, 13_000),
            (false, false, RxWatchdogAction::None)
        );
        // OS StreamError triggers immediate reopen once previous reopen backoff has elapsed.
        assert_eq!(
            wd.evaluate(21_300, false, true, 21_280, 21_280, 13_000),
            (
                true,
                false,
                RxWatchdogAction::Reopen {
                    reason: "stream_error",
                    stalled_ms: 20,
                }
            )
        );
        // Another OS StreamError 200 ms later must be throttled by backoff (no 5 Hz reopen storm).
        assert_eq!(
            wd.evaluate(21_500, false, true, 21_280, 21_280, 13_000),
            (true, false, RxWatchdogAction::None)
        );
        // Entering TX while stalled must preserve `stalled == true` (no false "RX recovered").
        assert_eq!(
            wd.evaluate(22_000, true, false, 21_280, 21_280, 13_000),
            (true, false, RxWatchdogAction::None)
        );
        // Only a genuine callback *after* the last reopen clears stalled during TX.
        assert_eq!(
            wd.evaluate(22_200, true, false, 22_100, 22_100, 13_000),
            (false, false, RxWatchdogAction::None)
        );
    }

    #[test]
    fn classify_rx_probe_distinguishes_no_callbacks_from_silent_and_live_samples() {
        assert_eq!(
            classify_rx_probe(0, 0, ProbeAccum::default(), None, None),
            RxProbeResult::NoCallbacks
        );
        assert_eq!(
            classify_rx_probe(4, 0, ProbeAccum::default(), None, None),
            RxProbeResult::NoCallbacks
        );

        // Callbacks arrived with exact zero samples -> Samples { peak: 0.0, rms: 0.0, ... }, NOT NoCallbacks.
        let silent = classify_rx_probe(
            10,
            4800,
            ProbeAccum {
                peak: 0.0,
                sum_sq: 0.0,
                samples: 4800,
            },
            Some(0.0),
            Some(0.0),
        );
        assert_eq!(
            silent,
            RxProbeResult::Samples {
                peak: 0.0,
                rms: 0.0,
                callbacks: 10,
                samples: 4800,
            }
        );

        // Live non-zero audio reports accurate peak and RMS (exact power-of-two RMS = 0.25).
        let live = classify_rx_probe(
            12,
            4800,
            ProbeAccum {
                peak: 0.5,
                sum_sq: 4800.0 * 0.0625,
                samples: 4800,
            },
            None,
            None,
        );
        assert_eq!(
            live,
            RxProbeResult::Samples {
                peak: 0.5,
                rms: 0.25,
                callbacks: 12,
                samples: 4800,
            }
        );
    }

    #[test]
    fn qsy_in_progress_guard_always_resets_even_on_panic() {
        let qsy_count = AtomicUsize::new(0);
        // Overlapping QSYs keep the refcount > 0 until every guard drops.
        {
            let g1 = QsyInProgressGuard::enter(&qsy_count);
            assert_eq!(qsy_count.load(Ordering::SeqCst), 1);
            {
                let _g2 = QsyInProgressGuard::enter(&qsy_count);
                assert_eq!(qsy_count.load(Ordering::SeqCst), 2);
            }
            assert_eq!(
                qsy_count.load(Ordering::SeqCst),
                1,
                "dropping inner QSY guard must not clear outer in-flight QSY"
            );
            drop(g1);
        }
        assert_eq!(qsy_count.load(Ordering::SeqCst), 0);

        let res = catch_unwind(AssertUnwindSafe(|| {
            let _guard = QsyInProgressGuard::enter(&qsy_count);
            assert_eq!(qsy_count.load(Ordering::SeqCst), 1);
            panic!("simulated panic during CAT QSY");
        }));
        assert!(res.is_err());
        assert_eq!(
            qsy_count.load(Ordering::SeqCst),
            0,
            "QsyInProgressGuard must decrement qsy_in_progress on unwind"
        );
    }

    #[test]
    fn rx_health_state_tracks_callbacks_stalls_and_silent_flags_in_snapshot() {
        let h = RxHealthState::new();
        h.rx_stalled.store(true, Ordering::Relaxed);
        h.rx_silent.store(true, Ordering::Relaxed);
        h.rx_stalls.store(2, Ordering::Relaxed);
        let snap1 = h.snapshot();
        assert_eq!(snap1.rx_audio_stalls, 2);
        assert!(snap1.rx_audio_stalled);
        assert!(snap1.rx_audio_silent);

        h.note_rx_callback(2400);
        h.note_rx_level(0.05);
        let snap2 = h.snapshot();
        // `rx_stalled` is owned solely by `RxStallWatchdog::evaluate` so a dying pre-reopen
        // callback cannot flicker the stall badge between watchdog ticks.
        assert!(snap2.rx_audio_stalled, "callback alone must not bypass watchdog to clear stalled");
        assert!(!snap2.rx_audio_silent, "non-silent sample must clear silent flag");
        assert_eq!(h.rx_callbacks.load(Ordering::Relaxed), 1);
        assert_eq!(h.rx_samples_seen.load(Ordering::Relaxed), 2400);
    }

    /// PR #97 final review: a dying callback right before stream teardown must not falsely claim
    /// recovery when `note_reopen_anchor` is recorded after teardown, and the first retry cooldown
    /// must start at `reopen_base_ms` (3 s -> 6 s -> 12 s -> 15 s).
    #[test]
    fn rx_stall_watchdog_reopen_anchor_prevents_false_recovery_and_uses_3s_base_backoff_pr97() {
        let mut wd = RxStallWatchdog::new(2_500, 5_000, 3_000, 15_000);
        // Prime healthy RX so `idle_rx_since_ms` is anchored before the stream error.
        assert_eq!(
            wd.evaluate(500, false, false, 480, 480, 0),
            (false, false, RxWatchdogAction::None)
        );
        // OS StreamError at t=1_000 triggers first reopen.
        assert_eq!(
            wd.evaluate(1_000, false, true, 980, 980, 0),
            (
                true,
                false,
                RxWatchdogAction::Reopen {
                    reason: "stream_error",
                    stalled_ms: 20,
                }
            )
        );
        // Simulate a dying callback arriving at t=1_005 right before stream_opt.take(), followed
        // by teardown + 200 ms sleep + failed reopen finishing at t=1_210.
        wd.note_reopen_anchor(1_210);
        // Next tick at t=1_400 sees last_cb_ms=1_005 (<= 1_210): MUST stay stalled, NOT recover.
        assert_eq!(
            wd.evaluate(1_400, false, false, 1_005, 980, 0),
            (true, false, RxWatchdogAction::None)
        );
        // First retry waits base cooldown (3_000 ms from anchor 1_210 -> 4_210 ms).
        assert_eq!(
            wd.evaluate(4_200, false, false, 1_005, 980, 0),
            (true, false, RxWatchdogAction::None)
        );
        assert!(matches!(
            wd.evaluate(4_210, false, false, 1_005, 980, 0),
            (true, false, RxWatchdogAction::Reopen { reason: "callback_stall", .. })
        ));
        wd.note_reopen_anchor(4_410);
        // Second retry doubles to 6_000 ms (4_410 + 6_000 = 10_410 ms).
        assert_eq!(
            wd.evaluate(10_400, false, false, 1_005, 980, 0),
            (true, false, RxWatchdogAction::None)
        );
        assert!(matches!(
            wd.evaluate(10_410, false, false, 1_005, 980, 0),
            (true, false, RxWatchdogAction::Reopen { reason: "callback_stall", .. })
        ));
    }

    #[test]
    fn pick_best_from_ranges_skips_unsupported_formats_and_prefers_48k_f32_mono() {
        let range = |ch: u16, min_sr: u32, max_sr: u32, fmt: SampleFormat| {
            cpal::SupportedStreamConfigRange::new(
                ch,
                SampleRate(min_sr),
                SampleRate(max_sr),
                cpal::SupportedBufferSize::Unknown,
                fmt,
            )
        };

        // Empty ranges -> None
        assert!(pick_best_from_ranges(Vec::new()).is_none());

        // Only unsupported formats (e.g. 24-bit/32-bit/F64 hardware default) -> None
        let only_unsupported = vec![
            range(2, 48_000, 48_000, SampleFormat::I24),
            range(2, 48_000, 48_000, SampleFormat::I32),
            range(2, 48_000, 48_000, SampleFormat::F64),
        ];
        assert!(pick_best_from_ranges(only_unsupported).is_none());

        // Mixed ranges including I24/I32, 44.1k F32, 48k U16/I16 stereo, and 48k F32 stereo/mono:
        // must skip I24/I32 and pick 48 kHz F32 mono.
        let mixed = vec![
            range(1, 48_000, 48_000, SampleFormat::I24),
            range(1, 48_000, 48_000, SampleFormat::I32),
            range(1, 44_100, 44_100, SampleFormat::F32),
            range(2, 48_000, 48_000, SampleFormat::U16),
            range(2, 48_000, 48_000, SampleFormat::I16),
            range(2, 44_100, 96_000, SampleFormat::F32),
            range(1, 44_100, 96_000, SampleFormat::F32),
        ];
        let (cfg, fmt) = pick_best_from_ranges(mixed).expect("usable range must be selected");
        assert_eq!(cfg.sample_rate.0, 48_000);
        assert_eq!(cfg.channels, 1);
        assert_eq!(fmt, SampleFormat::F32);

        // SignaLink USB (PCM2904): 16-bit integer 48 kHz stereo only -> picks I16 48 kHz stereo.
        let signalink = vec![range(2, 48_000, 48_000, SampleFormat::I16)];
        let (cfg, fmt) = pick_best_from_ranges(signalink).expect("I16 48k stereo must be usable");
        assert_eq!(cfg.sample_rate.0, 48_000);
        assert_eq!(cfg.channels, 2);
        assert_eq!(fmt, SampleFormat::I16);

        // U16-only fallback works cleanly.
        let u16_only = vec![range(1, 48_000, 48_000, SampleFormat::U16)];
        let (cfg, fmt) = pick_best_from_ranges(u16_only).expect("U16 48k mono must be usable");
        assert_eq!(cfg.sample_rate.0, 48_000);
        assert_eq!(fmt, SampleFormat::U16);

        // High-rate-only range (96..=192 kHz) must clamp to 96 kHz, not 192 kHz.
        let high_only = vec![range(2, 96_000, 192_000, SampleFormat::F32)];
        let (cfg, _) = pick_best_from_ranges(high_only).expect("96k..=192k must be usable");
        assert_eq!(cfg.sample_rate.0, 96_000);

        // Non-48 kHz device advertising 8 kHz mono and 44.1 kHz stereo must pick 44.1 kHz (not 8 kHz).
        let no_48k = vec![
            range(1, 8_000, 8_000, SampleFormat::F32),
            range(2, 44_100, 44_100, SampleFormat::F32),
        ];
        let (cfg, _) = pick_best_from_ranges(no_48k).expect("44.1k must beat 8k");
        assert_eq!(cfg.sample_rate.0, 44_100);
        assert_eq!(cfg.channels, 2);
    }

    #[test]
    fn match_device_candidate_prioritizes_numeric_index_and_handles_double_space_usb_codec() {
        let outputs = vec![
            (0usize, "BlackHole 2ch".to_owned()),
            (2usize, "USB AUDIO  CODEC".to_owned()),
            (5usize, "USB AUDIO  CODEC".to_owned()),
            (10usize, "FTdx10 Audio".to_owned()),
        ];

        // Exact numeric index "2" MUST pick index 2 (not substring-match "BlackHole 2ch" at pos 0!)
        assert_eq!(match_device_candidate(&outputs, "CoreAudio", "2"), Some(1));
        assert_eq!(match_device_candidate(&outputs, "CoreAudio", "5"), Some(2));
        // Numeric index "10" MUST pick index 10 (not substring-match "FTdx10" if at another idx)
        assert_eq!(match_device_candidate(&outputs, "CoreAudio", "10"), Some(3));
        // Missing numeric index returns None rather than matching digits inside another device name.
        assert_eq!(match_device_candidate(&outputs, "CoreAudio", "20"), None);

        // Single-space typed query ("USB Audio CODEC") MUST match BurrBrown double-space
        // "USB AUDIO  CODEC" (matching GUI/TUI audio_select word-by-word behavior).
        assert_eq!(
            match_device_candidate(&outputs, "CoreAudio", "USB Audio CODEC"),
            Some(1)
        );
        assert_eq!(
            match_device_candidate(&outputs, "CoreAudio", "usb codec"),
            Some(1)
        );
        // Exact "<name>, <api>" and cross-API PortAudio suffix match cleanly.
        assert_eq!(
            match_device_candidate(&outputs, "CoreAudio", "USB AUDIO  CODEC, CoreAudio"),
            Some(1)
        );
        assert_eq!(
            match_device_candidate(&outputs, "CoreAudio", "BlackHole 2ch, PortAudio"),
            Some(0)
        );
    }

    #[test]
    fn build_device_lists_preserves_split_macos_coreaudio_usb_codec_in_both_directions() {
        // Simulates macOS AppleUSBAudio splitting a SignaLink USB ("USB AUDIO  CODEC") into
        // separate input-only and output-only CoreAudio devices, alongside MacBook Air Mic/Speakers
        // and bidirectional BlackHole 2ch (with distinct per-direction sample rates).
        let raw = vec![
            RawProbedDevice {
                index: 0,
                name: "BlackHole 2ch".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: Some(44_100),
                out_sr: Some(48_000),
                default_in: false,
                default_out: false,
            },
            RawProbedDevice {
                index: 1,
                name: "MacBook Air Microphone".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: Some(48_000),
                out_sr: None,
                default_in: true,
                default_out: false,
            },
            RawProbedDevice {
                index: 2,
                name: "MacBook Air Speakers".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: None,
                out_sr: Some(48_000),
                default_in: false,
                default_out: true,
            },
            RawProbedDevice {
                index: 3,
                name: "USB AUDIO  CODEC".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: Some(48_000),
                out_sr: None,
                default_in: false,
                default_out: false,
            },
            RawProbedDevice {
                index: 4,
                name: "USB AUDIO  CODEC".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: None,
                out_sr: Some(48_000),
                default_in: false,
                default_out: false,
            },
        ];

        let (inputs, outputs) = build_device_lists_from_raw(raw);
        let in_ids: Vec<&str> = inputs.iter().map(|d| d.id.as_str()).collect();
        let out_ids: Vec<&str> = outputs.iter().map(|d| d.id.as_str()).collect();

        assert_eq!(
            in_ids,
            vec![
                "BlackHole 2ch, CoreAudio",
                "MacBook Air Microphone, CoreAudio",
                "USB AUDIO  CODEC, CoreAudio",
            ]
        );
        assert_eq!(
            out_ids,
            vec![
                "BlackHole 2ch, CoreAudio",
                "MacBook Air Speakers, CoreAudio",
                "USB AUDIO  CODEC, CoreAudio",
            ]
        );
        // Verify per-direction sample rates are preserved independently.
        assert_eq!(inputs[0].sample_rates, vec![44_100]);
        assert_eq!(outputs[0].sample_rates, vec![48_000]);
        // Verify split devices keep their distinct underlying indices.
        assert_eq!(inputs[2].index, Some(3));
        assert_eq!(outputs[2].index, Some(4));

        // Duplicate devices in the *same* direction (two identical SignaLinks) fall back to
        // distinct numeric indices so neither is shadowed.
        let dup_raw = vec![
            RawProbedDevice {
                index: 10,
                name: "USB AUDIO  CODEC".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: None,
                out_sr: Some(48_000),
                default_in: false,
                default_out: false,
            },
            RawProbedDevice {
                index: 11,
                name: "USB AUDIO  CODEC".to_owned(),
                hostapi: "CoreAudio".to_owned(),
                in_sr: None,
                out_sr: Some(48_000),
                default_in: false,
                default_out: false,
            },
        ];
        let (_, dup_out) = build_device_lists_from_raw(dup_raw);
        assert_eq!(
            dup_out.iter().map(|d| d.id.as_str()).collect::<Vec<_>>(),
            vec!["10", "11"]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resolve_audio_target_routes_explicit_alsa_pcms_and_fails_closed_on_missing_card() {
        let host = cpal::default_host();
        for (sel, expected_pcm) in [
            ("plughw:Loopback,1,0", "plughw:Loopback,1,0"),
            ("hw:CODEC,0", "hw:CODEC,0"),
            ("plughw:CARD=CODEC,DEV=0, ALSA", "plughw:CARD=CODEC,DEV=0"),
            ("dsnoop:CARD=CODEC,DEV=0", "dsnoop:CARD=CODEC,DEV=0"),
            ("sysdefault, ALSA", "sysdefault"),
        ] {
            for is_input in [true, false] {
                match resolve_audio_target(&host, Some(sel), is_input) {
                    Ok(AudioTarget::AlsaDirect { pcm_name }) => {
                        assert_eq!(pcm_name, expected_pcm, "selector {sel:?}");
                    }
                    Ok(AudioTarget::Cpal(_)) => {
                        panic!("selector {sel:?} should route to AlsaDirect, not Cpal")
                    }
                    Err(e) => panic!("selector {sel:?} failed unexpectedly: {e}"),
                }
            }
        }

        // Malformed explicit ALSA prefix fails closed at resolution time.
        assert!(matches!(
            resolve_audio_target(&host, Some("hw:"), true),
            Err(AudioError::DeviceNotFound(_))
        ));
        assert!(matches!(
            resolve_audio_target(&host, Some("hw:CODEC\0,0"), false),
            Err(AudioError::Config(_))
        ));

        // Nonexistent explicit ALSA card fails closed at `open_alsa_pcm` with DeviceNotFound.
        for missing in ["hw:NO_SUCH_OHF_CARD_999,0", "plughw:NO_SUCH_OHF_CARD_999,1,0"] {
            let err = open_alsa_pcm(missing, alsa::Direction::Capture)
                .err()
                .expect("missing ALSA card must fail to open");
            assert!(
                matches!(err, AudioError::DeviceNotFound(_)),
                "expected DeviceNotFound for {missing:?}, got {err:?}"
            );
        }
    }
}
