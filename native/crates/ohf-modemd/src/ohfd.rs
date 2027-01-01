//! Parallel Deep-SNR (`OHFD30` / `OHFD60` / `OHFD120`) RX worker, durable JSONL decode logger,
//! rolling `800 Hz` IQ debug capture dumper, and TX frame builder for `ohf-modemd`.
//!
//! Attached non-blockingly to `on_audio_tap` so the real-time soundcard thread never runs DSP.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use num_complex::Complex64;
use ohf_l2::FieldTrialLogger;
use ohf_phy::{
    decode_ohfd_baseband, encode_ohfd_symbols, modulate_ohfd_audio, ohfd_checkin_status_label,
    ohfd_emcomm_net_mode_label, ohfd_freq_hz_to_idx, ohfd_idx_to_band_freq_hz,
    ohfd_page_ack_reason_label, pack_ohfd_frame, OhfdActivityRef, OhfdBalloonGpsTime,
    OhfdControlPayload, OhfdDecodeResult, OhfdDecoderStage, OhfdFrame, OhfdPayload, OhfdRxConfig,
    OhfdSpotMode, OhfdStreamingDecimator, OhfdTier, OHFD_BASEBAND_FS_HZ, OHFD_SPOT_FREQ_COUNT,
};
use ohf_proto::{dbfs_to_u8, ServerEvent};
use serde_json::{json, Map, Value};

const RX_QUEUE_CAP: usize = 256; // ~12.8 s of 50 ms blocks
const RING_SECONDS: usize = 130; // Covers full 110.08 s OHFD120 + async margin
const RING_CAP_SAMPLES: usize = RING_SECONDS * (OHFD_BASEBAND_FS_HZ as usize);
const SCAN_INTERVAL_SEC: f64 = 15.0;
/// Dial shift (Hz) that triggers an OHFD pre-QSY flush-scan on the old band and ring reset
/// so decodes from the previous band can never be tagged with the new band's frequency.
const QSY_FLUSH_THRESHOLD_HZ: f64 = 100.0;
/// Discard 2 seconds of 48 kHz audio immediately after a QSY to skip CAT/relay/ATU transients.
const POST_QSY_DISCARD_SAMPLES_48K: usize = 48_000 * 2;
/// Ignore brief CAT `None` blips shorter than 5 seconds before treating CAT as lost.
const CAT_NONE_BLIP_TOLERANCE_SAMPLES_48K: usize = 48_000 * 5;
const DEDUP_TTL_SEC: f64 = 180.0;
/// Maximum start-sample jitter (4.0 s @ 800 Hz) tolerated when recognizing the exact same
/// physical burst across overlapping rescans of the ring buffer.
const DEDUP_SAMPLE_TOL_SAMPLES: u64 = 4 * (OHFD_BASEBAND_FS_HZ as u64);
/// Minimum real-time monotonic gap between consecutive RX blocks (e.g. an OHFD TX burst or
/// stream pause) before advancing the 130 s baseband ring with silence zeros so pre-TX audio
/// ages out on real wall-clock time instead of staying frozen in the ring across TX.
const RX_GAP_ZERO_FILL_THRESHOLD_SEC: f64 = 1.5;
/// When an RX gap is at least this long and unscanned pre-gap audio is buffered, run one final
/// pre-gap scan tagged with the true pre-gap timestamp before gap zeros evict old samples.
const RX_GAP_PRESCAN_THRESHOLD_SEC: f64 = 15.0;
/// Maximum number of deferred pre-gap snapshots retained while scans are paused (e.g. across
/// multiple TX/RX turns during an L2 QSO). Caps worst-case memory at ~13.3 MiB (8 x 130 s).
const MAX_DEFERRED_PRE_GAP_SCANS: usize = 8;
/// Rescans of the same frame jitter by a few tenths of a Hz; distinct stations sharing a call,
/// seq and tier inside one TTL window are far rarer than that jitter crossing a fixed bucket edge.
const DEDUP_FREQ_TOL_HZ: f64 = 3.0;
const MAX_DEBUG_CAPTURES: usize = 3;
const OHFD_WF_FFT_SIZE: usize = 1024;
const OHFD_WF_OUT_BINS: usize = 256; // [-100 Hz, +99.22 Hz] @ 0.78125 Hz/bin

/// Maximum age of the smoothed OHFD waterfall spectrum used for quiet-slice `tone0` selection.
const OHFD_WF_QUIET_MAX_AGE: Duration = Duration::from_secs(10);
/// EMA smoothing factor for per-bin OHFD waterfall energy (~3 s time constant at 1 row/s).
const OHFD_WF_EMA_ALPHA: f32 = 0.35;
/// Extra guard skirt (Hz) added on each side of a candidate OHFD TX slice when scoring occupancy.
const OHFD_QUIET_SLICE_GUARD_HZ: f64 = 4.0;
/// Candidates within this many quantized `u8` units (~3 dB) of the quietest slice share random spread.
const OHFD_QUIET_SLICE_BAND_U8: f32 = 6.0;

/// Half-width (Hz) around `ohfd_center_hz` excluded from BUSY detection in Narrow QSO mode
/// (±100 Hz 8-FSK span plus ±20 Hz filter skirt margin → `2480..=2720 Hz` at default `2600 Hz`).
pub const OHFD_GUARD_HALF_BW_HZ: f64 = 120.0;

/// Compute the audio sub-band to exclude from BUSY detection in Narrow QSO mode.
pub fn ohfd_guard_band_hz(enabled: bool, center_hz: f64) -> Option<(f64, f64)> {
    if enabled && center_hz.is_finite() {
        let c = center_hz.clamp(400.0, 3_200.0);
        Some((c - OHFD_GUARD_HALF_BW_HZ, c + OHFD_GUARD_HALF_BW_HZ))
    } else {
        None
    }
}

/// Iterative radix-2 Cooley-Tukey complex FFT in-place (`buf.len()` must be a power of 2).
fn fft_radix2_inplace(buf: &mut [Complex64]) {
    let n = buf.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            buf.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let ang = -2.0 * std::f64::consts::PI / (len as f64);
        let wlen = Complex64::new(ang.cos(), ang.sin());
        let half = len >> 1;
        for start in (0..n).step_by(len) {
            let mut w = Complex64::new(1.0, 0.0);
            for k in 0..half {
                let u = buf[start + k];
                let v = buf[start + k + half] * w;
                buf[start + k] = u + v;
                buf[start + k + half] = u - v;
                w *= wlen;
            }
        }
        len <<= 1;
    }
}

/// Compute a 256-bin (`±100 Hz`, `0.78125 Hz/bin`) quantized `u8` spectrum row from the tail of `ring`.
fn compute_ohfd_waterfall_row(ring: &VecDeque<Complex64>) -> Vec<u8> {
    let mut buf = vec![Complex64::new(0.0, 0.0); OHFD_WF_FFT_SIZE];
    let avail = ring.len().min(OHFD_WF_FFT_SIZE);
    let offset = OHFD_WF_FFT_SIZE - avail;
    let start = ring.len() - avail;
    let mut win_sum = 0.0_f64;
    for i in 0..avail {
        let w = if avail > 1 {
            0.5 - 0.5 * (2.0 * std::f64::consts::PI * (i as f64) / ((avail - 1) as f64)).cos()
        } else {
            1.0
        };
        buf[offset + i] = ring[start + i] * w;
        win_sum += w;
    }
    let norm = (win_sum * 0.5).max(1.0);
    fft_radix2_inplace(&mut buf);

    let half_out = OHFD_WF_OUT_BINS / 2; // 128 bins each side of DC = ±100 Hz
    let mut out = Vec::with_capacity(OHFD_WF_OUT_BINS);
    for bin in buf.iter().skip(OHFD_WF_FFT_SIZE - half_out) {
        let mag = bin.norm() / norm;
        let db = 20.0 * (mag.max(1e-6)).log10();
        out.push(dbfs_to_u8(db as f32));
    }
    for bin in buf.iter().take(half_out) {
        let mag = bin.norm() / norm;
        let db = 20.0 * (mag.max(1e-6)).log10();
        out.push(dbfs_to_u8(db as f32));
    }
    out
}

/// Howard Hinnant's civil-from-days conversion: returns `(year, month 1..=12, day 1..=31)`.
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

fn now_utc_parts() -> (i32, u32, u32, u32, u32, u32, u32, u32) {
    utc_parts_at(SystemTime::now())
}

fn utc_parts_at(t: SystemTime) -> (i32, u32, u32, u32, u32, u32, u32, u32) {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let (y, mo, d) = civil_from_days(days);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    (y, mo, d, hh, mm, ss, dur.subsec_millis(), dur.subsec_nanos())
}

fn utc_rfc3339_ms() -> String {
    let (y, mo, d, hh, mm, ss, ms, _) = now_utc_parts();
    format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{ms:03}Z")
}

/// Estimated UTC start of a frame found at `start_sec` in a scan window of `window_sec` whose
/// last sample arrived at `window_end`, rounded to the whole second (RFC 3339, no fraction).
fn frame_start_utc(window_end: SystemTime, window_sec: f64, start_sec: f64) -> Option<String> {
    let back = window_sec - start_sec;
    if !back.is_finite() || back < 0.0 {
        return None;
    }
    let t = window_end.checked_sub(Duration::from_secs_f64(back))?;
    let rounded = t.checked_add(Duration::from_millis(500))?;
    let (y, mo, d, hh, mm, ss, _, _) = utc_parts_at(rounded);
    Some(format!("{y:04}-{mo:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z"))
}

fn utc_day_string() -> String {
    let (y, mo, d, _, _, _, _, _) = now_utc_parts();
    format!("{y:04}-{mo:02}-{d:02}")
}

fn utc_stamp_compact() -> String {
    let (y, mo, d, hh, mm, ss, ms, _) = now_utc_parts();
    format!("{y:04}{mo:02}{d:02}_{hh:02}{mm:02}{ss:02}_{ms:03}Z")
}

