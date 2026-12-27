//! Audio input decoding, WAV parsing, RTP L16 packet parsing, and exact-phase
//! polyphase Kaiser-windowed sinc resampling into `ohf-phy`'s `800 Hz` OHFD complex baseband.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use num_complex::Complex64;
use ohf_phy::{OhfdStreamingDecimator, OHFD_BASEBAND_FS_HZ};

pub const TARGET_AUDIO_FS: u32 = 48_000;
pub const MIN_REAL_FS: u32 = 8_000;
pub const MAX_REAL_FS: u32 = 384_000;

/// RFC 2361 / Microsoft KSDATAFORMAT_SUBTYPE_PCM GUID.
const KSDATAFORMAT_SUBTYPE_PCM: [u8; 16] = [
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
    0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];
/// Microsoft KSDATAFORMAT_SUBTYPE_IEEE_FLOAT GUID.
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
    0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

/// Supported raw input sample encodings for `stdin` and UDP streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    S16Le,
    S16Be,
    F32Le,
    Cf32,
}

impl SampleFormat {
    pub fn bytes_per_frame(self) -> usize {
        match self {
            Self::S16Le | Self::S16Be => 2,
            Self::F32Le => 4,
            Self::Cf32 => 8,
        }
    }
}

/// Zeroth-order modified Bessel function of the first kind `I_0(x)` (for Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half_x = 0.5 * x;
    for k in 1..=24 {
        let f = half_x / (k as f64);
        term *= f * f;
        sum += term;
        if term < 1e-15 * sum {
            break;
        }
    }
    sum
}

/// Exact integer-rational polyphase Kaiser-windowed sinc resampler (`fs_in` -> `fs_out`).
/// Uses 256 precomputed polyphase banks (zero per-sample trig, ~-68 dB stopband attenuation,
/// zero cumulative phase drift over 24/7 continuous operation).
pub struct SincResampler {
    fs_in: u64,
    fs_out: u64,
    half_taps: usize,
    taps_per_phase: usize,
    /// Flat polyphase table: `N_PHASES * taps_per_phase`.
    table: Vec<f64>,
    hist: Vec<f64>,
    /// Current fractional sample position inside `hist` = `hist_idx + phase_num / fs_out`.
    hist_idx: usize,
    phase_num: u64,
}

impl SincResampler {
    const N_PHASES: usize = 256;
    const KAISER_BETA: f64 = 6.5;

    pub fn new(fs_in: u32, fs_out: u32) -> Self {
        let ratio = (fs_out as f64) / (fs_in as f64);
        // Scale half-taps when downsampling high-rate inputs (e.g. 192/384 kHz -> 48 kHz)
        // so the anti-aliasing transition band stays sharp.
        let half_taps = if ratio < 1.0 {
            ((16.0 / ratio).ceil() as usize).clamp(16, 128)
        } else {
            16usize
        };
        let cutoff = if ratio < 1.0 { 0.90 * ratio } else { 0.92 };
        let taps_per_phase = 2 * half_taps + 2; // covers k in -ht..=(ht + 1)
        let ht_i = half_taps as isize;
        let ht_f = half_taps as f64;
        let inv_i0_beta = 1.0 / bessel_i0(Self::KAISER_BETA);
        let pi = std::f64::consts::PI;

        let mut table = vec![0.0f64; Self::N_PHASES * taps_per_phase];
        for p in 0..Self::N_PHASES {
            let frac = (p as f64) / (Self::N_PHASES as f64);
            let row = &mut table[p * taps_per_phase..(p + 1) * taps_per_phase];
            let mut wsum = 0.0;
            for (idx, k) in (-ht_i..=(ht_i + 1)).enumerate() {
                let x = (k as f64) - frac;
                if x.abs() >= ht_f {
                    row[idx] = 0.0;
                    continue;
                }
                let sinc = if x.abs() < 1e-12 {
                    cutoff
                } else {
                    (pi * cutoff * x).sin() / (pi * x)
                };
                let r = x / ht_f;
                let win = bessel_i0(Self::KAISER_BETA * (1.0 - r * r).max(0.0).sqrt()) * inv_i0_beta;
                let c = sinc * win;
                row[idx] = c;
                wsum += c;
            }
            if wsum.abs() > 1e-12 {
                for v in row.iter_mut() {
                    *v /= wsum;
                }
            }
        }

        let mut hist = Vec::with_capacity(half_taps * 4 + 4096);
        hist.resize(half_taps, 0.0);
        Self {
            fs_in: fs_in as u64,
            fs_out: fs_out as u64,
            half_taps,
            taps_per_phase,
            table,
            hist,
            hist_idx: half_taps,
            phase_num: 0,
        }
    }