/// Convert a typed [`OhfdPayload`] into a schema-tagged JSON object for IPC & JSONL logs.
pub fn ohfd_payload_to_json(payload: &OhfdPayload) -> (u8, Value) {
    match payload {
        OhfdPayload::Beacon { caps, tag } => (
            0,
            json!({ "kind": "beacon", "caps": caps, "tag": tag }),
        ),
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

/// Parse an [`OhfdPayload`] from `(schema, json_object)` for `OHFD_TX`.
///
/// Strict: a missing (or `null`) field takes its documented default, but a field of the wrong
/// type or outside the range the frame can carry is an error rather than being silently clamped,
/// so a malformed request never goes on air with different telemetry than the client asked for.
pub fn ohfd_payload_from_json(schema: u8, v: &Value) -> Result<OhfdPayload, String> {
    let field = |k: &str| v.get(k).filter(|x| !x.is_null());
    let opt_u = |k: &str, max: u64| -> Result<Option<u64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_u64() {
                Some(n) if n <= max => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in 0..={max}, got {x}")),
            },
        }
    };
    let opt_u_in = |k: &str, min: u64, max: u64| -> Result<Option<u64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_u64() {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in {min}..={max}, got {x}")),
            },
        }
    };
    let opt_i = |k: &str, min: i64, max: i64| -> Result<Option<i64>, String> {
        match field(k) {
            None => Ok(None),
            Some(x) => match x.as_i64() {
                Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
                _ => Err(format!("'{k}' must be an integer in {min}..={max}, got {x}")),
            },
        }
    };
    let opt_str = |k: &str| -> Result<String, String> {
        match field(k) {
            None => Ok(String::new()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(x) => Err(format!("'{k}' must be a string, got {x}")),
        }
    };
    let opt_bool = |k: &str| -> Result<bool, String> {
        match field(k) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(x) => Err(format!("'{k}' must be a boolean, got {x}")),
        }
    };
    let parse_freq_idx = |idx_key: &str, hz_key: &str| -> Result<Option<u16>, String> {
        if let Some(idx) = opt_u(idx_key, (OHFD_SPOT_FREQ_COUNT - 1) as u64)? {
            return Ok(Some(idx as u16));
        }
        if let Some(hz) = opt_u(hz_key, 500_000_000)? {
            return ohfd_freq_hz_to_idx(hz as u32)
                .map(Some)
                .ok_or_else(|| format!("'{hz_key}' {hz} Hz is outside the OHFD cross-band table"));
        }
        Ok(None)
    };
    let parse_dv_half_v = |v_key: &str, dv_key: &str| -> Result<Option<u8>, String> {
        match field(v_key) {
            None => opt_u(dv_key, 150)?.map(|x| x as u8).pipe_ok(),
            Some(x) => match x.as_f64() {
                Some(fv) if fv.is_finite() && (0.0..=15.0).contains(&fv) => {
                    Ok(Some((fv * 10.0).round() as u8))
                }
                _ => Err(format!("'{v_key}' must be a number in 0..=15.0, got {x}")),
            },
        }
    };

    match schema {
        0 => Ok(OhfdPayload::Beacon {
            caps: opt_u("caps", 255)?.unwrap_or(0) as u8,
            tag: opt_str("tag")?,
        }),
        1 => {
            let gps_stale = opt_bool("gps_stale")?;
            let gps_live_opt = match field("gps_live") {
                None => None,
                Some(x) => match x.as_bool() {
                    Some(b) => Some(b),
                    None => return Err(format!("'gps_live' must be a boolean, got {x}")),
                },
            };
            let gps_even = match opt_u("gps_even_sec", 58)? {
                Some(sec) if !sec.is_multiple_of(2) => {
                    return Err(format!(
                        "'gps_even_sec' must be an even UTC second in 0..=58, got {sec}"
                    ));
                }
                Some(sec) => Some(sec as u8),
                None => None,
            };
            if gps_live_opt == Some(true) && gps_even.is_none() {
                return Err(
                    "'gps_even_sec' (even 0..=58) is required when 'gps_live' is true".into(),
                );
            }
            if gps_live_opt == Some(false) && gps_even.is_some() {
                return Err("'gps_live: false' conflicts with 'gps_even_sec'".into());
            }
            if gps_stale && (gps_even.is_some() || gps_live_opt == Some(true)) {
                return Err("'gps_stale: true' conflicts with live GPS fix fields".into());
            }
            let gps_time = if let Some(sec) = gps_even {
                OhfdBalloonGpsTime::LiveEvenSec(sec)
            } else if gps_stale {
                OhfdBalloonGpsTime::Stale
            } else {
                OhfdBalloonGpsTime::NoFix
            };
            Ok(OhfdPayload::Balloon {
                gps_time,
                grid8_suffix: opt_u("grid8_suffix", 99)?.map(|x| x as u8),
                altitude_m: opt_u("altitude_m", 42_640)?.map(|x| x as u16),
                temp_c: opt_i("temp_c", -70, 54)?.map(|x| x as i8),
                voltage_mv: opt_u_in("voltage_mv", 1_800, 5_520)?.map(|x| x as u16),
                speed_kt: opt_u("speed_kt", 168)?.map(|x| x as u8),
            })
        }
        2 => {
            let voltage_dv = match field("voltage_v") {
                None => opt_u("voltage_dv", 252)?.map(|x| x as u8),
                Some(x) => match x.as_f64() {
                    Some(fv) if fv.is_finite() && (0.0..=25.2).contains(&fv) => {
                        Some((fv * 10.0).round() as u8)
                    }
                    _ => return Err(format!("'voltage_v' must be a number in 0..=25.2, got {x}")),
                },
            };
            let temp_tenths_c = match field("temp_c") {
                None => opt_i("temp_tenths_c", -450, 820)?.map(|x| x as i16),
                Some(x) => match x.as_f64() {
                    Some(ft) if ft.is_finite() && (-45.0..=82.0).contains(&ft) => {
                        Some((ft * 10.0).round() as i16)
                    }
                    _ => return Err(format!("'temp_c' must be a number in -45.0..=82.0, got {x}")),
                },
            };
            Ok(OhfdPayload::Weather {
                voltage_dv,
                temp_tenths_c,
                pressure_hpa: opt_u_in("pressure_hpa", 930, 1056)?.map(|x| x as u16),
                humidity_pct: opt_u("humidity_pct", 100)?.map(|x| x as u8),
                wind_kt: opt_u("wind_kt", 60)?.map(|x| x as u8),
                alarm_flags: opt_u("alarm_flags", 31)?.unwrap_or(0) as u8,
            })
        }
        3 => {
            let mut ch = [0u8; 4];
            match field("ch") {
                None => {}
                Some(Value::Array(arr)) if arr.len() <= 4 => {
                    for (slot, x) in ch.iter_mut().zip(arr) {
                        *slot = match x.as_u64() {
                            Some(n) if n <= 255 => n as u8,
                            _ => return Err(format!("'ch' values must be integers in 0..=255, got {x}")),
                        };
                    }
                }
                Some(x) => return Err(format!("'ch' must be an array of at most 4 integers, got {x}")),
            }
            Ok(OhfdPayload::AprsTelemetry {
                ch,
                digital_bits: opt_u("digital_bits", 63)?.unwrap_or(0) as u8,
            })
        }
        4 => Ok(OhfdPayload::ShortText {
            category: opt_u("category", 3)?.unwrap_or(0) as u8,
            text: opt_str("text")?,
        }),
        5 => {
            let freq_idx = parse_freq_idx("freq_idx", "freq_hz")?;
            let mode = match field("mode_id") {
                Some(x) => match x.as_u64() {
                    Some(n) if n <= 15 => OhfdSpotMode::from_u8(n as u8),
                    _ => return Err(format!("'mode_id' must be an integer in 0..=15, got {x}")),
                },
                None => match field("mode") {
                    None => OhfdSpotMode::Cw,
                    Some(Value::String(s)) => OhfdSpotMode::parse(s)
                        .ok_or_else(|| format!("unknown OHFD spot mode '{s}'"))?,
                    Some(x) => match x.as_u64() {
                        Some(n) if n <= 15 => OhfdSpotMode::from_u8(n as u8),
                        _ => return Err(format!("'mode' must be a mode string or 0..=15, got {x}")),
                    },
                },
            };
            let activity = match field("activity_ref") {
                Some(x) => match x.as_u64() {
                    Some(n) if n <= 0x7FFFF => OhfdActivityRef::unpack_19(n as u32),
                    _ => return Err(format!("'activity_ref' must be an integer in 0..=0x7FFFF, got {x}")),
                },
                None => match field("activity") {
                    None => OhfdActivityRef::None,
                    Some(Value::String(s)) => OhfdActivityRef::parse_str(s)
                        .ok_or_else(|| format!("invalid OHFD activity reference '{s}'"))?,
                    Some(x) => return Err(format!("'activity' must be a string, got {x}")),
                },
            };
            Ok(OhfdPayload::SelfSpot {
                freq_idx,
                mode,
                activity,
            })
        }
        6 => Ok(OhfdPayload::PrecisionPos {
            lat_sub7: opt_u("lat_sub7", 127)?.unwrap_or(0) as u8,
            lon_sub7: opt_u("lon_sub7", 127)?.unwrap_or(0) as u8,
            course_deg: opt_u("course_deg", 359)?.map(|x| x as u16),
            speed_kt: opt_u("speed_kt", 60)?.map(|x| x as u8),
            voltage_dv: parse_dv_half_v("voltage_v", "voltage_dv")?,
            temp_c: opt_i("temp_c", -40, 80)?.map(|x| x as i8),
            check_in_status: opt_u("check_in_status", 8)?.unwrap_or(0) as u8,
        }),
        7 => {
            const MAX35: u64 = (1u64 << 35) - 1;
            let sub_id = match field("sub_id") {
                Some(x) => match x.as_u64() {
                    Some(n) if n <= 7 => n as u8,
                    _ => return Err(format!("'sub_id' must be an integer in 0..=7, got {x}")),
                },
                None => match field("kind").and_then(Value::as_str) {
                    Some("page_ack") => 0,
                    Some("emcomm_sitrep") => 1,
                    Some("extended_call") => 2,
                    Some("raw") | None => 7,
                    Some(other) => return Err(format!("unknown Schema 7 control kind '{other}'")),
                },
            };
            let parse_bits35 = || -> Result<u64, String> {
                let raw = match field("bits35_hex") {
                    Some(Value::String(s)) => {
                        let stripped = s
                            .strip_prefix("0x")
                            .or_else(|| s.strip_prefix("0X"))
                            .unwrap_or(s);
                        u64::from_str_radix(stripped, 16)
                            .map_err(|e| format!("invalid bits35_hex: {e}"))?
                    }
                    Some(x) => return Err(format!("'bits35_hex' must be a hex string, got {x}")),
                    None => opt_u("bits35", MAX35)?.unwrap_or(0),
                };
                if raw > MAX35 {
                    return Err(format!("raw payload 0x{raw:X} does not fit in 35 bits"));
                }
                Ok(raw)
            };
            let ctrl = match sub_id {
                0 => {
                    let target_call = opt_str("target_call")?;
                    if target_call.trim().is_empty() || target_call.trim().len() > 6 {
                        return Err(format!(
                            "'target_call' must be 1..=6 characters, got {target_call:?}"
                        ));
                    }
                    OhfdControlPayload::PageAck {
                        target_call,
                        reason: opt_u("reason", 7)?.unwrap_or(0) as u8,
                    }
                }
                1 => OhfdControlPayload::EmcommSitrep {
                    severity: opt_u("severity", 15)?.unwrap_or(0) as u8,
                    needs_mask: opt_u("needs_mask", 15)?.unwrap_or(0) as u8,
                    headcount_bucket: opt_u("headcount_bucket", 15)?.unwrap_or(0) as u8,
                    battery_dv: parse_dv_half_v("battery_v", "battery_dv")?,
                    net_freq_idx: parse_freq_idx("net_freq_idx", "net_freq_hz")?,
                    net_mode: opt_u("net_mode", 7)?.unwrap_or(0) as u8,
                },
                2 => OhfdControlPayload::ExtendedCall {
                    call_suffix: opt_str("call_suffix")?,
                    caps: opt_u("caps", 255)?.unwrap_or(0) as u8,
                    aux11: opt_u("aux11", 0x7FF)?.unwrap_or(0) as u16,
                },
                3..=6 => OhfdControlPayload::Reserved {
                    sub_id,
                    bits35: parse_bits35()?,
                },
                _ => OhfdControlPayload::Raw {
                    bits35: parse_bits35()?,
                },
            };
            Ok(OhfdPayload::Control(ctrl))
        }
        other => Err(format!("unsupported OHFD schema {other} (expected 0..=7)")),
    }
}

trait PipeOk: Sized {
    fn pipe_ok<E>(self) -> Result<Self, E> {
        Ok(self)
    }
}
impl<T> PipeOk for T {}