    pub fn process(&mut self, input: &[f64]) -> Vec<f64> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.fs_in == self.fs_out {
            return input.to_vec();
        }
        self.hist.extend_from_slice(input);
        let out_est = ((input.len() as u64) * self.fs_out / self.fs_in) as usize + 8;
        let mut out = Vec::with_capacity(out_est);

        while self.hist_idx + self.half_taps + 1 < self.hist.len() {
            let phase_idx = (((self.phase_num as u128) * (Self::N_PHASES as u128))
                / (self.fs_out as u128)) as usize;
            let row = &self.table
                [phase_idx * self.taps_per_phase..(phase_idx + 1) * self.taps_per_phase];
            let base = self.hist_idx - self.half_taps;
            let slice = &self.hist[base..base + self.taps_per_phase];
            let mut acc = 0.0;
            for (&h, &c) in slice.iter().zip(row.iter()) {
                acc += h * c;
            }
            out.push(acc);

            let next_num = self.phase_num + self.fs_in;
            self.hist_idx += (next_num / self.fs_out) as usize;
            self.phase_num = next_num % self.fs_out;
        }

        if self.hist_idx > self.half_taps + 256 {
            let drop_n = self.hist_idx - self.half_taps;
            self.hist.drain(0..drop_n);
            self.hist_idx -= drop_n;
        }
        out
    }

    /// Flush trailing samples by appending `half_taps + 2` zeros (for offline WAV / EOF).
    pub fn flush(&mut self) -> Vec<f64> {
        if self.fs_in == self.fs_out {
            return Vec::new();
        }
        let pad = vec![0.0; self.half_taps + 2];
        self.process(&pad)
    }

    /// Reset resampler history and rational phase state (e.g. after a large stream discontinuity).
    pub fn reset(&mut self) {
        self.hist.clear();
        self.hist.resize(self.half_taps, 0.0);
        self.hist_idx = self.half_taps;
        self.phase_num = 0;
    }
}

/// Converts arbitrary-rate real USB audio into `800 Hz` complex baseband samples ready for
/// `ohf_phy::decode_ohfd_baseband`.
pub struct BasebandFrontend {
    center_hz: f64,
    resampler: Option<SincResampler>,
    decimator: OhfdStreamingDecimator,
}

impl BasebandFrontend {
    pub fn new(fs_in: u32, center_hz: f64) -> Self {
        let resampler = if fs_in == TARGET_AUDIO_FS {
            None
        } else {
            Some(SincResampler::new(fs_in, TARGET_AUDIO_FS))
        };
        Self {
            center_hz,
            resampler,
            decimator: OhfdStreamingDecimator::new(center_hz),
        }
    }

    pub fn push_real(&mut self, samples: &[f64]) -> Vec<Complex64> {
        if let Some(ref mut r) = self.resampler {
            let audio_48k = r.process(samples);
            self.decimator.push_chunk(&audio_48k)
        } else {
            self.decimator.push_chunk(samples)
        }
    }

    /// Push `n_samples` of silence (`0.0`) at the input rate to preserve exact sample timing and
    /// local-oscillator phase across a bounded packet gap without silently splicing audio.
    pub fn push_silence(&mut self, n_samples: usize) -> Vec<Complex64> {
        if n_samples == 0 {
            return Vec::new();
        }
        const CHUNK: usize = 4096;
        let zeros = [0.0f64; CHUNK];
        let mut out = Vec::new();
        let mut rem = n_samples;
        while rem > 0 {
            let take = rem.min(CHUNK);
            out.extend(self.push_real(&zeros[..take]));
            rem -= take;
        }
        out
    }

    /// Reset resampler and decimator state after an unrecoverable discontinuity or SSRC switch.
    pub fn reset(&mut self) {
        if let Some(ref mut r) = self.resampler {
            r.reset();
        }
        self.decimator.reset(self.center_hz);
    }

    /// Flush filter group delay at end-of-file so a burst ending near EOF decodes completely.
    pub fn flush(&mut self) -> Vec<Complex64> {
        let mut out = Vec::new();
        if let Some(ref mut r) = self.resampler {
            let tail = r.flush();
            if !tail.is_empty() {
                out.extend(self.decimator.push_chunk(&tail));
            }
        }
        // 0.25 s zero tail covers the 513-tap 3.2 kHz brickwall group delay (~161 ms) plus margin.
        let zeros = vec![0.0; (TARGET_AUDIO_FS as usize) / 4];
        out.extend(self.decimator.push_chunk(&zeros));
        out
    }
}

/// Stateful byte-to-baseband accumulator that preserves partial-sample carry bytes across
/// arbitrary `stdin` read boundaries and odd-sized UDP / RTP packet boundaries.
pub struct SampleByteAccumulator {
    fmt: SampleFormat,
    frame_bytes: usize,
    carry: Vec<u8>,
    /// Leading bytes to discard from incoming raw UDP packets after an unaligned byte drop so
    /// sample boundaries stay aligned rather than byte-swapping all subsequent audio.
    skip_bytes: usize,
    fe: Option<BasebandFrontend>,
}

impl SampleByteAccumulator {
    pub fn new(rate: u32, center_hz: f64, fmt: SampleFormat) -> Self {
        let frame_bytes = fmt.bytes_per_frame();
        let fe = (fmt != SampleFormat::Cf32).then(|| BasebandFrontend::new(rate, center_hz));
        Self {
            fmt,
            frame_bytes,
            carry: Vec::with_capacity(frame_bytes * 2),
            skip_bytes: 0,
            fe,
        }
    }

    pub fn push_bytes(&mut self, mut bytes: &[u8]) -> Vec<Complex64> {
        if bytes.is_empty() {
            return Vec::new();
        }
        if self.skip_bytes > 0 {
            let drop_n = self.skip_bytes.min(bytes.len());
            bytes = &bytes[drop_n..];
            self.skip_bytes -= drop_n;
            if bytes.is_empty() {
                return Vec::new();
            }
        }
        self.carry.extend_from_slice(bytes);
        let usable = (self.carry.len() / self.frame_bytes) * self.frame_bytes;
        if usable == 0 {
            return Vec::new();
        }
        let bb = if let Some(ref mut f) = self.fe {
            let real = decode_real_bytes(&self.carry[..usable], self.fmt);
            f.push_real(&real)
        } else {
            decode_cf32_bytes(&self.carry[..usable])
        };
        self.carry.drain(0..usable);
        bb
    }

    /// Account for `dropped_bytes` lost from an unframed raw UDP byte stream (which may split
    /// multi-byte samples across packet boundaries). Clears partial `carry` bytes, schedules
    /// skipping the remaining trailing fragment of the split sample at the start of the next
    /// packet, and returns the exact number of missing whole samples to zero-fill.
    pub fn handle_raw_byte_drop(&mut self, dropped_bytes: u64) -> usize {
        let total_bytes = (self.carry.len() as u64)
            .saturating_add(dropped_bytes)
            .saturating_add(self.skip_bytes as u64);
        self.carry.clear();
        if total_bytes == 0 {
            self.skip_bytes = 0;
            return 0;
        }
        let fb = self.frame_bytes as u64;
        let rem = (total_bytes % fb) as usize;
        self.skip_bytes = (self.frame_bytes - rem) % self.frame_bytes;
        usize::try_from(total_bytes.div_ceil(fb)).unwrap_or(usize::MAX)
    }