pub fn parse_ohfd_tier(s: &str) -> Result<OhfdTier, String> {
    match s.trim().to_ascii_uppercase().as_str() {
        "OHFD30" | "D30" | "30" => Ok(OhfdTier::Ohfd30),
        "OHFD60" | "D60" | "60" => Ok(OhfdTier::Ohfd60),
        "OHFD120" | "D120" | "120" => Ok(OhfdTier::Ohfd120),
        other => Err(format!("invalid OHFD tier '{other}' (expected OHFD30, OHFD60, or OHFD120)")),
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn stage_label(stage: OhfdDecoderStage) -> String {
    match stage {
        OhfdDecoderStage::Bp => "BP".to_owned(),
        OhfdDecoderStage::Osd(ord) => format!("OSD{ord}"),
    }
}

/// Snapshot of runtime `OHFD` health/stats for `LinkStatus` and diagnostic ZIP bundles.
#[derive(Debug, Clone)]
pub struct OhfdStatusSnapshot {
    pub enabled: bool,
    pub center_hz: f32,
    pub rx_count: u64,
    pub tx_count: u64,
    pub tx_active: bool,
    pub last_scan_ms: Option<f32>,
    pub last_error: Option<String>,
    pub log_path: Option<String>,
}

/// Choose an auto `tone0` offset (Hz relative to `center_hz`, inside `[-80, +80 - bw_hz]`).
///
/// When a fresh 256-bin (`±100 Hz`, `0.78125 Hz/bin`) OHFD waterfall spectrum is available,
/// scores candidate slices across `[-80, +80 - bw_hz]` (including a `±4 Hz` edge guard) and
/// chooses randomly among all slices within `~3 dB` of the quietest slice so beacons spread
/// evenly on an empty band and automatically tuck into open gaps on a busy sub-band.
fn pick_quiet_offset_hz(
    spectrum: Option<&[f32; OHFD_WF_OUT_BINS]>,
    bw_hz: f64,
    rng_unit: f64,
) -> f64 {
    let u = rng_unit.clamp(0.0, 0.999_999_999);
    let max_off = (80.0 - bw_hz).max(-70.0);
    let span = (max_off - (-80.0)).max(1.0);
    let Some(spec) = spectrum else {
        return -80.0 + u * span;
    };

    const BIN_HZ: f64 = 200.0 / (OHFD_WF_OUT_BINS as f64); // 0.78125 Hz/bin
    let step_hz = 2.0_f64;
    let mut candidates: Vec<f64> = Vec::with_capacity(((span / step_hz).floor() as usize) + 2);
    let mut off = -80.0_f64;
    while off < max_off - 1e-6 {
        candidates.push(off);
        off += step_hz;
    }
    candidates.push(max_off);

    let mut scores: Vec<(f64, f32)> = Vec::with_capacity(candidates.len());
    let mut min_score = f32::INFINITY;

    for off in candidates {
        let lo_hz = (off - OHFD_QUIET_SLICE_GUARD_HZ).clamp(-100.0, 99.0);
        let hi_hz = (off + bw_hz + OHFD_QUIET_SLICE_GUARD_HZ).clamp(lo_hz + BIN_HZ, 100.0);
        let b0 = (((lo_hz + 100.0) / BIN_HZ).floor() as usize).min(OHFD_WF_OUT_BINS - 1);
        let b1 = (((hi_hz + 100.0) / BIN_HZ).ceil() as usize).clamp(b0 + 1, OHFD_WF_OUT_BINS);
        let mut max_v = 0.0_f32;
        let mut sum_v = 0.0_f32;
        for &v in &spec[b0..b1] {
            if v > max_v {
                max_v = v;
            }
            sum_v += v;
        }
        let mean_v = sum_v / ((b1 - b0) as f32);
        let score = 0.6 * max_v + 0.4 * mean_v;
        if score < min_score {
            min_score = score;
        }
        scores.push((off, score));
    }

    if !min_score.is_finite() {
        return -80.0 + u * span;
    }

    let quiet: Vec<f64> = scores
        .into_iter()
        .filter(|&(_, sc)| sc <= min_score + OHFD_QUIET_SLICE_BAND_U8)
        .map(|(off, _)| off)
        .collect();
    if quiet.is_empty() {
        return -80.0 + u * span;
    }
    let idx = ((u * (quiet.len() as f64)).floor() as usize).min(quiet.len() - 1);
    quiet[idx]
}

struct SharedState {
    enabled: bool,
    center_hz: f64,
    save_captures: bool,
    last_scan_ms: Option<f32>,
    last_error: Option<String>,
    last_log_path: Option<String>,
    ring_snapshot: Vec<Complex64>,
    wf_ema: Option<([f32; OHFD_WF_OUT_BINS], Instant)>,
    last_dial_hz: Option<f64>,
    tx_seq: u8,
    scan_interval_sec: f64,
    pause_scans_fn: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

/// Effective cooldown (seconds) before the next `OHFD` scan starts after the previous scan ends.
///
/// Caps CPU share around ~28% of one core on slower machines (e.g. a 7.9 s scan waits ~19.7 s)
/// while leaving fast machines at `base_interval_sec` (default 15 s).
pub fn ohfd_scan_cooldown_sec(base_interval_sec: f64, last_scan_ms: Option<f32>) -> f64 {
    if base_interval_sec <= 0.0 {
        return 0.0;
    }
    let adaptive = last_scan_ms
        .filter(|ms| ms.is_finite() && *ms > 0.0)
        .map(|ms| ((ms as f64) / 1000.0) * 2.5)
        .unwrap_or(0.0);
    base_interval_sec.max(adaptive).min(60.0)
}

struct DeferredOhfdScan {
    buf: Vec<Complex64>,
    total_samples: u64,
    dial_hz: Option<f64>,
    window_end: SystemTime,
    center_hz: f64,
}

/// Suppresses repeat reports of one frame across overlapping rescans of the RX ring.
///
/// Matches on `(callsign, seq, tier)` plus a carrier within [`DEDUP_FREQ_TOL_HZ`], pinned by
/// **both** wall-clock TTL ([`DEDUP_TTL_SEC`]) and absolute ring-buffer sample position
/// (`abs_start_sample`). Retaining an entry until its samples physically age out of the ring
/// buffer guarantees that a stalled/paused ring (e.g. across a long TX burst or host sleep) can
/// never re-decode and emit the same physical burst twice after the wall-clock TTL expires.
#[derive(Default)]
struct OhfdDedup {
    seen: Vec<(String, u8, OhfdTier, f64, Instant, u64)>,
}

impl OhfdDedup {
    /// Returns `true` (and remembers it) the first time a frame is heard inside the ring/TTL window.
    #[allow(clippy::too_many_arguments)]
    fn is_new(
        &mut self,
        call: &str,
        seq: u8,
        tier: OhfdTier,
        carrier_hz: f64,
        now: Instant,
        window_start_sample: u64,
        frame_abs_sample: u64,
    ) -> bool {
        self.seen.retain(|e| {
            let in_ttl = now.saturating_duration_since(e.4).as_secs_f64() < DEDUP_TTL_SEC;
            let in_ring = e.5.saturating_add(DEDUP_SAMPLE_TOL_SAMPLES) >= window_start_sample;
            in_ttl || in_ring
        });
        let dup = self.seen.iter().any(|(c, sq, t, f, ts, abs_s)| {
            if c != call || *sq != seq || *t != tier || (f - carrier_hz).abs() > DEDUP_FREQ_TOL_HZ {
                return false;
            }
            let same_ring_burst = abs_s.abs_diff(frame_abs_sample) <= DEDUP_SAMPLE_TOL_SAMPLES;
            let within_ttl = now.saturating_duration_since(*ts).as_secs_f64() < DEDUP_TTL_SEC;
            same_ring_burst || within_ttl
        });
        if !dup {
            self.seen
                .push((call.to_owned(), seq, tier, carrier_hz, now, frame_abs_sample));
        }
        !dup
    }
}

/// Write an 800 Hz complex-float32 capture plus its JSON metadata to `<log_dir>/ohfd_debug/`,
/// keeping only the newest [`MAX_DEBUG_CAPTURES`].
fn write_ohfd_capture(log_dir: &Path, buf: &[Complex64], meta: Value) -> Result<PathBuf, String> {
    let dbg_dir = log_dir.join("ohfd_debug");
    fs::create_dir_all(&dbg_dir).map_err(|e| format!("create ohfd_debug dir: {e}"))?;
    let stamp = utc_stamp_compact();
    let cf32_path = dbg_dir.join(format!("ohfd_window_800hz_{stamp}.cf32"));
    let meta_path = dbg_dir.join(format!("ohfd_window_800hz_{stamp}.json"));

    let mut bytes = Vec::with_capacity(buf.len() * 8);
    for s in buf {
        bytes.extend_from_slice(&(s.re as f32).to_le_bytes());
        bytes.extend_from_slice(&(s.im as f32).to_le_bytes());
    }
    fs::write(&cf32_path, &bytes).map_err(|e| format!("write cf32 capture: {e}"))?;
    let _ = fs::write(&meta_path, serde_json::to_vec_pretty(&meta).unwrap_or_default());

    prune_old_captures(&dbg_dir);
    Ok(cf32_path)
}

pub type OhfdEventSink = Arc<dyn Fn(ServerEvent) + Send + Sync>;

/// Parallel `OHFD30/60/120` RX worker + durable JSONL logger + rolling `800 Hz` debug capture.
pub struct OhfdService {
    shared: Arc<Mutex<SharedState>>,
    tx_audio: mpsc::SyncSender<(Vec<f64>, Option<f64>, SystemTime, Instant)>,
    dial_freq_fn: Arc<dyn Fn() -> Option<f64> + Send + Sync>,
    enabled_flag: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    rx_count: Arc<AtomicU64>,
    tx_count: Arc<AtomicU64>,
    next_tx_id: AtomicU64,
    tx_running: Arc<AtomicBool>,
    /// Per-transmission abort flag held while an OHFD TX is active (mutex-guarded so
    /// `try_begin_tx` and `request_tx_abort` never race across a slot transition).
    active_tx_abort: Mutex<Option<Arc<AtomicBool>>>,
    event_sink: OhfdEventSink,
    rx_drops: Arc<AtomicU64>,
    log_dir: PathBuf,
    worker: Mutex<Option<JoinHandle<()>>>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
}

impl OhfdService {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        enabled: bool,
        center_hz: f64,
        save_captures: bool,
        log_dir: impl AsRef<Path>,
        reporter_callsign: String,
        reporter_grid: String,
        dial_freq_fn: Arc<dyn Fn() -> Option<f64> + Send + Sync>,
        event_sink: OhfdEventSink,
        logger: Option<Arc<FieldTrialLogger>>,
    ) -> std::io::Result<Self> {
        let log_dir = log_dir.as_ref().to_path_buf();
        let center_clamped = center_hz.clamp(400.0, 3_200.0);
        let shared = Arc::new(Mutex::new(SharedState {
            enabled,
            center_hz: center_clamped,
            save_captures,
            last_scan_ms: None,
            last_error: None,
            last_log_path: None,
            ring_snapshot: Vec::new(),
            wf_ema: None,
            last_dial_hz: None,
            tx_seq: 0,
            scan_interval_sec: SCAN_INTERVAL_SEC,
            pause_scans_fn: None,
        }));
        let (tx_audio, rx_audio) =
            mpsc::sync_channel::<(Vec<f64>, Option<f64>, SystemTime, Instant)>(RX_QUEUE_CAP);
        let dial_freq_tap = Arc::clone(&dial_freq_fn);
        let enabled_flag = Arc::new(AtomicBool::new(enabled));
        let closed = Arc::new(AtomicBool::new(false));
        let rx_count = Arc::new(AtomicU64::new(0));
        let tx_count = Arc::new(AtomicU64::new(0));
        let rx_drops = Arc::new(AtomicU64::new(0));

        let shared_bg = Arc::clone(&shared);
        let closed_bg = Arc::clone(&closed);
        let event_sink_service = Arc::clone(&event_sink);
        let rx_cnt_bg = Arc::clone(&rx_count);
        let log_dir_bg = log_dir.clone();

        let worker = thread::Builder::new()
            .name("ohfd-rx".into())
            .spawn(move || {
                let mut ring: VecDeque<Complex64> = VecDeque::with_capacity(RING_CAP_SAMPLES);
                let mut total_ring_samples: u64 = 0;
                let mut last_scanned_ring_samples: u64 = 0;
                // Bounded FIFO queue of pre-gap snapshots saved when long/evicting RX gaps occur
                // while scans are paused (`pause_scans_fn == true`), drained in chronological
                // order once scans unpause so multiple paused gaps never overwrite earlier bursts.
                let mut deferred_pre_gap: VecDeque<DeferredOhfdScan> = VecDeque::new();
                let mut audio_accum: Vec<f64> = Vec::with_capacity(48_000 * 2);
                let mut decim = OhfdStreamingDecimator::new(center_clamped);
                let mut last_scan = Instant::now();
                let mut dedup = OhfdDedup::default();
                let mut last_center = center_clamped;
                let mut last_dial_hz: Option<f64> = dial_freq_fn();
                let mut last_sample_time: SystemTime = SystemTime::now();
                let mut last_rx_mono: Option<Instant> = None;
                let mut post_qsy_discard_left: usize = 0;
                let mut none_dial_streak_samples: usize = 0;

                let push_ring =
                    |ring_buf: &mut VecDeque<Complex64>, total: &mut u64, samples: &[Complex64]| {
                        if samples.is_empty() {
                            return;
                        }
                        if samples.len() >= RING_CAP_SAMPLES {
                            ring_buf.clear();
                            ring_buf.extend(&samples[samples.len() - RING_CAP_SAMPLES..]);
                        } else {
                            if ring_buf.len() + samples.len() > RING_CAP_SAMPLES {
                                let drop_n = (ring_buf.len() + samples.len()) - RING_CAP_SAMPLES;
                                ring_buf.drain(..drop_n.min(ring_buf.len()));
                            }
                            ring_buf.extend(samples);
                        }
                        *total = total.saturating_add(samples.len() as u64);
                    };

                let freq_jumped = |prev: Option<f64>, now_d: Option<f64>| -> bool {
                    matches!((prev, now_d), (Some(a), Some(b)) if (b - a).abs() >= QSY_FLUSH_THRESHOLD_HZ)
                };

                let scan_buf_and_emit = |buf: Vec<Complex64>,
                                             total_samples: u64,
                                             dial_hz: Option<f64>,
                                             window_end: SystemTime,
                                             cur_center: f64,
                                             save_captures: bool,
                                             last_scan_ref: &mut Instant,
                                             dedup_ref: &mut OhfdDedup| {
                    let window_sec = buf.len() as f64 / OHFD_BASEBAND_FS_HZ;
                    let window_start_sample = total_samples.saturating_sub(buf.len() as u64);
                    {
                        let mut st = shared_bg.lock().unwrap();
                        st.ring_snapshot.clone_from(&buf);
                        st.last_dial_hz = dial_hz;
                    }

                    let mut tiers = vec![OhfdTier::Ohfd30];
                    if buf.len() >= OhfdTier::Ohfd60.frame_samples_800hz() + 800 {
                        tiers.push(OhfdTier::Ohfd60);
                    }
                    if buf.len() >= OhfdTier::Ohfd120.frame_samples_800hz() + 800 {
                        tiers.push(OhfdTier::Ohfd120);
                    }

                    let cfg = OhfdRxConfig {
                        tiers,
                        search_bw_hz: 200.0,
                        max_drift_hz_per_min: 4.0,
                        time_window_sec: None,
                        osd_order: 3,
                        max_candidates_per_tier: 32,
                        ..OhfdRxConfig::default()
                    };

                    let t0 = Instant::now();
                    let results = decode_ohfd_baseband(&buf, &cfg);
                    let scan_ms = t0.elapsed().as_secs_f32() * 1000.0;
                    // Stamp cooldown *after* decode finishes so slow laptops don't re-enter
                    // immediately back-to-back.
                    *last_scan_ref = Instant::now();
                    {
                        let mut st = shared_bg.lock().unwrap();
                        st.last_scan_ms = Some(scan_ms);
                    }

                    let now_inst = Instant::now();
                    let n_results = results.len();

                    // `--ohfd-save-captures`: keep a rolling copy of each scanned window (pruned to
                    // the newest MAX_DEBUG_CAPTURES) for offline analysis of missed decodes.
                    if save_captures {
                        let meta = json!({
                            "ts_utc": utc_rfc3339_ms(),
                            "fs_hz": OHFD_BASEBAND_FS_HZ,
                            "samples": buf.len(),
                            "duration_sec": (buf.len() as f64) / OHFD_BASEBAND_FS_HZ,
                            "center_hz": cur_center,
                            "dial_freq_hz": dial_hz,
                            "last_scan_ms": scan_ms,
                            "decodes_in_scan": n_results,
                            "auto": true,
                        });
                        if let Err(e) = write_ohfd_capture(&log_dir_bg, &buf, meta) {
                            shared_bg.lock().unwrap().last_error = Some(e);
                        }
                    }

                    for res in results {
                        let carrier_hz = cur_center + res.carrier_offset_hz;
                        let start_off_samples = if res.start_sec.is_finite() {
                            (res.start_sec.clamp(0.0, window_sec) * OHFD_BASEBAND_FS_HZ).round()
                                as u64
                        } else {
                            0
                        };
                        let frame_abs_sample =
                            window_start_sample.saturating_add(start_off_samples);
                        if !dedup_ref.is_new(
                            &res.frame.full_callsign(),
                            res.frame.seq,
                            res.tier,
                            carrier_hz,
                            now_inst,
                            window_start_sample,
                            frame_abs_sample,
                        ) {
                            continue;
                        }
                        rx_cnt_bg.fetch_add(1, Ordering::Relaxed);

                        let ts_utc = utc_rfc3339_ms();
                        let rf_freq_hz = dial_hz.map(|d| d + carrier_hz);
                        let (schema, payload_json) = ohfd_payload_to_json(&res.frame.payload);
                        let raw_hex = pack_ohfd_frame(&res.frame)
                            .map(|b| hex_encode(&b))
                            .unwrap_or_default();
                        let dec_stage = stage_label(res.decoder_stage);

                        // 1. Durable UTC date-rolled JSONL decode file
                        if let Some(path) = append_ohfd_decode_jsonl(
                            &log_dir_bg,
                            &reporter_callsign,
                            &reporter_grid,
                            &ts_utc,
                            rf_freq_hz,
                            carrier_hz,
                            &res,
                            schema,
                            &payload_json,
                            &raw_hex,
                            &dec_stage,
                        ) {
                            let mut st = shared_bg.lock().unwrap();
                            st.last_log_path = Some(path.display().to_string());
                        }

                        // 2. Main session JSONL telemetry log
                        if let Some(ref l) = logger {
                            let mut m = Map::new();
                            m.insert("tier".into(), json!(res.tier.mode_name()));
                            m.insert("src".into(), json!(res.frame.full_callsign()));
                            m.insert("grid".into(), json!(res.frame.grid));
                            m.insert("power_dbm".into(), json!(res.frame.power_dbm));
                            m.insert("seq".into(), json!(res.frame.seq));
                            m.insert("schema".into(), json!(schema));
                            m.insert("payload".into(), payload_json.clone());
                            m.insert("carrier_hz".into(), json!(carrier_hz));
                            m.insert("rf_freq_hz".into(), json!(rf_freq_hz));
                            m.insert("snr_2500_db".into(), json!(res.snr_2500_db));
                            m.insert("drift_hz_per_min".into(), json!(res.drift_hz_per_min));
                            m.insert("decoder_stage".into(), json!(dec_stage));
                            m.insert("raw_hex".into(), json!(raw_hex));
                            l.log_event("ohfd_rx", m);
                        }

                        // 3. Push live ServerEvent::OhfdRx to connected GUI/TUI clients
                        event_sink(ServerEvent::OhfdRx {
                            ts_utc,
                            frame_start_utc: frame_start_utc(window_end, window_sec, res.start_sec),
                            tier: res.tier.mode_name().to_owned(),
                            src: res.frame.callsign.clone(),
                            ssid: res.frame.ssid,
                            full_callsign: res.frame.full_callsign(),
                            grid: res.frame.grid.clone(),
                            power_dbm: res.frame.power_dbm,
                            seq: res.frame.seq,
                            schema,
                            payload: payload_json,
                            carrier_hz: carrier_hz as f32,
                            rf_freq_hz,
                            snr_2500_db: res.snr_2500_db as f32,
                            drift_hz_per_min: res.drift_hz_per_min as f32,
                            decoder_stage: dec_stage,
                            raw_hex,
                        });
                    }
                };

                while !closed_bg.load(Ordering::Relaxed) {
                    let recv_res = rx_audio.recv_timeout(Duration::from_millis(250));
                    let (en, cur_center, save_captures, scan_interval, last_scan_ms, pause_fn) = {
                        let st = shared_bg.lock().unwrap();
                        (
                            st.enabled,
                            st.center_hz,
                            st.save_captures,
                            st.scan_interval_sec,
                            st.last_scan_ms,
                            st.pause_scans_fn.clone(),
                        )
                    };
                    let min_samples = (OhfdTier::Ohfd30.frame_samples_800hz()) + 800;

                    let (blk, blk_dial, blk_time, blk_mono) = match recv_res {
                        Ok(item) => item,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            // Even during RX silence or TX pauses, detect CAT QSY promptly so the
                            // previous band's ring is flushed with its true `last_dial_hz` and
                            // `last_sample_time` before new audio arrives. Transient `None` blips
                            // are ignored unless CAT stays lost across blocks.
                            if en {
                                let live_dial = dial_freq_fn();
                                let should_flush = freq_jumped(last_dial_hz, live_dial)
                                    || (last_dial_hz.is_none()
                                        && live_dial.is_some()
                                        && !ring.is_empty());
                                if should_flush {
                                    if !audio_accum.is_empty() {
                                        let tail = std::mem::take(&mut audio_accum);
                                        let bb = decim.push_chunk(&tail);
                                        push_ring(&mut ring, &mut total_ring_samples, &bb);
                                    }
                                    if !pause_fn.as_ref().is_some_and(|f| f()) {
                                        while !closed_bg.load(Ordering::Relaxed) {
                                            let Some(d) = deferred_pre_gap.pop_front() else {
                                                break;
                                            };
                                            scan_buf_and_emit(
                                                d.buf,
                                                d.total_samples,
                                                d.dial_hz,
                                                d.window_end,
                                                d.center_hz,
                                                save_captures,
                                                &mut last_scan,
                                                &mut dedup,
                                            );
                                        }
                                        if ring.len() >= min_samples {
                                            scan_buf_and_emit(
                                                ring.iter().copied().collect(),
                                                total_ring_samples,
                                                last_dial_hz,
                                                last_sample_time,
                                                cur_center,
                                                save_captures,
                                                &mut last_scan,
                                                &mut dedup,
                                            );
                                        }
                                    }
                                    audio_accum.clear();
                                    ring.clear();
                                    deferred_pre_gap.clear();
                                    total_ring_samples = total_ring_samples
                                        .saturating_add(RING_CAP_SAMPLES as u64);
                                    last_scanned_ring_samples = total_ring_samples;
                                    decim.reset(cur_center);
                                    dedup.seen.clear();
                                    shared_bg.lock().unwrap().wf_ema = None;
                                    last_dial_hz = live_dial;
                                    last_rx_mono = None;
                                    none_dial_streak_samples = 0;
                                    post_qsy_discard_left = POST_QSY_DISCARD_SAMPLES_48K;
                                    last_scan = Instant::now();
                                } else {
                                    if last_dial_hz.is_none() && live_dial.is_some() {
                                        last_dial_hz = live_dial;
                                    }
                                    while !closed_bg.load(Ordering::Relaxed)
                                        && !deferred_pre_gap.is_empty()
                                        && !pause_fn.as_ref().is_some_and(|f| f())
                                    {
                                        if let Some(d) = deferred_pre_gap.pop_front() {
                                            scan_buf_and_emit(
                                                d.buf,
                                                d.total_samples,
                                                d.dial_hz,
                                                d.window_end,
                                                d.center_hz,
                                                save_captures,
                                                &mut last_scan,
                                                &mut dedup,
                                            );
                                        }
                                    }
                                }
                            } else if !ring.is_empty()
                                || !audio_accum.is_empty()
                                || last_rx_mono.is_some()
                                || !deferred_pre_gap.is_empty()
                            {
                                // When OHFD is disabled, `push_audio` stops sending blocks so the
                                // `!en` branch below may never run. Reset ring & gap state here so
                                // re-enabling OHFD later never prescans stale pre-disable audio.
                                audio_accum.clear();
                                ring.clear();
                                deferred_pre_gap.clear();
                                total_ring_samples =
                                    total_ring_samples.saturating_add(RING_CAP_SAMPLES as u64);
                                last_scanned_ring_samples = total_ring_samples;
                                decim.reset(cur_center);
                                shared_bg.lock().unwrap().wf_ema = None;
                                post_qsy_discard_left = 0;
                                none_dial_streak_samples = 0;
                                last_rx_mono = None;
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    if !en {
                        audio_accum.clear();
                        ring.clear();
                        deferred_pre_gap.clear();
                        total_ring_samples =
                            total_ring_samples.saturating_add(RING_CAP_SAMPLES as u64);
                        last_scanned_ring_samples = total_ring_samples;
                        decim.reset(cur_center);
                        shared_bg.lock().unwrap().wf_ema = None;
                        post_qsy_discard_left = 0;
                        none_dial_streak_samples = 0;
                        last_dial_hz = blk_dial;
                        last_rx_mono = None;
                        continue;
                    }
                    if (cur_center - last_center).abs() > 0.5 {
                        audio_accum.clear();
                        ring.clear();
                        deferred_pre_gap.clear();
                        total_ring_samples =
                            total_ring_samples.saturating_add(RING_CAP_SAMPLES as u64);
                        last_scanned_ring_samples = total_ring_samples;
                        decim.reset(cur_center);
                        shared_bg.lock().unwrap().wf_ema = None;
                        last_center = cur_center;
                        last_rx_mono = None;
                    }

                    // Track sustained CAT loss vs transient `None` blips: ignore brief `None`
                    // readings (< 5 s) while preserving `last_dial_hz`; only flush on a genuine
                    // >= 100 Hz dial jump, sustained CAT loss (>= 5 s), or untagged -> tagged
                    // transition with buffered audio.
                    let sustained_cat_loss = match (last_dial_hz, blk_dial) {
                        (Some(_), None) => {
                            none_dial_streak_samples =
                                none_dial_streak_samples.saturating_add(blk.len());
                            none_dial_streak_samples >= CAT_NONE_BLIP_TOLERANCE_SAMPLES_48K
                        }
                        _ => {
                            none_dial_streak_samples = 0;
                            false
                        }
                    };
                    let untagged_to_tagged =
                        last_dial_hz.is_none() && blk_dial.is_some() && !ring.is_empty();
                    if freq_jumped(last_dial_hz, blk_dial)
                        || sustained_cat_loss
                        || untagged_to_tagged
                    {
                        // Decimate any remaining pre-QSY tail in `audio_accum` into `ring`, run a
                        // final flush-scan tagged with the OLD band (`last_dial_hz`) and its true
                        // `last_sample_time`, then clear ring + dedup so Band B decodes are never
                        // mis-tagged or falsely suppressed by Band A dedup entries.
                        if !audio_accum.is_empty() {
                            let tail = std::mem::take(&mut audio_accum);
                            let bb = decim.push_chunk(&tail);
                            push_ring(&mut ring, &mut total_ring_samples, &bb);
                        }
                        if !pause_fn.as_ref().is_some_and(|f| f()) {
                            while !closed_bg.load(Ordering::Relaxed) {
                                let Some(d) = deferred_pre_gap.pop_front() else {
                                    break;
                                };
                                scan_buf_and_emit(
                                    d.buf,
                                    d.total_samples,
                                    d.dial_hz,
                                    d.window_end,
                                    d.center_hz,
                                    save_captures,
                                    &mut last_scan,
                                    &mut dedup,
                                );
                            }
                            if ring.len() >= min_samples {
                                scan_buf_and_emit(
                                    ring.iter().copied().collect(),
                                    total_ring_samples,
                                    last_dial_hz,
                                    last_sample_time,
                                    cur_center,
                                    save_captures,
                                    &mut last_scan,
                                    &mut dedup,
                                );
                            }
                        }
                        audio_accum.clear();
                        ring.clear();
                        deferred_pre_gap.clear();
                        total_ring_samples =
                            total_ring_samples.saturating_add(RING_CAP_SAMPLES as u64);
                        last_scanned_ring_samples = total_ring_samples;
                        decim.reset(cur_center);
                        dedup.seen.clear();
                        shared_bg.lock().unwrap().wf_ema = None;
                        last_dial_hz = blk_dial;
                        last_rx_mono = None;
                        none_dial_streak_samples = 0;
                        last_sample_time = blk_time;
                        post_qsy_discard_left =
                            POST_QSY_DISCARD_SAMPLES_48K.saturating_sub(blk.len());
                        last_scan = Instant::now();
                        continue;
                    }

                    // Update `last_dial_hz` on every sub-threshold block so gradual fine tuning
                    // (< 100 Hz steps) tracks smoothly without accumulating to a false QSY flush.
                    let pre_gap_dial = last_dial_hz;
                    if let Some(d) = blk_dial {
                        last_dial_hz = Some(d);
                    }
                    let effective_dial = blk_dial.or(last_dial_hz);
                    if post_qsy_discard_left > 0 {
                        last_sample_time = blk_time;
                        if blk.len() <= post_qsy_discard_left {
                            post_qsy_discard_left -= blk.len();
                            continue;
                        }
                        audio_accum.extend_from_slice(&blk[post_qsy_discard_left..]);
                        post_qsy_discard_left = 0;
                        last_rx_mono = Some(blk_mono);
                    } else {
                        // Advance the 130 s baseband ring across real-time RX gaps (such as an
                        // OHFD30/60/120 TX burst, stream stall, or host suspend) so pre-TX audio
                        // ages out on real time instead of staying frozen in the ring and later
                        // re-decoding after the wall-clock dedup TTL expires.
                        if let Some(prev_mono) = last_rx_mono {
                            // `push_audio` stamps `Instant::now()` at block end, so
                            // `blk_mono - prev_mono = gap + curr_dur`.
                            let curr_dur_sec = (blk.len() as f64) / 48_000.0;
                            let elapsed_sec =
                                blk_mono.saturating_duration_since(prev_mono).as_secs_f64();
                            let gap_sec = elapsed_sec - curr_dur_sec;
                            if gap_sec >= RX_GAP_ZERO_FILL_THRESHOLD_SEC
                                && (!ring.is_empty() || !audio_accum.is_empty())
                            {
                                if !audio_accum.is_empty() {
                                    let tail = std::mem::take(&mut audio_accum);
                                    let bb = decim.push_chunk(&tail);
                                    push_ring(&mut ring, &mut total_ring_samples, &bb);
                                }
                                let missing_800 =
                                    (gap_sec * OHFD_BASEBAND_FS_HZ).round() as usize;
                                let will_evict =
                                    ring.len().saturating_add(missing_800) > RING_CAP_SAMPLES;
                                let cooldown = ohfd_scan_cooldown_sec(scan_interval, last_scan_ms);
                                let should_prescan = gap_sec >= RX_GAP_PRESCAN_THRESHOLD_SEC
                                    || (will_evict
                                        && (gap_sec >= 5.0
                                            || last_scan.elapsed().as_secs_f64() >= cooldown));
                                if should_prescan
                                    && ring.len() >= min_samples
                                    && total_ring_samples > last_scanned_ring_samples
                                {
                                    let snap: Vec<Complex64> = ring.iter().copied().collect();
                                    let snap_dial = pre_gap_dial.or(effective_dial);
                                    if pause_fn.as_ref().is_some_and(|f| f()) {
                                        // Scans are temporarily paused (e.g. active L2 QSO or
                                        // recent RX shed): enqueue into the bounded FIFO queue so
                                        // gap zeros can advance the live ring without losing
                                        // unscanned pre-gap bursts across multiple paused gaps.
                                        if deferred_pre_gap.len() >= MAX_DEFERRED_PRE_GAP_SCANS {
                                            deferred_pre_gap.pop_front();
                                        }
                                        deferred_pre_gap.push_back(DeferredOhfdScan {
                                            buf: snap,
                                            total_samples: total_ring_samples,
                                            dial_hz: snap_dial,
                                            window_end: last_sample_time,
                                            center_hz: cur_center,
                                        });
                                    } else {
                                        while !closed_bg.load(Ordering::Relaxed)
                                            && !pause_fn.as_ref().is_some_and(|f| f())
                                        {
                                            let Some(d) = deferred_pre_gap.pop_front() else {
                                                break;
                                            };
                                            scan_buf_and_emit(
                                                d.buf,
                                                d.total_samples,
                                                d.dial_hz,
                                                d.window_end,
                                                d.center_hz,
                                                save_captures,
                                                &mut last_scan,
                                                &mut dedup,
                                            );
                                        }
                                        if pause_fn.as_ref().is_some_and(|f| f()) {
                                            if deferred_pre_gap.len() >= MAX_DEFERRED_PRE_GAP_SCANS {
                                                deferred_pre_gap.pop_front();
                                            }
                                            deferred_pre_gap.push_back(DeferredOhfdScan {
                                                buf: snap,
                                                total_samples: total_ring_samples,
                                                dial_hz: snap_dial,
                                                window_end: last_sample_time,
                                                center_hz: cur_center,
                                            });
                                        } else {
                                            scan_buf_and_emit(
                                                snap,
                                                total_ring_samples,
                                                snap_dial,
                                                last_sample_time,
                                                cur_center,
                                                save_captures,
                                                &mut last_scan,
                                                &mut dedup,
                                            );
                                        }
                                    }
                                    last_scanned_ring_samples = total_ring_samples;
                                }
                                if missing_800 >= RING_CAP_SAMPLES {
                                    ring.clear();
                                    total_ring_samples =
                                        total_ring_samples.saturating_add(missing_800 as u64);
                                    last_scanned_ring_samples = total_ring_samples;
                                } else if missing_800 > 0 {
                                    let was_all_scanned =
                                        total_ring_samples == last_scanned_ring_samples;
                                    let zeros = vec![Complex64::new(0.0, 0.0); missing_800];
                                    push_ring(&mut ring, &mut total_ring_samples, &zeros);
                                    if was_all_scanned {
                                        last_scanned_ring_samples = total_ring_samples;
                                    }
                                }
                                decim.reset(cur_center);
                                if gap_sec >= OHFD_WF_QUIET_MAX_AGE.as_secs_f64() {
                                    shared_bg.lock().unwrap().wf_ema = None;
                                }
                            }
                        }
                        last_sample_time = blk_time;
                        last_rx_mono = Some(blk_mono);
                        audio_accum.extend_from_slice(&blk);
                    }
                    // Feed stateful streaming decimator in ~1 s chunks (persistent NCO + FIR delay lines).
                    if audio_accum.len() >= 48_000 {
                        let chunk: Vec<f64> = audio_accum.drain(..48_000).collect();
                        let bb = decim.push_chunk(&chunk);
                        push_ring(&mut ring, &mut total_ring_samples, &bb);
                        // Emit a fine 0.78 Hz/bin zoomed waterfall row (1 s/row) for the Deep-SNR tab
                        // and update the smoothed spectrum used by quiet-slice auto `tone0` selection.
                        let bins_u8 = compute_ohfd_waterfall_row(&ring);
                        if bins_u8.len() == OHFD_WF_OUT_BINS {
                            let mut st = shared_bg.lock().unwrap();
                            let now_wf = Instant::now();
                            match st.wf_ema {
                                Some((ref mut ema, ref mut ts)) => {
                                    for (e, &b) in ema.iter_mut().zip(bins_u8.iter()) {
                                        *e = OHFD_WF_EMA_ALPHA * (b as f32)
                                            + (1.0 - OHFD_WF_EMA_ALPHA) * *e;
                                    }
                                    *ts = now_wf;
                                }
                                None => {
                                    let mut arr = [0.0_f32; OHFD_WF_OUT_BINS];
                                    for (e, &b) in arr.iter_mut().zip(bins_u8.iter()) {
                                        *e = b as f32;
                                    }
                                    st.wf_ema = Some((arr, now_wf));
                                }
                            }
                        }
                        event_sink(ServerEvent::OhfdWaterfallRow {
                            center_hz: cur_center as f32,
                            span_hz: 200.0,
                            row_sec: 1.0,
                            bins_u8,
                        });
                    }

                    let mut paused_now = pause_fn.as_ref().is_some_and(|f| f());
                    while !paused_now
                        && !closed_bg.load(Ordering::Relaxed)
                        && !deferred_pre_gap.is_empty()
                    {
                        if let Some(d) = deferred_pre_gap.pop_front() {
                            scan_buf_and_emit(
                                d.buf,
                                d.total_samples,
                                d.dial_hz,
                                d.window_end,
                                d.center_hz,
                                save_captures,
                                &mut last_scan,
                                &mut dedup,
                            );
                        }
                        paused_now = pause_fn.as_ref().is_some_and(|f| f());
                    }

                    let cooldown = ohfd_scan_cooldown_sec(scan_interval, last_scan_ms);
                    if ring.len() < min_samples
                        || total_ring_samples <= last_scanned_ring_samples
                        || last_scan.elapsed().as_secs_f64() < cooldown
                        || paused_now
                    {
                        continue;
                    }

                    scan_buf_and_emit(
                        ring.iter().copied().collect(),
                        total_ring_samples,
                        effective_dial,
                        last_sample_time,
                        cur_center,
                        save_captures,
                        &mut last_scan,
                        &mut dedup,
                    );
                    last_scanned_ring_samples = total_ring_samples;
                }
            })?;

        Ok(Self {
            shared,
            tx_audio,
            dial_freq_fn: dial_freq_tap,
            enabled_flag,
            closed,
            rx_count,
            tx_count,
            next_tx_id: AtomicU64::new(1),
            tx_running: Arc::new(AtomicBool::new(false)),
            active_tx_abort: Mutex::new(None),
            event_sink: event_sink_service,
            rx_drops,
            log_dir,
            worker: Mutex::new(Some(worker)),
            tx_thread: Mutex::new(None),
        })
    }

    /// Non-blocking audio tap called from the real-time soundcard callback.
    /// Returns immediately without allocating when OHFD RX is disabled or closed.
    #[inline]
    pub fn push_audio(&self, samples: &[f64], is_tx: bool) {
        self.push_audio_stamped(samples, is_tx, SystemTime::now(), Instant::now());
    }

    #[inline]
    fn push_audio_stamped(
        &self,
        samples: &[f64],
        is_tx: bool,
        when_sys: SystemTime,
        when_mono: Instant,
    ) {
        if is_tx
            || self.closed.load(Ordering::Relaxed)
            || !self.enabled_flag.load(Ordering::Relaxed)
        {
            return;
        }
        let dial_now = (self.dial_freq_fn)();
        if self
            .tx_audio
            .try_send((samples.to_vec(), dial_now, when_sys, when_mono))
            .is_err()
        {
            self.rx_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn set_config(&self, enabled: Option<bool>, center_hz: Option<f32>, save_captures: Option<bool>) {
        let mut st = self.shared.lock().unwrap();
        if let Some(e) = enabled {
            if !e && st.enabled {
                st.ring_snapshot.clear();
                st.wf_ema = None;
            }
            st.enabled = e;
            self.enabled_flag.store(e, Ordering::Relaxed);
        }
        if let Some(hz) = center_hz {
            if hz.is_finite() {
                let clamped = (hz as f64).clamp(400.0, 3_200.0);
                if (clamped - st.center_hz).abs() > 0.5 {
                    st.ring_snapshot.clear();
                    st.wf_ema = None;
                }
                st.center_hz = clamped;
            }
        }
        if let Some(sc) = save_captures {
            st.save_captures = sc;
        }
        st.last_error = None;
    }

    pub fn set_pause_scans_fn(
        &self,
        f: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) {
        self.shared.lock().unwrap().pause_scans_fn = f;
    }

    pub fn next_tx_seq(&self) -> u8 {
        let mut st = self.shared.lock().unwrap();
        let s = st.tx_seq;
        st.tx_seq = (st.tx_seq + 1) & 0x07;
        s
    }

    pub fn next_tx_id(&self) -> u64 {
        self.next_tx_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn emit_event(&self, evt: ServerEvent) {
        (self.event_sink)(evt);
    }

    pub fn record_tx(&self) {
        self.tx_count.fetch_add(1, Ordering::Relaxed);
        self.shared.lock().unwrap().last_error = None;
    }

    pub fn record_error(&self, err: String) {
        self.shared.lock().unwrap().last_error = Some(err);
    }

    pub fn set_tx_thread(&self, handle: JoinHandle<()>) {
        let prev = self.tx_thread.lock().unwrap().replace(handle);
        if let Some(h) = prev {
            if h.is_finished() {
                let _ = h.join();
            }
        }
    }

    /// Atomically claim the single OHFD TX slot and return its dedicated abort flag.
    /// Returns `None` if a transmission is already active.
    pub fn try_begin_tx(&self) -> Option<Arc<AtomicBool>> {
        let mut slot = self.active_tx_abort.lock().unwrap();
        if slot.is_some() {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        *slot = Some(Arc::clone(&flag));
        self.tx_running.store(true, Ordering::SeqCst);
        Some(flag)
    }

    /// Release the OHFD TX slot when the TX thread completes (or if spawning fails).
    pub fn finish_tx(&self) {
        let mut slot = self.active_tx_abort.lock().unwrap();
        *slot = None;
        self.tx_running.store(false, Ordering::SeqCst);
    }

    /// Mark that the operator explicitly requested an abort of the currently active OHFD TX.
    /// Returns `false` if no OHFD transmission is active.
    pub fn request_tx_abort(&self) -> bool {
        let slot = self.active_tx_abort.lock().unwrap();
        if let Some(ref flag) = *slot {
            flag.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    pub fn is_tx_running(&self) -> bool {
        self.tx_running.load(Ordering::SeqCst)
            || self
                .tx_thread
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|h| !h.is_finished())
    }

    pub fn status(&self) -> OhfdStatusSnapshot {
        let st = self.shared.lock().unwrap();
        OhfdStatusSnapshot {
            enabled: st.enabled,
            center_hz: st.center_hz as f32,
            rx_count: self.rx_count.load(Ordering::Relaxed),
            tx_count: self.tx_count.load(Ordering::Relaxed),
            tx_active: self.is_tx_running(),
            last_scan_ms: st.last_scan_ms,
            last_error: st.last_error.clone(),
            log_path: st.last_log_path.clone(),
        }
    }

    /// Dump the latest rolling `800 Hz` complex baseband window as `.cf32` + `.json` metadata
    /// inside `<log_dir>/ohfd_debug/` for diagnostic ZIP inspection.
    pub fn dump_capture(&self) -> Result<PathBuf, String> {
        let (buf, center_hz, dial_hz, last_scan_ms) = {
            let st = self.shared.lock().unwrap();
            (st.ring_snapshot.clone(), st.center_hz, st.last_dial_hz, st.last_scan_ms)
        };
        if buf.is_empty() {
            return Err("no OHFD RX audio buffered yet".to_owned());
        }
        let meta = json!({
            "ts_utc": utc_rfc3339_ms(),
            "fs_hz": OHFD_BASEBAND_FS_HZ,
            "samples": buf.len(),
            "duration_sec": (buf.len() as f64) / OHFD_BASEBAND_FS_HZ,
            "center_hz": center_hz,
            "dial_freq_hz": dial_hz,
            "last_scan_ms": last_scan_ms,
            "rx_drops": self.rx_drops.load(Ordering::Relaxed),
            "rx_count": self.rx_count.load(Ordering::Relaxed),
            "tx_count": self.tx_count.load(Ordering::Relaxed),
        });
        write_ohfd_capture(&self.log_dir, &buf, meta)
    }

    /// Encode an `OHFD` frame into its 172 MFSK symbols and resolve `(tone0_hz, duration_sec)`,
    /// using this service's recent smoothed OHFD waterfall spectrum to steer auto `tone0` into
    /// the quietest open slice when `offset_hz` is `None`.
    pub fn prepare_tx_symbols_for_service(
        &self,
        frame: &OhfdFrame,
        tier: OhfdTier,
        offset_hz: Option<f32>,
    ) -> Result<([u8; ohf_phy::deep_snr::OHFD_TOTAL_SYMBOLS], f64, f64), String> {
        let (center_hz, fresh_wf) = {
            let st = self.shared.lock().unwrap();
            let wf = st
                .wf_ema
                .as_ref()
                .filter(|(_, ts)| ts.elapsed() <= OHFD_WF_QUIET_MAX_AGE)
                .map(|(arr, _)| *arr);
            (st.center_hz, wf)
        };
        let resolved_off = match offset_hz {
            Some(o) => Some(o),
            None => {
                let nanos = now_utc_parts().7 as u64;
                let u = ((nanos.wrapping_mul(6364136223846793005)) >> 33) as f64
                    / ((1u64 << 31) as f64);
                Some(pick_quiet_offset_hz(fresh_wf.as_ref(), tier.bandwidth_hz(), u) as f32)
            }
        };
        Self::prepare_tx_symbols(frame, tier, center_hz, resolved_off)
    }

    /// Encode an `OHFD` frame into its 172 MFSK symbols and resolve `(tone0_hz, duration_sec)`.
    ///
    /// Fast (`< 1 ms`) so the API server can validate frames and run regulatory/LBT checks
    /// synchronously before synthesizing the multi-million-sample `OHFD120` audio waveform on the
    /// background TX thread.
    pub fn prepare_tx_symbols(
        frame: &OhfdFrame,
        tier: OhfdTier,
        center_hz: f64,
        offset_hz: Option<f32>,
    ) -> Result<([u8; ohf_phy::deep_snr::OHFD_TOTAL_SYMBOLS], f64, f64), String> {
        let syms = encode_ohfd_symbols(frame, tier).map_err(|e| e.to_string())?;
        let bw = tier.bandwidth_hz();
        let off = match offset_hz {
            Some(o) => (o as f64).clamp(-90.0, 90.0 - bw),
            None => {
                // Deterministic-free pseudo-random spread inside [-80, +80 - bw]
                let nanos = now_utc_parts().7 as u64;
                let u = ((nanos.wrapping_mul(6364136223846793005)) >> 33) as f64 / ((1u64 << 31) as f64);
                -80.0 + u * (160.0 - bw).max(10.0)
            }
        };
        let tone0_hz = (center_hz + off).clamp(300.0, 3_400.0 - bw);
        Ok((syms, tone0_hz, tier.frame_duration_sec()))
    }

    /// Synthesize 48 kHz real USB audio from pre-encoded OHFD symbols and apply optional
    /// OHFD-only TX backoff attenuation (`0.0..=30.0 dB`).
    pub fn synthesize_tx_audio(
        syms: &[u8; ohf_phy::deep_snr::OHFD_TOTAL_SYMBOLS],
        tier: OhfdTier,
        tone0_hz: f64,
        tx_backoff_db: f64,
    ) -> Vec<f64> {
        let mut audio = modulate_ohfd_audio(syms, tier, tone0_hz, None);
        let backoff = if tx_backoff_db.is_finite() {
            tx_backoff_db.clamp(0.0, ohf_proto::OHFD_MAX_TX_BACKOFF_DB as f64)
        } else {
            0.0
        };
        if backoff > 0.0 {
            let scale = 10.0_f64.powf(-backoff / 20.0);
            for s in &mut audio {
                *s *= scale;
            }
        }
        audio
    }

    /// Encode an `OHFD` frame into 48 kHz real USB audio with optional offset inside `±80 Hz`
    /// and optional OHFD-only TX audio backoff in dB (`0.0..=30.0`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn build_tx_audio(
        frame: &OhfdFrame,
        tier: OhfdTier,
        center_hz: f64,
        offset_hz: Option<f32>,
        tx_backoff_db: f64,
    ) -> Result<(Vec<f64>, f64, f64), String> {
        let (syms, tone0_hz, dur_sec) =
            Self::prepare_tx_symbols(frame, tier, center_hz, offset_hz)?;
        let audio = Self::synthesize_tx_audio(&syms, tier, tone0_hz, tx_backoff_db);
        Ok((audio, tone0_hz, dur_sec))
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.enabled_flag.store(false, Ordering::SeqCst);
        if let Some(h) = self.worker.lock().unwrap().take() {
            let _ = h.join();
        }
        if let Some(h) = self.tx_thread.lock().unwrap().take() {
            let _ = h.join();
        }
    }
}

impl Drop for OhfdService {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(clippy::too_many_arguments)]
fn append_ohfd_decode_jsonl(
    log_dir: &Path,
    reporter_callsign: &str,
    reporter_grid: &str,
    ts_utc: &str,
    rf_freq_hz: Option<f64>,
    carrier_hz: f64,
    res: &OhfdDecodeResult,
    schema: u8,
    payload_json: &Value,
    raw_hex: &str,
    decoder_stage: &str,
) -> Option<PathBuf> {
    fs::create_dir_all(log_dir).ok()?;
    let day = utc_day_string();
    let path = log_dir.join(format!("ohfd_decodes_{day}.jsonl"));
    let row = json!({
        "ts_utc": ts_utc,
        "reporter_callsign": reporter_callsign,
        "reporter_grid": reporter_grid,
        "mode": res.tier.mode_name(),
        "rf_freq_hz": rf_freq_hz,
        "carrier_hz": carrier_hz,
        "snr_2500_db": res.snr_2500_db,
        "drift_hz_per_min": res.drift_hz_per_min,
        "start_sec": res.start_sec,
        "decoder_stage": decoder_stage,
        "src": res.frame.callsign,
        "ssid": res.frame.ssid,
        "full_callsign": res.frame.full_callsign(),
        "grid": res.frame.grid,
        "power_dbm": res.frame.power_dbm,
        "seq": res.frame.seq,
        "schema": schema,
        "payload": payload_json,
        "raw_hex": raw_hex,
    });
    let mut line = serde_json::to_string(&row).ok()?;
    line.push('\n');
    let mut f = OpenOptions::new().create(true).append(true).open(&path).ok()?;
    f.write_all(line.as_bytes()).ok()?;
    let _ = f.flush();
    Some(path)
}

fn prune_old_captures(dbg_dir: &Path) {
    let Ok(rd) = fs::read_dir(dbg_dir) else {
        return;
    };
    let mut cf32s: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) == Some("cf32") {
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            cf32s.push((mtime, p));
        }
    }
    cf32s.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, old_p) in cf32s.into_iter().skip(MAX_DEBUG_CAPTURES) {
        let _ = fs::remove_file(&old_p);
        let meta_p = old_p.with_extension("json");
        let _ = fs::remove_file(meta_p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::deep_snr::decode_ohfd_audio;

    #[test]
    fn ohfd_payload_json_roundtrip_all_schemas() {
        let cases = vec![
            OhfdPayload::Beacon {
                caps: 0xA5,
                tag: "POTA".to_owned(),
            },
            OhfdPayload::Balloon {
                gps_time: OhfdBalloonGpsTime::LiveEvenSec(46),
                grid8_suffix: Some(42),
                altitude_m: Some(12_340),
                temp_c: Some(-36),
                voltage_mv: Some(3_900),
                speed_kt: Some(24),
            },
            OhfdPayload::Weather {
                voltage_dv: Some(128),
                temp_tenths_c: Some(185),
                pressure_hpa: Some(1_052),
                humidity_pct: Some(64),
                wind_kt: Some(12),
                alarm_flags: 3,
            },
            OhfdPayload::AprsTelemetry {
                ch: [10, 20, 30, 40],
                digital_bits: 0b10_1101,
            },
            OhfdPayload::ShortText {
                category: 1,
                text: "HI".to_owned(),
            },
            OhfdPayload::SelfSpot {
                freq_idx: ohfd_freq_hz_to_idx(14_062_300),
                mode: OhfdSpotMode::Cw,
                activity: OhfdActivityRef::PotaUs(3186),
            },
            OhfdPayload::PrecisionPos {
                lat_sub7: 77,
                lon_sub7: 88,
                course_deg: Some(264),
                speed_kt: Some(18),
                voltage_dv: Some(125),
                temp_c: Some(12),
                check_in_status: 2,
            },
            OhfdPayload::Control(OhfdControlPayload::PageAck {
                target_call: "NT7S".to_owned(),
                reason: 4,
            }),
            OhfdPayload::Control(OhfdControlPayload::EmcommSitrep {
                severity: 2,
                needs_mask: 5,
                headcount_bucket: 3,
                battery_dv: Some(120),
                net_freq_idx: ohfd_freq_hz_to_idx(146_520_000),
                net_mode: 0,
            }),
            OhfdPayload::Control(OhfdControlPayload::ExtendedCall {
                call_suffix: "/P".to_owned(),
                caps: 7,
                aux11: 0x523,
            }),
            OhfdPayload::Control(OhfdControlPayload::Raw {
                bits35: 0x5_1234_5678,
            }),
        ];
        for p in cases {
            let (schema, val) = ohfd_payload_to_json(&p);
            let decoded = ohfd_payload_from_json(schema, &val).expect("roundtrip");
            assert_eq!(decoded, p, "schema {schema} mismatch");
        }
        assert!(ohfd_payload_from_json(9, &json!({})).is_err());
        assert!(ohfd_payload_from_json(7, &json!({"bits35_hex": "0x0X123"})).is_err());
    }

    /// Deep-SNR review: OHFD_TX must reject out-of-range or mistyped payload fields instead of
    /// silently transmitting clamped / defaulted telemetry.
    #[test]
    fn ohfd_payload_from_json_rejects_out_of_range_and_mistyped_fields() {
        for (schema, bad) in [
            (1u8, json!({"altitude_m": 45_000})),
            (1, json!({"temp_c": -100})),
            (1, json!({"gps_live": "yes"})),
            (1, json!({"gps_live": true})),
            (1, json!({"gps_live": false, "gps_even_sec": 12})),
            (1, json!({"gps_stale": true, "gps_even_sec": 12})),
            (1, json!({"gps_even_sec": 47})),
            (1, json!({"gps_even_sec": 60})),
            (2, json!({"pressure_hpa": 925})),
            (2, json!({"voltage_v": 30.0})),
            (2, json!({"temp_c": 95.5})),
            (2, json!({"alarm_flags": 32})),
            (0, json!({"caps": "7"})),
            (0, json!({"caps": 256})),
            (0, json!({"tag": 5})),
            (3, json!({"ch": [1, 2, 3, 4, 5]})),
            (3, json!({"ch": [300]})),
            (4, json!({"category": 9})),
            (5, json!({"freq_hz": 100_000_000})),
            (5, json!({"mode": "BOGUS"})),
            (6, json!({"voltage_v": 20.0})),
            (6, json!({"course_deg": 400})),
            (6, json!({"check_in_status": 9})),
            (7, json!({"bits35_hex": "0xFFFFFFFFFF"})),
            (7, json!({"bits35": 1u64 << 36})),
            (7, json!({"kind": "page_ack", "target_call": "TOOLONG7"})),
        ] {
            assert!(
                ohfd_payload_from_json(schema, &bad).is_err(),
                "schema {schema} must reject {bad}"
            );
        }
        // Missing / null fields still take their documented defaults.
        assert_eq!(
            ohfd_payload_from_json(0, &json!({"kind": "beacon", "caps": null})).unwrap(),
            OhfdPayload::Beacon { caps: 0, tag: String::new() }
        );
        assert_eq!(
            ohfd_payload_from_json(1, &json!({"altitude_m": 42_640})).unwrap(),
            OhfdPayload::Balloon {
                gps_time: OhfdBalloonGpsTime::NoFix,
                grid8_suffix: None,
                altitude_m: Some(42_640),
                temp_c: None,
                voltage_mv: None,
                speed_kt: None,
            }
        );
    }

    /// Deep-SNR review: the same frame re-decoded on the next 15 s rescan with its carrier
    /// estimate straddling the old 2 Hz bucket edge (2600.9 -> 2601.1 Hz) must be reported once,
    /// AND the same physical burst sitting in the ring buffer after a long TX/pause (>180 s
    /// wall-clock) must never be re-reported while those samples remain in the ring.
    #[test]
    fn dedup_suppresses_rescan_jitter_across_bucket_edges_but_keeps_distinct_frames() {
        let mut d = OhfdDedup::default();
        let t0 = Instant::now();
        let abs0 = (102.1 * OHFD_BASEBAND_FS_HZ).round() as u64; // 81_680
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2600.9, t0, 0, abs0));
        assert!(!d.is_new(
            "NT7S",
            3,
            OhfdTier::Ohfd30,
            2601.1,
            t0 + Duration::from_secs(15),
            12_000,
            abs0 + 80
        ));
        assert!(!d.is_new(
            "NT7S",
            3,
            OhfdTier::Ohfd30,
            2598.5,
            t0 + Duration::from_secs(30),
            24_000,
            abs0.saturating_sub(80)
        ));
        // Different seq, tier, call, or a clearly different carrier are separate frames.
        assert!(d.is_new("NT7S", 4, OhfdTier::Ohfd30, 2600.9, t0, 0, abs0));
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd60, 2600.9, t0, 0, abs0));
        assert!(d.is_new("W1AW", 3, OhfdTier::Ohfd30, 2600.9, t0, 0, abs0));
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2640.0, t0, 0, abs0));

        // Exact reproduction of the AD0RS 20:03Z/20:06Z double decode: 193 s wall-clock elapsed
        // (> DEDUP_TTL_SEC = 180 s), but only 83 s (66_400 samples) entered the ring, so the same
        // physical burst is still at abs0 (start_sec = 19.1 s). Must STILL be suppressed!
        let after_tx = t0 + Duration::from_secs(193);
        let win_after_tx = (83.0 * OHFD_BASEBAND_FS_HZ).round() as u64;
        assert!(
            !d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2600.9, after_tx, win_after_tx, abs0),
            "same physical burst still inside ring buffer must be suppressed even after wall-clock TTL"
        );

        // Once those samples have physically aged out of the ring AND wall-clock > TTL, a new
        // transmission reusing the same seq and carrier counts as new.
        let later = t0 + Duration::from_secs_f64(DEDUP_TTL_SEC + 15.0);
        let new_win_start = abs0 + DEDUP_SAMPLE_TOL_SAMPLES + 10_000;
        let new_abs = new_win_start + 80_000;
        assert!(d.is_new("NT7S", 3, OhfdTier::Ohfd30, 2600.9, later, new_win_start, new_abs));
    }

    /// Deep-SNR review: `--ohfd-save-captures` / `save_captures` must actually write rolling
    /// captures of each scanned window into `<log_dir>/ohfd_debug/`.
    #[test]
    fn save_captures_writes_rolling_scan_windows() {
        let dir = std::env::temp_dir().join(format!("ohfd_save_cap_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let svc = OhfdService::start(
            true,
            2600.0,
            true,
            &dir,
            "N0UNIT".into(),
            String::new(),
            Arc::new(|| None),
            Arc::new(|_ev| {}),
            None,
        )
        .expect("start");
        svc.shared.lock().unwrap().scan_interval_sec = 0.0;

        // ~32 s of low-level noise-like audio: just over one OHFD30 frame, enough for a scan.
        let mut x: u32 = 12_345;
        let block: Vec<f64> = (0..4_800)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((x >> 16) as f64 / 32_768.0 - 1.0) * 0.01
            })
            .collect();
        for _ in 0..330 {
            svc.push_audio(&block, false);
            thread::sleep(Duration::from_millis(2));
        }

        let dbg = dir.join("ohfd_debug");
        let t0 = Instant::now();
        let found = loop {
            let n = fs::read_dir(&dbg)
                .map(|rd| {
                    rd.flatten()
                        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("cf32"))
                        .count()
                })
                .unwrap_or(0);
            if n > 0 || t0.elapsed() > Duration::from_secs(90) {
                break n;
            }
            thread::sleep(Duration::from_millis(100));
        };
        svc.close();
        let _ = fs::remove_dir_all(&dir);
        assert!(found > 0, "save_captures produced no capture in ohfd_debug/");
    }

    /// PR #87 review: SondeHub needs the frame's own start time (shared by all receivers), not
    /// the moment this station's scan decoded it.
    #[test]
    fn frame_start_utc_backs_off_from_window_end_and_rounds_to_second() {
        // 2026-12-18T20:00:00Z = 1_797_624_000 s since the epoch.
        let end = UNIX_EPOCH + Duration::from_secs(1_797_624_000);
        // 130 s window, frame found 40.6 s in -> started 89.4 s before the window end.
        assert_eq!(
            frame_start_utc(end, 130.0, 40.6).as_deref(),
            Some("2026-12-18T19:58:31Z")
        );
        assert_eq!(frame_start_utc(end, 30.0, 30.0).as_deref(), Some("2026-12-18T20:00:00Z"));
        assert!(frame_start_utc(end, 30.0, 31.0).is_none(), "start after window end");
        assert!(frame_start_utc(end, f64::NAN, 1.0).is_none());
    }

    #[test]
    fn ohfd_tier_parser_accepts_aliases_and_rejects_bad() {
        assert_eq!(parse_ohfd_tier("OHFD30").unwrap(), OhfdTier::Ohfd30);
        assert_eq!(parse_ohfd_tier("d60").unwrap(), OhfdTier::Ohfd60);
        assert_eq!(parse_ohfd_tier("120").unwrap(), OhfdTier::Ohfd120);
        assert!(parse_ohfd_tier("OHFD99").is_err());
    }

    #[test]
    fn ohfd_waterfall_fft_places_tone_at_expected_bin() {
        let mut ring = VecDeque::with_capacity(1024);
        let f_hz = 25.0_f64;
        for n in 0..1024 {
            let ph = 2.0 * std::f64::consts::PI * f_hz * (n as f64) / OHFD_BASEBAND_FS_HZ;
            ring.push_back(Complex64::new(ph.cos() * 0.5, ph.sin() * 0.5));
        }
        let bins = compute_ohfd_waterfall_row(&ring);
        assert_eq!(bins.len(), 256);
        let (peak_idx, _) = bins
            .iter()
            .enumerate()
            .max_by_key(|(_, &v)| v)
            .expect("non-empty bins");
        // 128 = 0 Hz, +25 Hz / (800/1024 Hz/bin) = +32 bins -> bin 160
        assert!(
            (peak_idx as isize - 160).abs() <= 1,
            "expected peak near bin 160 (+25 Hz), got {peak_idx}"
        );
    }

    #[test]
    fn ohfd_jsonl_writer_and_tx_rx_loopback() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 7,
            grid: Some("CN85KB".to_owned()),
            power_dbm: Some(20),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 0x05,
                tag: "TEST".to_owned(),
            },
        };
        let (audio, tone0_hz, _dur) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(-10.0), 0.0).unwrap();
        // Add 0.5 s lead-in and 1.0 s tail silence so the frame sits cleanly inside the window.
        let mut full = Vec::with_capacity(24_000 + audio.len() + 48_000);
        full.resize(24_000, 0.0_f64);
        full.extend_from_slice(&audio);
        full.resize(full.len() + 48_000, 0.0_f64);
        let hits = decode_ohfd_audio(&full, 2600.0, &OhfdRxConfig::default());
        let found = hits
            .iter()
            .find(|h| h.frame.callsign == "NT7S" && h.frame.ssid == 7)
            .expect("expected loopback decode");
        assert_eq!(found.frame.grid.as_deref(), Some("CN85kb"));
        assert_eq!(found.frame.power_dbm, Some(20));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_jsonl_test_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let (schema, pjson) = ohfd_payload_to_json(&found.frame.payload);
        let raw = pack_ohfd_frame(&found.frame).unwrap();
        let raw_hex = hex_encode(&raw);
        let stage = stage_label(found.decoder_stage);
        let path = append_ohfd_decode_jsonl(
            &tmp,
            "K7ABC",
            "CN85",
            "2026-12-18T18:00:00Z",
            Some(7_074_000.0),
            tone0_hz,
            found,
            schema,
            &pjson,
            &raw_hex,
            &stage,
        )
        .expect("jsonl path");
        let text = fs::read_to_string(&path).expect("read jsonl");
        let row: Value = serde_json::from_str(text.trim()).expect("valid json line");
        assert_eq!(row["full_callsign"], "NT7S-7");
        assert_eq!(row["mode"], "OHFD30");
        assert_eq!(row["raw_hex"], raw_hex);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn ohfd_scan_cooldown_adapts_for_slow_scans_without_slowing_fast_hosts() {
        // Test override stays immediate.
        assert_eq!(ohfd_scan_cooldown_sec(0.0, Some(8_000.0)), 0.0);
        // Fast host (3 s scan, Vega 10) keeps default 15 s interval.
        assert_eq!(ohfd_scan_cooldown_sec(15.0, None), 15.0);
        assert_eq!(ohfd_scan_cooldown_sec(15.0, Some(3_000.0)), 15.0);
        // Slow host (7.9 s scan, Skylake HD 530) backs off to 2.5x (~19.75 s).
        let cd = ohfd_scan_cooldown_sec(15.0, Some(7_900.0));
        assert!((cd - 19.75).abs() < 1e-6, "got {cd}");
        // Very slow scan caps at 60 s.
        assert_eq!(ohfd_scan_cooldown_sec(15.0, Some(40_000.0)), 60.0);
    }

    #[test]
    fn build_tx_audio_scales_amplitude_by_tx_backoff_db() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85KB".to_owned()),
            power_dbm: Some(37),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "QRP".to_owned(),
            },
        };
        let (a0, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 0.0).unwrap();
        let (a6, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 6.0).unwrap();
        let (a20, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 20.0).unwrap();

        let peak = |xs: &[f64]| xs.iter().fold(0.0_f64, |m, &x| m.max(x.abs()));
        let p0 = peak(&a0);
        let p6 = peak(&a6);
        let p20 = peak(&a20);
        assert!((p0 - 1.0).abs() < 1e-3, "expected ~1.0 at 0 dB, got {p0}");
        let exp6 = 10.0_f64.powf(-6.0 / 20.0);
        assert!(
            (p6 / p0 - exp6).abs() < 1e-4,
            "expected ratio {exp6:.5} at -6 dB, got {:.5}",
            p6 / p0
        );
        assert!(
            (p20 / p0 - 0.1).abs() < 1e-4,
            "expected ratio 0.1 at -20 dB, got {:.5}",
            p20 / p0
        );
    }

    #[test]
    fn qsy_flushes_old_band_ohfd_ring_with_old_freq_and_never_mistags_new_band() {
        let dial_bits = Arc::new(AtomicU64::new(14_145_000.0_f64.to_bits()));
        let dial_cb_bits = Arc::clone(&dial_bits);
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let tmp = std::env::temp_dir().join(format!(
            "ohfd_qsy_flush_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "K7ABC".to_owned(),
            "CN85".to_owned(),
            Arc::new(move || Some(f64::from_bits(dial_cb_bits.load(Ordering::SeqCst)))),
            Arc::new(move |ev| {
                events_cb.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        // Set huge periodic scan interval so ONLY the pre-QSY flush-scan can decode this burst!
        svc.shared.lock().unwrap().scan_interval_sec = 3600.0;

        let frame = OhfdFrame {
            callsign: "AA7US".to_owned(),
            ssid: 0,
            grid: Some("CN87".to_owned()),
            power_dbm: Some(30),
            seq: 3,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "HOP".to_owned(),
            },
        };
        let (tx_audio, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(10.0), 0.0)
                .expect("build OHFD30 audio");
        // Pad with 2 s pre + 2 s post silence so the 27.5 s burst fills > 28.5 s ring.
        // Push in 1 s chunks (32 chunks << RX_QUEUE_CAP=256) so try_send never drops samples.
        let mut buf = vec![0.0_f64; 48_000 * 2];
        buf.extend_from_slice(&tx_audio);
        buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));
        for chunk in buf.chunks(48_000) {
            svc.push_audio(chunk, false);
        }
        // Wait until the worker has ingested all 31+ seconds of 20m audio into the ring.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            if wf_rows >= 31 {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // Trigger CAT QSY to 40m and push 3 s of 40m silence (1 s chunks).
        dial_bits.store(7_088_000.0_f64.to_bits(), Ordering::SeqCst);
        for _ in 0..3 {
            svc.push_audio(&vec![0.0_f64; 48_000], false);
        }
        let deadline2 = Instant::now() + Duration::from_secs(10);
        let mut rx_evts = Vec::new();
        while Instant::now() < deadline2 {
            rx_evts = events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ServerEvent::OhfdRx { full_callsign, rf_freq_hz, .. } => {
                        Some((full_callsign.clone(), *rf_freq_hz))
                    }
                    _ => None,
                })
                .collect();
            if !rx_evts.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        drop(svc);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(rx_evts.len(), 1, "pre-QSY flush must decode AA7US exactly once, got {rx_evts:?}");
        assert_eq!(rx_evts[0].0, "AA7US");
        let rf = rx_evts[0].1.expect("rf_freq_hz must be tagged");
        assert!(
            (rf - 14_147_610.0).abs() < 500.0,
            "pre-QSY flush must tag decode on OLD 20m band (~14.1476 MHz), NEVER new 40m band (got {rf:.1} Hz)"
        );
    }

    #[test]
    fn sub_threshold_dial_steps_and_brief_cat_none_blip_do_not_flush_ring() {
        let dial_state: Arc<Mutex<Option<f64>>> = Arc::new(Mutex::new(Some(14_145_000.0)));
        let dial_cb = Arc::clone(&dial_state);
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let tmp = std::env::temp_dir().join(format!(
            "ohfd_blip_drift_{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "K7ABC".to_owned(),
            "CN85".to_owned(),
            Arc::new(move || *dial_cb.lock().unwrap()),
            Arc::new(move |ev| {
                events_cb.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        svc.shared.lock().unwrap().scan_interval_sec = 0.0;

        let frame = OhfdFrame {
            callsign: "W7TEST".to_owned(),
            ssid: 0,
            grid: Some("CN85".to_owned()),
            power_dbm: Some(30),
            seq: 5,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: "DRIFT".to_owned(),
            },
        };
        let (tx_audio, _, _) =
            OhfdService::build_tx_audio(&frame, OhfdTier::Ohfd30, 2600.0, Some(0.0), 0.0)
                .expect("build OHFD30 audio");
        let mut buf = vec![0.0_f64; 48_000 * 2];
        buf.extend_from_slice(&tx_audio);
        buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));

        // Walk 40 Hz sub-threshold steps totaling +160 Hz (> 100 Hz cumulative) and inject a brief
        // 2 s `None` CAT blip mid-burst: neither should flush the ring or discard audio.
        for (sec_idx, chunk) in buf.chunks(48_000).enumerate() {
            match sec_idx {
                5 => *dial_state.lock().unwrap() = Some(14_145_040.0),
                10 => *dial_state.lock().unwrap() = Some(14_145_080.0),
                14 | 15 => *dial_state.lock().unwrap() = None, // 2 s transient CAT blip
                16 => *dial_state.lock().unwrap() = Some(14_145_120.0),
                20 => *dial_state.lock().unwrap() = Some(14_145_160.0),
                _ => {}
            }
            svc.push_audio(chunk, false);
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut rx_evts = Vec::new();
        while Instant::now() < deadline {
            rx_evts = events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ServerEvent::OhfdRx {
                        full_callsign,
                        rf_freq_hz,
                        ..
                    } => Some((full_callsign.clone(), *rf_freq_hz)),
                    _ => None,
                })
                .collect();
            if !rx_evts.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        drop(svc);
        let _ = fs::remove_dir_all(&tmp);
        assert_eq!(
            rx_evts.len(),
            1,
            "sub-threshold 40 Hz steps and 2 s CAT None blip must NOT flush/lose the OHFD30 burst (got {rx_evts:?})"
        );
        assert_eq!(rx_evts[0].0, "W7TEST");
    }

    #[test]
    fn pick_quiet_offset_avoids_occupied_slice_and_spreads_on_flat_floor() {
        // 1. Flat noise floor -> spreads across the full [-80, +80 - bw] span
        let flat = [40.0_f32; OHFD_WF_OUT_BINS];
        let bw30 = OhfdTier::Ohfd30.bandwidth_hz(); // 50 Hz -> valid [-80, +30]
        let lo = pick_quiet_offset_hz(Some(&flat), bw30, 0.0);
        let hi = pick_quiet_offset_hz(Some(&flat), bw30, 0.99);
        assert!(lo <= -75.0, "expected low end near -80 Hz, got {lo}");
        assert!(hi >= 25.0, "expected high end near +30 Hz, got {hi}");

        // 2. Strong OHFD beacon occupying [-80, +5] Hz -> OHFD30 must pick cleanly in quiet upper slice
        let mut occupied = [40.0_f32; OHFD_WF_OUT_BINS];
        for (i, v) in occupied.iter_mut().enumerate() {
            let hz = -100.0 + (i as f64) * (200.0 / (OHFD_WF_OUT_BINS as f64));
            if (-80.0..=5.0).contains(&hz) {
                *v = 180.0;
            }
        }
        for u in [0.0, 0.25, 0.5, 0.75, 0.99] {
            let off = pick_quiet_offset_hz(Some(&occupied), bw30, u);
            assert!(
                (8.0..=30.0).contains(&off),
                "OHFD30 must avoid occupied [-80, +5] Hz region (got {off} Hz for u={u})"
            );
        }

        // 3. Even when entire sub-band is busy (left louder than right), still returns valid offset
        //    in the quieter right half rather than locking out.
        let mut crowded = [120.0_f32; OHFD_WF_OUT_BINS];
        for (i, v) in crowded.iter_mut().enumerate() {
            let hz = -100.0 + (i as f64) * (200.0 / (OHFD_WF_OUT_BINS as f64));
            if hz < 0.0 {
                *v = 200.0;
            }
        }
        let bw120 = OhfdTier::Ohfd120.bandwidth_hz(); // 12.5 Hz
        for u in [0.0, 0.5, 0.99] {
            let off = pick_quiet_offset_hz(Some(&crowded), bw120, u);
            assert!(
                (0.0..=(80.0 - bw120)).contains(&off),
                "crowded band must still pick quieter right half (got {off} Hz)"
            );
        }

        // 4. Non-even max_off endpoints (+55.0 for OHFD60, +67.5 for OHFD120) must be included
        //    as candidates when only the very top edge of [-80, +80 - bw] is quiet.
        let bw60 = OhfdTier::Ohfd60.bandwidth_hz(); // 25 Hz -> max_off = +55.0
        let mut top_only_60 = [40.0_f32; OHFD_WF_OUT_BINS];
        for (i, v) in top_only_60.iter_mut().enumerate() {
            let hz = -100.0 + (i as f64) * (200.0 / (OHFD_WF_OUT_BINS as f64));
            if hz <= 50.5 {
                *v = 200.0;
            }
        }
        let off60 = pick_quiet_offset_hz(Some(&top_only_60), bw60, 0.5);
        assert!(
            (off60 - 55.0).abs() < 1e-6,
            "OHFD60 must include exact max_off +55.0 Hz when lower offsets overlap QRM (got {off60})"
        );

        let mut top_only_120 = [40.0_f32; OHFD_WF_OUT_BINS];
        for (i, v) in top_only_120.iter_mut().enumerate() {
            let hz = -100.0 + (i as f64) * (200.0 / (OHFD_WF_OUT_BINS as f64));
            if hz <= 63.0 {
                *v = 200.0;
            }
        }
        let off120 = pick_quiet_offset_hz(Some(&top_only_120), bw120, 0.5);
        assert!(
            (off120 - 67.5).abs() < 1e-6,
            "OHFD120 must include exact max_off +67.5 Hz when lower offsets overlap QRM (got {off120})"
        );
    }

    #[test]
    fn pota_self_spot_schema5_and_schema0_payloads_parse_cleanly() {
        let p_us = json!({"kind": "self_spot", "freq_hz": 14_146_200u64, "mode": "OHF500", "activity": "US-1234"});
        assert!(ohfd_payload_from_json(5, &p_us).is_ok());

        let p_ca = json!({"kind": "self_spot", "freq_hz": 14_146_200u64, "mode": "OHF500", "activity": "CA-0123"});
        assert!(ohfd_payload_from_json(5, &p_ca).is_ok());

        let p_slot = json!({"kind": "self_spot", "freq_hz": 7_089_200u64, "mode": "OHF500", "activity": "OHF500-S2"});
        assert!(ohfd_payload_from_json(5, &p_slot).is_ok());

        let p_bcn = json!({"kind": "beacon", "caps": 2u8, "tag": "US123"});
        assert!(ohfd_payload_from_json(0, &p_bcn).is_ok());

        // Regression proof for P1 #1: JSON float freq_hz must be rejected by ohfd_payload_from_json.
        let p_float = json!({"kind": "self_spot", "freq_hz": 14_146_200.0, "mode": "OHF500", "activity": "US-1234"});
        assert!(ohfd_payload_from_json(5, &p_float).is_err());
    }

    /// Regression test for the AD0RS 20:03Z/20:06Z double decode:
    /// An `OHFD120` TX (~110.6 s gap in RX audio) followed by post-TX RX audio must advance the
    /// 130 s baseband ring by the elapsed gap (evicting old pre-TX audio on real time) and must
    /// also preserve unscanned pre-TX bursts via a pre-gap flush scan with accurate `frame_start_utc`.
    #[test]
    fn tx_gap_advances_ring_buffer_and_rescues_unscanned_pre_tx_burst_once() {
        let frame = OhfdFrame {
            callsign: "AD0RS".into(),
            ssid: 0,
            grid: Some("DM79lr".into()),
            power_dbm: Some(3),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: String::new(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let tx_audio = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, 2571.875, Some(48_000.0));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_tx_gap_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink = Arc::clone(&events);
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "NT7S".into(),
            "CN85kb".into(),
            Arc::new(|| Some(14_085_000.0)),
            Arc::new(move |ev| {
                ev_sink.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        // Disable periodic scans initially so the pre-TX burst is unscanned when the 110.6 s TX
        // gap hits — proving the pre-gap prescan rescues it once and gap zeros then evict it.
        svc.shared.lock().unwrap().scan_interval_sec = 999.0;

        let base_sys = UNIX_EPOCH + Duration::from_secs(1_798_747_400);
        let base_mono = Instant::now();
        let mut buf = vec![0.0_f64; 48_000 * 2];
        buf.extend_from_slice(&tx_audio);
        buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));
        let mut end_samples: usize = 0;
        for chunk in buf.chunks(48_000) {
            end_samples += chunk.len();
            let dt = Duration::from_secs_f64((end_samples as f64) / 48_000.0);
            svc.push_audio_stamped(chunk, false, base_sys + dt, base_mono + dt);
        }

        // Wait until all pre-TX chunks are ingested.
        let pre_secs = end_samples / 48_000;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            if wf_rows >= pre_secs {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Now simulate a 110.6 s OHFD120 TX gap followed by 35 s of post-TX RX silence with
        // periodic rescans active (keep scan_interval reasonable so debug builds don't thrash).
        let post_start_sec = ((end_samples as f64) / 48_000.0) + 110.6;
        let silence_1s = vec![0.0_f64; 48_000];
        for i in 1..=35u64 {
            if i == 35 {
                // Force a final post-TX scan on the last chunk so we prove post-TX scans ran.
                svc.shared.lock().unwrap().scan_interval_sec = 0.0;
            }
            let dt = Duration::from_secs_f64(post_start_sec + (i as f64));
            svc.push_audio_stamped(&silence_1s, false, base_sys + dt, base_mono + dt);
            thread::sleep(Duration::from_millis(2));
        }

        let deadline2 = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline2 {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            let scanned = svc.shared.lock().unwrap().last_scan_ms.is_some();
            if wf_rows >= pre_secs + 35 && scanned {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        // Give any final scan a moment to finish cleanly before shutting down.
        thread::sleep(Duration::from_millis(200));
        assert!(
            svc.shared.lock().unwrap().last_scan_ms.is_some(),
            "expected at least one OHFD scan to complete"
        );
        svc.close();
        let _ = fs::remove_dir_all(&tmp);

        let rx_evts: Vec<(String, Option<String>)> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ServerEvent::OhfdRx {
                    full_callsign,
                    frame_start_utc,
                    ..
                } => Some((full_callsign.clone(), frame_start_utc.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            rx_evts.len(),
            1,
            "AD0RS must decode exactly once across a 110.6 s TX gap (no ghost duplicate), got {rx_evts:?}"
        );
        assert_eq!(rx_evts[0].0, "AD0RS");
        // Verify pre-TX frame_start_utc was anchored to pre-TX time (20:03:22Z), not shifted by 110.6 s!
        assert!(
            rx_evts[0]
                .1
                .as_deref()
                .is_some_and(|ts| ts.starts_with("2026-12-31T20:03:2")),
            "expected pre-TX frame_start_utc ~20:03:22Z, got {:?}",
            rx_evts[0].1
        );
    }

    /// Subagent review Medium #1 regression: toggling OHFD OFF then back ON after a >= 15 s
    /// disable must clear the worker's ring on timeout so stale pre-disable audio is never
    /// prescanned when OHFD is re-enabled.
    #[test]
    fn disable_then_reenable_clears_stale_ring_without_prescanning_old_audio() {
        let frame = OhfdFrame {
            callsign: "W1TEST".into(),
            ssid: 0,
            grid: Some("FN31pr".into()),
            power_dbm: Some(20),
            seq: 2,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: String::new(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let tx_audio = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, 2600.0, Some(48_000.0));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_disable_reset_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink = Arc::clone(&events);
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "NT7S".into(),
            "CN85kb".into(),
            Arc::new(|| Some(14_085_000.0)),
            Arc::new(move |ev| {
                ev_sink.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        svc.shared.lock().unwrap().scan_interval_sec = 999.0;

        let base_sys = UNIX_EPOCH + Duration::from_secs(1_798_748_000);
        let base_mono = Instant::now();
        let mut buf = vec![0.0_f64; 48_000 * 2];
        buf.extend_from_slice(&tx_audio);
        buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));
        let mut end_samples: usize = 0;
        for chunk in buf.chunks(48_000) {
            end_samples += chunk.len();
            let dt = Duration::from_secs_f64((end_samples as f64) / 48_000.0);
            svc.push_audio_stamped(chunk, false, base_sys + dt, base_mono + dt);
        }
        let pre_secs = end_samples / 48_000;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            if wf_rows >= pre_secs {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Disable OHFD and wait past one 250 ms worker recv_timeout so the worker clears its ring.
        svc.set_config(Some(false), None, None);
        thread::sleep(Duration::from_millis(450));

        // Re-enable OHFD after a simulated 40 s gap and push 2 s of silence.
        svc.set_config(Some(true), None, None);
        let post_start_sec = ((end_samples as f64) / 48_000.0) + 40.0;
        let silence_1s = vec![0.0_f64; 48_000];
        for i in 1..=2u64 {
            let dt = Duration::from_secs_f64(post_start_sec + (i as f64));
            svc.push_audio_stamped(&silence_1s, false, base_sys + dt, base_mono + dt);
        }
        thread::sleep(Duration::from_millis(400));
        svc.close();
        let _ = fs::remove_dir_all(&tmp);

        let rx_count = events
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, ServerEvent::OhfdRx { .. }))
            .count();
        assert_eq!(
            rx_count, 0,
            "disabling OHFD must clear the stale ring instead of prescanning old audio on re-enable"
        );
    }

    /// Grok PR #186 review regression: when `pause_scans_fn` is true during a long (110.6 s) TX
    /// gap (e.g. L2 QSO or recent RX shed), the pre-gap ring must be preserved in a bounded
    /// deferred slot rather than evicted by gap zeros, stay silent while paused, and decode once
    /// with its true pre-gap `frame_start_utc` as soon as scans unpause.
    #[test]
    fn paused_tx_gap_defers_prescan_and_rescues_burst_once_unpaused() {
        let frame = OhfdFrame {
            callsign: "AD0RS".into(),
            ssid: 0,
            grid: Some("DM79lr".into()),
            power_dbm: Some(3),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: String::new(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let tx_audio = modulate_ohfd_audio(&syms, OhfdTier::Ohfd30, 2571.875, Some(48_000.0));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_paused_tx_gap_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink = Arc::clone(&events);
        let paused = Arc::new(AtomicBool::new(true));
        let paused_cb = Arc::clone(&paused);
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "NT7S".into(),
            "CN85kb".into(),
            Arc::new(|| Some(14_085_000.0)),
            Arc::new(move |ev| {
                ev_sink.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        svc.set_pause_scans_fn(Some(Arc::new(move || paused_cb.load(Ordering::SeqCst))));
        svc.shared.lock().unwrap().scan_interval_sec = 0.0;

        let base_sys = UNIX_EPOCH + Duration::from_secs(1_798_747_400);
        let base_mono = Instant::now();
        let mut buf = vec![0.0_f64; 48_000 * 2];
        buf.extend_from_slice(&tx_audio);
        buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));
        let mut end_samples: usize = 0;
        for chunk in buf.chunks(48_000) {
            end_samples += chunk.len();
            let dt = Duration::from_secs_f64((end_samples as f64) / 48_000.0);
            svc.push_audio_stamped(chunk, false, base_sys + dt, base_mono + dt);
        }

        // Wait for pre-TX audio to be ingested while paused.
        let pre_secs = end_samples / 48_000;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            if wf_rows >= pre_secs {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        // Simulate 110.6 s gap + 5 s of post-gap audio while STILL paused.
        let post_start_sec = ((end_samples as f64) / 48_000.0) + 110.6;
        let silence_1s = vec![0.0_f64; 48_000];
        for i in 1..=5u64 {
            let dt = Duration::from_secs_f64(post_start_sec + (i as f64));
            svc.push_audio_stamped(&silence_1s, false, base_sys + dt, base_mono + dt);
        }
        let deadline2 = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline2 {
            let wf_rows = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                .count();
            if wf_rows >= pre_secs + 5 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        // Must have decoded nothing while scans are paused.
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdRx { .. }))
                .count(),
            0,
            "no OHFD scans may run while pause_scans_fn is true"
        );

        // Now unpause scans (even with no further audio arriving: worker timeout drains it!).
        paused.store(false, Ordering::SeqCst);
        let deadline3 = Instant::now() + Duration::from_secs(15);
        let mut rx_evts = Vec::new();
        while Instant::now() < deadline3 {
            rx_evts = events
                .lock()
                .unwrap()
                .iter()
                .filter_map(|e| match e {
                    ServerEvent::OhfdRx {
                        full_callsign,
                        frame_start_utc,
                        ..
                    } => Some((full_callsign.clone(), frame_start_utc.clone())),
                    _ => None,
                })
                .collect();
            if !rx_evts.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        thread::sleep(Duration::from_millis(200));
        svc.close();
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(
            rx_evts.len(),
            1,
            "unpausing after a paused 110.6 s gap must rescue AD0RS exactly once, got {rx_evts:?}"
        );
        assert_eq!(rx_evts[0].0, "AD0RS");
        assert!(
            rx_evts[0]
                .1
                .as_deref()
                .is_some_and(|ts| ts.starts_with("2026-12-31T20:03:2")),
            "expected pre-TX frame_start_utc ~20:03:22Z, got {:?}",
            rx_evts[0].1
        );
    }

    #[test]
    fn multiple_paused_rx_gaps_preserve_earlier_burst_until_unpause() {
        // Regression for multiple RX gaps occurring while OHFD scans are paused (e.g. an L2 QSO):
        // AD0RS -> 110.6 s paused gap -> W1AW -> 20 s paused gap -> unpause.
        // Neither burst may decode while paused, and after unpause BOTH AD0RS and W1AW must
        // decode exactly once with their true pre-gap `frame_start_utc` timestamps.
        let frame_ad0rs = OhfdFrame {
            callsign: "AD0RS".into(),
            ssid: 0,
            grid: Some("DM79lr".into()),
            power_dbm: Some(3),
            seq: 1,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: String::new(),
            },
        };
        let frame_w1aw = OhfdFrame {
            callsign: "W1AW".into(),
            ssid: 0,
            grid: Some("FN31pr".into()),
            power_dbm: Some(37),
            seq: 2,
            payload: OhfdPayload::Beacon {
                caps: 0,
                tag: String::new(),
            },
        };
        let syms_ad0rs = encode_ohfd_symbols(&frame_ad0rs, OhfdTier::Ohfd30).expect("encode AD0RS");
        let audio_ad0rs =
            modulate_ohfd_audio(&syms_ad0rs, OhfdTier::Ohfd30, 2571.875, Some(48_000.0));
        let syms_w1aw = encode_ohfd_symbols(&frame_w1aw, OhfdTier::Ohfd30).expect("encode W1AW");
        let audio_w1aw =
            modulate_ohfd_audio(&syms_w1aw, OhfdTier::Ohfd30, 2621.875, Some(48_000.0));

        let tmp = std::env::temp_dir().join(format!(
            "ohfd_multi_paused_gap_test_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let events: Arc<Mutex<Vec<ServerEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_sink = Arc::clone(&events);
        let paused = Arc::new(AtomicBool::new(true));
        let paused_cb = Arc::clone(&paused);
        let svc = OhfdService::start(
            true,
            2600.0,
            false,
            &tmp,
            "NT7S".into(),
            "CN85kb".into(),
            Arc::new(|| Some(14_085_000.0)),
            Arc::new(move |ev| {
                ev_sink.lock().unwrap().push(ev);
            }),
            None,
        )
        .expect("start OhfdService");
        svc.set_pause_scans_fn(Some(Arc::new(move || paused_cb.load(Ordering::SeqCst))));
        svc.shared.lock().unwrap().scan_interval_sec = 0.0;

        let base_sys = UNIX_EPOCH + Duration::from_secs(1_798_747_400);
        let base_mono = Instant::now();
        let mut cursor_sec: f64 = 0.0;
        let mut expected_wf_rows: usize = 0;

        let push_burst = |audio: &[f64], cursor: &mut f64, wf_target: &mut usize| {
            let mut buf = vec![0.0_f64; 48_000 * 2];
            buf.extend_from_slice(audio);
            buf.extend(std::iter::repeat_n(0.0_f64, 48_000 * 2));
            let mut local_samples = 0usize;
            for chunk in buf.chunks(48_000) {
                local_samples += chunk.len();
                let t = *cursor + (local_samples as f64) / 48_000.0;
                let dt = Duration::from_secs_f64(t);
                svc.push_audio_stamped(chunk, false, base_sys + dt, base_mono + dt);
            }
            *cursor += (local_samples as f64) / 48_000.0;
            *wf_target += local_samples / 48_000;
        };

        let wait_wf = |target: usize| {
            let dl = Instant::now() + Duration::from_secs(10);
            while Instant::now() < dl {
                let n = events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| matches!(e, ServerEvent::OhfdWaterfallRow { .. }))
                    .count();
                if n >= target {
                    return;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!("timed out waiting for {target} waterfall rows");
        };

        // 1) Feed AD0RS while paused, then advance across a 110.6 s gap.
        push_burst(&audio_ad0rs, &mut cursor_sec, &mut expected_wf_rows);
        wait_wf(expected_wf_rows);
        cursor_sec += 110.6;

        // 2) Feed W1AW while STILL paused, then advance across a 20 s gap + 5 s silence.
        push_burst(&audio_w1aw, &mut cursor_sec, &mut expected_wf_rows);
        wait_wf(expected_wf_rows);
        cursor_sec += 20.0;
        let silence_1s = vec![0.0_f64; 48_000];
        for i in 1..=5u64 {
            let dt = Duration::from_secs_f64(cursor_sec + (i as f64));
            svc.push_audio_stamped(&silence_1s, false, base_sys + dt, base_mono + dt);
        }
        expected_wf_rows += 5;
        wait_wf(expected_wf_rows);

        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdRx { .. }))
                .count(),
            0,
            "no OHFD scans may run while pause_scans_fn is true"
        );

        // 3) Unpause: both deferred pre-gap snapshots must drain FIFO and decode AD0RS + W1AW once.
        paused.store(false, Ordering::SeqCst);
        let dl = Instant::now() + Duration::from_secs(20);
        while Instant::now() < dl {
            let rx_count = events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e, ServerEvent::OhfdRx { .. }))
                .count();
            if rx_count >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
        thread::sleep(Duration::from_millis(300));
        let rx_evts: Vec<(String, Option<String>)> = events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ServerEvent::OhfdRx {
                    full_callsign,
                    frame_start_utc,
                    ..
                } => Some((full_callsign.clone(), frame_start_utc.clone())),
                _ => None,
            })
            .collect();
        svc.close();
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(
            rx_evts.len(),
            2,
            "unpausing after two paused gaps must rescue both AD0RS and W1AW once each, got {rx_evts:?}"
        );
        assert_eq!(rx_evts[0].0, "AD0RS");
        assert!(
            rx_evts[0]
                .1
                .as_deref()
                .is_some_and(|ts| ts.starts_with("2026-12-31T20:03:2")),
            "expected AD0RS frame_start_utc ~20:03:22Z, got {:?}",
            rx_evts[0].1
        );
        assert_eq!(rx_evts[1].0, "W1AW");
        assert!(
            rx_evts[1]
                .1
                .as_deref()
                .is_some_and(|ts| ts.starts_with("2026-12-31T20:05:4")),
            "expected W1AW frame_start_utc ~20:05:45Z, got {:?}",
            rx_evts[1].1
        );
    }
}