    /// Clear any partial-sample carry bytes and inject `n_samples` of zero silence at the input
    /// sample rate so surrounding frames keep exact timing and carrier phase across a gap.
    /// Preserves `skip_bytes` scheduled by `handle_raw_byte_drop` for the next raw UDP packet.
    pub fn push_silence_samples(&mut self, n_samples: usize) -> Vec<Complex64> {
        self.carry.clear();
        if n_samples == 0 {
            return Vec::new();
        }
        if let Some(ref mut f) = self.fe {
            f.push_silence(n_samples)
        } else {
            vec![Complex64::new(0.0, 0.0); n_samples]
        }
    }

    /// Clear partial-sample carry bytes and reset the baseband frontend after a large discontinuity
    /// or RTP SSRC switch.
    pub fn reset(&mut self) {
        self.carry.clear();
        self.skip_bytes = 0;
        if let Some(ref mut f) = self.fe {
            f.reset();
        }
    }

    pub fn flush(&mut self) -> Vec<Complex64> {
        if let Some(ref mut f) = self.fe {
            f.flush()
        } else {
            Vec::new()
        }
    }
}

/// Returns `true` if `payload_type` can carry L16 mono PCM (`PT 11` per RFC 3551, or dynamic
/// `96..=127` as used by `ka9q-radio` `radiod`). Rejects known non-L16 static PTs (e.g. PCMU/PCMA).
pub fn is_l16_rtp_payload_type(pt: u8) -> bool {
    pt == 11 || (96..=127).contains(&pt)
}

/// Parse raw bytes in `s16le`, `s16be`, or `f32le` format into normalized `[-1.0, 1.0]` f64 samples.
pub fn decode_real_bytes(bytes: &[u8], fmt: SampleFormat) -> Vec<f64> {
    match fmt {
        SampleFormat::S16Le => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c) as f64 / 32_768.0)
            .collect(),
        SampleFormat::S16Be => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_be_bytes(*c) as f64 / 32_768.0)
            .collect(),
        SampleFormat::F32Le => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                let v = f32::from_le_bytes(*c) as f64;
                if v.is_finite() { v } else { 0.0 }
            })
            .collect(),
        SampleFormat::Cf32 => Vec::new(),
    }
}

/// Parse interleaved `f32le` complex IQ (`re, im`) bytes into `Complex64`.
pub fn decode_cf32_bytes(bytes: &[u8]) -> Vec<Complex64> {
    bytes
        .as_chunks::<8>()
        .0
        .iter()
        .map(|c| {
            let re = f32::from_le_bytes([c[0], c[1], c[2], c[3]]) as f64;
            let im = f32::from_le_bytes([c[4], c[5], c[6], c[7]]) as f64;
            Complex64::new(
                if re.is_finite() { re } else { 0.0 },
                if im.is_finite() { im } else { 0.0 },
            )
        })
        .collect()
}

/// Parsed RFC 3550 RTP packet slice.
#[derive(Debug, PartialEq, Eq)]
pub struct RtpPacket<'a> {
    pub payload_type: u8,
    pub sequence_number: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

/// Parse and strip an RFC 3550 RTP header (used by `ka9q-radio` `radiod` multicast PCM streams).
/// Returns `None` if the packet is malformed, truncated, or muxed RTCP (PT 72..=76 per RFC 5761).
pub fn parse_rtp_packet(pkt: &[u8]) -> Option<RtpPacket<'_>> {
    if pkt.len() < 12 {
        return None;
    }
    let v = (pkt[0] >> 6) & 0x03;
    if v != 2 {
        return None;
    }
    let payload_type = pkt[1] & 0x7F;
    // RFC 5761: payload types 72..=76 are muxed RTCP packets, never audio.
    if (72..=76).contains(&payload_type) {
        return None;
    }
    let has_padding = (pkt[0] & 0x20) != 0;
    let has_ext = (pkt[0] & 0x10) != 0;
    let cc = (pkt[0] & 0x0F) as usize;
    let sequence_number = u16::from_be_bytes([pkt[2], pkt[3]]);
    let timestamp = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
    let mut off = 12 + cc * 4;
    if off > pkt.len() {
        return None;
    }
    if has_ext {
        if off + 4 > pkt.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        off = off.checked_add(4)?.checked_add(ext_words.checked_mul(4)?)?;
        if off > pkt.len() {
            return None;
        }
    }
    let mut end = pkt.len();
    if has_padding {
        let pad = *pkt.last()? as usize;
        if pad == 0 || pad > end - off {
            return None;
        }
        end -= pad;
    }
    Some(RtpPacket {
        payload_type,
        sequence_number,
        timestamp,
        ssrc,
        payload: &pkt[off..end],
    })
}

/// Decoded mono WAV file.
pub struct WavAudio {
    pub sample_rate: u32,
    pub samples: Vec<f64>,
}

/// Read a standard RIFF/WAVE file (PCM 16-bit or IEEE float32; stereo/multi-channel mixed to mono).
pub fn read_wav_file(path: &Path) -> Result<WavAudio, String> {
    let mut f = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut raw = Vec::new();
    f.read_to_end(&mut raw)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    parse_wav_bytes(&raw)
}

pub fn parse_wav_bytes(raw: &[u8]) -> Result<WavAudio, String> {
    if raw.len() < 12 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".to_owned());
    }
    let mut pos = 12usize;
    let mut audio_format: Option<u16> = None;
    let mut channels: u16 = 0;
    let mut sample_rate: u32 = 0;
    let mut bits_per_sample: u16 = 0;
    let mut data_slice: Option<&[u8]> = None;

    while raw.len().saturating_sub(pos) >= 8 {
        let id = &raw[pos..pos + 4];
        let size = u32::from_le_bytes([raw[pos + 4], raw[pos + 5], raw[pos + 6], raw[pos + 7]])
            as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(size).min(raw.len());
        let body = &raw[body_start..body_end];

        if id == b"fmt " {
            if body.len() < 16 {
                return Err("truncated WAV fmt chunk".to_owned());
            }
            let fmt_tag = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]);
            sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
            // Support WAVE_FORMAT_EXTENSIBLE (0xFFFE) only when the full 16-byte SubFormat GUID matches.
            let resolved_fmt = if fmt_tag == 0xFFFE {
                if body.len() < 40 {
                    return Err("truncated WAVE_FORMAT_EXTENSIBLE fmt chunk".to_owned());
                }
                let guid = &body[24..40];
                if guid == KSDATAFORMAT_SUBTYPE_PCM {
                    1u16
                } else if guid == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                    3u16
                } else {
                    return Err("unsupported WAVE_FORMAT_EXTENSIBLE SubFormat GUID".to_owned());
                }
            } else {
                fmt_tag
            };
            audio_format = Some(resolved_fmt);
        } else if id == b"data" {
            data_slice = Some(body);
        }

        // RIFF chunks are word-aligned (padded to even size). Guard against 32-bit overflow.
        let Some(next_pos) = pos
            .checked_add(8)
            .and_then(|p| p.checked_add(size))
            .and_then(|p| p.checked_add(size & 1))
        else {
            break;
        };
        if next_pos <= pos {
            break;
        }
        pos = next_pos;
    }

    let fmt = audio_format.ok_or_else(|| "WAV missing fmt chunk".to_owned())?;
    let data = data_slice.ok_or_else(|| "WAV missing data chunk".to_owned())?;
    if channels == 0 || !(MIN_REAL_FS..=MAX_REAL_FS).contains(&sample_rate) {
        return Err(format!(
            "unsupported WAV channels={channels} rate={sample_rate} (supported rate {MIN_REAL_FS}..={MAX_REAL_FS} Hz)"
        ));
    }

    let ch = channels as usize;
    let samples = match (fmt, bits_per_sample) {
        (1, 16) => {
            let stride = 2 * ch;
            data.chunks_exact(stride)
                .map(|frame| {
                    let mut sum = 0.0;
                    for c in 0..ch {
                        let v = i16::from_le_bytes([frame[2 * c], frame[2 * c + 1]]) as f64;
                        sum += v / 32_768.0;
                    }
                    sum / (ch as f64)
                })
                .collect()
        }
        (3, 32) => {
            let stride = 4 * ch;
            data.chunks_exact(stride)
                .map(|frame| {
                    let mut sum = 0.0;
                    for c in 0..ch {
                        let v = f32::from_le_bytes([
                            frame[4 * c],
                            frame[4 * c + 1],
                            frame[4 * c + 2],
                            frame[4 * c + 3],
                        ]) as f64;
                        if v.is_finite() {
                            sum += v;
                        }
                    }
                    sum / (ch as f64)
                })
                .collect()
        }
        _ => {
            return Err(format!(
                "unsupported WAV format={fmt} bits_per_sample={bits_per_sample} (need PCM16 or IEEE f32)"
            ));
        }
    };

    Ok(WavAudio {
        sample_rate,
        samples,
    })
}

/// Write a standard mono 16-bit PCM WAV buffer (used by tests).
#[cfg(test)]
pub fn encode_wav_s16le(sample_rate: u32, samples: &[f64]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let clamped = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        out.extend_from_slice(&clamped.to_le_bytes());
    }
    out
}

/// Check that a requested `cf32` input rate is the OHFD 800 Hz complex baseband rate.
pub fn validate_cf32_rate(rate: u32) -> Result<(), String> {
    if rate != OHFD_BASEBAND_FS_HZ as u32 {
        return Err(format!(
            "--format cf32 expects 800 Hz complex baseband (--rate 800), got {rate}"
        ));
    }
    Ok(())
}

/// Validate real-audio input sample rate (`8000..=384000 Hz`).
pub fn validate_real_rate(rate: u32) -> Result<(), String> {
    if !(MIN_REAL_FS..=MAX_REAL_FS).contains(&rate) {
        return Err(format!(
            "invalid --rate {rate} Hz (supported real audio range: {MIN_REAL_FS}..={MAX_REAL_FS} Hz)"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::{
        decode_ohfd_baseband, encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig,
        OhfdPayload, OhfdRxConfig, OhfdTier,
    };

    #[test]
    fn parse_rtp_packet_handles_standard_csrc_extension_padding_and_rejects_rtcp() {
        let mut pkt = vec![
            0x80, 0x60, 0x00, 0x01, // V=2, PT=96, CC=0
            0, 0, 0, 10, // ts
            0x12, 0x34, 0x56, 0x78, // ssrc
            0xAA, 0xBB, 0xCC, 0xDD,
        ];
        let parsed = parse_rtp_packet(&pkt).expect("valid RTP");
        assert_eq!(parsed.payload_type, 96);
        assert_eq!(parsed.sequence_number, 1);
        assert_eq!(parsed.timestamp, 10);
        assert_eq!(parsed.ssrc, 0x1234_5678);
        assert_eq!(parsed.payload, &[0xAA, 0xBB, 0xCC, 0xDD]);

        // RTCP PT 72..=76 rejected
        pkt[1] = 0x80 | 72;
        assert_eq!(parse_rtp_packet(&pkt), None);

        // Version != 2 rejected
        pkt[0] = 0x40;
        pkt[1] = 96;
        assert_eq!(parse_rtp_packet(&pkt), None);

        // Extension + 1 CSRC + 2-byte padding
        let pkt2 = vec![
            0xB1, 0x0B, 0x00, 0x02, // V=2, P=1, X=1, CC=1, PT=11 (L16)
            0, 0, 0, 10,
            0, 0, 0, 42,
            0, 0, 0, 99, // CSRC[0]
            0xBE, 0xDE, 0x00, 0x01,
            1, 2, 3, 4,
            0xAA, 0xBB, 0x00, 0x02,
        ];
        let p2 = parse_rtp_packet(&pkt2).expect("valid ext+pad RTP");
        assert_eq!(p2.sequence_number, 2);
        assert_eq!(p2.timestamp, 10);
        assert_eq!(p2.ssrc, 42);
        assert_eq!(p2.payload, &[0xAA, 0xBB]);
    }

    #[test]
    fn parse_wav_handles_huge_chunk_size_without_overflow() {
        let mut bad = Vec::new();
        bad.extend_from_slice(b"RIFF");
        bad.extend_from_slice(&20u32.to_le_bytes());
        bad.extend_from_slice(b"WAVE");
        bad.extend_from_slice(b"JUNK");
        bad.extend_from_slice(&0xFFFF_FFFEu32.to_le_bytes());
        assert!(parse_wav_bytes(&bad).is_err());
    }

    #[test]
    fn sample_byte_accumulator_preserves_alignment_across_odd_961_byte_udp_packets() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 2,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(-10),
            seq: 4,
            payload: OhfdPayload::Beacon {
                caps: 0x01,
                tag: "UDP!".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");
        let fs = 12_000u32;
        let mod_cfg = OhfdModConfig {
            fs_hz: fs as f64,
            carrier_hz: 2_585.0,
            ..OhfdModConfig::default()
        };
        let mut audio = vec![0.0; (fs as usize) / 2];
        audio.extend(
            modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg)
                .into_iter()
                .map(|c| c.re),
        );
        audio.extend(vec![0.0; (fs as usize) / 2]);

        // Convert to raw s16be (as carried in RTP L16) and slice into odd 961-byte datagrams.
        let mut raw_be = Vec::with_capacity(audio.len() * 2);
        for &s in &audio {
            let v = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
            raw_be.extend_from_slice(&v.to_be_bytes());
        }

        let mut acc_ref = SampleByteAccumulator::new(fs, 2_600.0, SampleFormat::S16Be);
        let mut bb_ref = acc_ref.push_bytes(&raw_be);
        bb_ref.extend(acc_ref.flush());

        let mut acc = SampleByteAccumulator::new(fs, 2_600.0, SampleFormat::S16Be);
        let mut bb = Vec::new();
        for pkt in raw_be.chunks(961) {
            bb.extend(acc.push_bytes(pkt));
        }
        bb.extend(acc.flush());

        assert_eq!(bb, bb_ref, "961-byte odd UDP chunks must match contiguous stream bit-for-bit");

        let cfg = OhfdRxConfig {
            tiers: vec![OhfdTier::Ohfd30],
            ..OhfdRxConfig::default()
        };
        let decoded = decode_ohfd_baseband(&bb, &cfg);
        assert_eq!(decoded.len(), 1, "odd-sized 961B UDP chunks must decode cleanly");
        assert_eq!(decoded[0].frame.full_callsign(), "NT7S-2");
        // Without byte-carry across odd packets, SNR collapses from ~-1.6 dB to ~-17.5 dB.
        assert!(
            decoded[0].snr_2500_db > -5.0,
            "expected clean SNR > -5 dB, got {} dB",
            decoded[0].snr_2500_db
        );
    }

    #[test]
    fn handle_raw_byte_drop_preserves_sample_alignment_on_odd_packets() {
        // 800 Hz cf32 = 8 bytes/sample; send 3 samples (24 B) split into odd chunks of 5 B,
        // drop chunk #1 (5 B, spanning sample 0's tail + sample 1's head), and verify sample 2
        // still decodes identically without byte misalignment.
        let s0 = Complex64::new(1.0, -1.0);
        let s1 = Complex64::new(2.0, -2.0);
        let s2 = Complex64::new(3.5, -4.25);
        let mut raw = Vec::new();
        for s in [s0, s1, s2] {
            raw.extend_from_slice(&(s.re as f32).to_le_bytes());
            raw.extend_from_slice(&(s.im as f32).to_le_bytes());
        }

        let mut acc = SampleByteAccumulator::new(800, 2_600.0, SampleFormat::Cf32);
        // Push first 5 bytes (partial sample 0 held in carry)
        assert!(acc.push_bytes(&raw[0..5]).is_empty());
        // Drop next 5 bytes (raw[5..10]): total 10 bytes dropped/partial -> covers samples 0 & 1
        // (2 whole samples) and requires skipping 6 bytes (raw[10..16]) to reach sample 2 cleanly!
        let missing = acc.handle_raw_byte_drop(5);
        assert_eq!(missing, 2);
        let pad = acc.push_silence_samples(missing);
        assert_eq!(pad, vec![Complex64::new(0.0, 0.0); 2]);

        // Feed remaining raw[10..24] in 3-byte chunks; sample 2 must decode exact (3.5, -4.25).
        let mut out = Vec::new();
        for chunk in raw[10..24].chunks(3) {
            out.extend(acc.push_bytes(chunk));
        }
        assert_eq!(out, vec![s2]);

        // Also test a 1-byte drop on s16be (frame_bytes=2): must return 1 missing sample (not 0)
        // and skip 1 trailing byte so the subsequent sample isn't byte-swapped.
        let mut acc16 = SampleByteAccumulator::new(12_000, 2_600.0, SampleFormat::S16Be);
        assert_eq!(acc16.handle_raw_byte_drop(1), 1);
        assert_eq!(acc16.skip_bytes, 1);
    }

    #[test]
    fn is_l16_rtp_payload_type_accepts_static_l16_and_dynamic_only() {
        assert!(is_l16_rtp_payload_type(11));
        assert!(is_l16_rtp_payload_type(96));
        assert!(is_l16_rtp_payload_type(122));
        assert!(!is_l16_rtp_payload_type(0)); // PCMU
        assert!(!is_l16_rtp_payload_type(8)); // PCMA
        assert!(!is_l16_rtp_payload_type(10)); // L16 stereo
        assert!(!is_l16_rtp_payload_type(72)); // RTCP
    }

    #[test]
    fn wav_roundtrip_decodes_ohfd30_at_12khz_and_48khz() {
        let frame = OhfdFrame {
            callsign: "NT7S".to_owned(),
            ssid: 0,
            grid: Some("CN85kc".to_owned()),
            power_dbm: Some(10),
            seq: 2,
            payload: OhfdPayload::Beacon {
                caps: 0x01,
                tag: "TEST!".to_owned(),
            },
        };
        let syms = encode_ohfd_symbols(&frame, OhfdTier::Ohfd30).expect("encode");

        for &fs in &[48_000u32, 12_000u32] {
            let mut audio = vec![0.0; (fs as usize) / 2];
            let mod_cfg = OhfdModConfig {
                fs_hz: fs as f64,
                carrier_hz: 2_600.0,
                ..OhfdModConfig::default()
            };
            audio.extend(
                modulate_ohfd_complex(&syms, OhfdTier::Ohfd30, &mod_cfg)
                    .into_iter()
                    .map(|c| c.re),
            );
            audio.extend(vec![0.0; (fs as usize) / 2]);

            let wav_bytes = encode_wav_s16le(fs, &audio);
            let parsed = parse_wav_bytes(&wav_bytes).expect("parse wav");
            assert_eq!(parsed.sample_rate, fs);

            let mut fe = BasebandFrontend::new(parsed.sample_rate, 2_600.0);
            let mut bb = fe.push_real(&parsed.samples);
            bb.extend(fe.flush());

            let cfg = OhfdRxConfig {
                tiers: vec![OhfdTier::Ohfd30],
                ..OhfdRxConfig::default()
            };
            let decoded = decode_ohfd_baseband(&bb, &cfg);
            assert_eq!(decoded.len(), 1, "expected 1 OHFD30 decode at fs={fs}");
            assert_eq!(decoded[0].frame.callsign, "NT7S");
            assert_eq!(decoded[0].frame.grid.as_deref(), Some("CN85kc"));
            assert_eq!(decoded[0].frame.power_dbm, Some(10));
            assert_eq!(decoded[0].frame.seq, 2);
            assert_eq!(decoded[0].frame.payload, frame.payload);
        }
    }
}
