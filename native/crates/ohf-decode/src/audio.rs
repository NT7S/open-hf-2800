//! Audio input decoding, WAV parsing, RTP L16 header stripping, and exact-phase
//! windowed-sinc resampling into `ohf-phy`'s `800 Hz` OHFD complex baseband.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use num_complex::Complex64;
use ohf_phy::{OhfdStreamingDecimator, OHFD_BASEBAND_FS_HZ};

pub const TARGET_AUDIO_FS: u32 = 48_000;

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

/// Exact integer-rational windowed-sinc resampler (`fs_in` -> `fs_out`).
/// Zero cumulative phase drift over 24/7 continuous streaming operation.
pub struct SincResampler {
    fs_in: u64,
    fs_out: u64,
    half_taps: usize,
    cutoff: f64,
    hist: Vec<f64>,
    /// Current fractional sample position inside `hist` = `hist_idx + phase_num / fs_out`.
    hist_idx: usize,
    phase_num: u64,
}

impl SincResampler {
    pub fn new(fs_in: u32, fs_out: u32) -> Self {
        let half_taps = 16usize;
        let ratio = (fs_out as f64) / (fs_in as f64);
        // Anti-aliasing cutoff when downsampling; full passband when upsampling.
        let cutoff = if ratio < 1.0 { 0.90 * ratio } else { 0.92 };
        let mut hist = Vec::with_capacity(half_taps * 4 + 4096);
        hist.resize(half_taps, 0.0);
        Self {
            fs_in: fs_in as u64,
            fs_out: fs_out as u64,
            half_taps,
            cutoff,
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
        let ht = self.half_taps as isize;
        let out_est = ((input.len() as u64) * self.fs_out / self.fs_in) as usize + 8;
        let mut out = Vec::with_capacity(out_est);
        let pi = std::f64::consts::PI;
        let ht_f = self.half_taps as f64;

        // Require `hist_idx + half_taps + 1 < hist.len()` so taps `-ht..=(ht+1)` are in bounds.
        while self.hist_idx + self.half_taps + 1 < self.hist.len() {
            let frac = (self.phase_num as f64) / (self.fs_out as f64);
            let mut acc = 0.0;
            let mut wsum = 0.0;
            let center = self.hist_idx as isize;
            for k in -ht..=(ht + 1) {
                let x = (k as f64) - frac;
                if x.abs() >= ht_f {
                    continue;
                }
                let sinc = if x.abs() < 1e-12 {
                    self.cutoff
                } else {
                    let arg = pi * self.cutoff * x;
                    (arg.sin() / (pi * x)).clamp(-1.0, 1.0)
                };
                // Hann window over [-ht_f, +ht_f]
                let win = 0.5 * (1.0 + (pi * x / ht_f).cos());
                let coeff = sinc * win;
                acc += self.hist[(center + k) as usize] * coeff;
                wsum += coeff;
            }
            out.push(if wsum.abs() > 1e-12 { acc / wsum } else { 0.0 });

            let next_num = self.phase_num + self.fs_in;
            self.hist_idx += (next_num / self.fs_out) as usize;
            self.phase_num = next_num % self.fs_out;
        }

        // Discard consumed samples while preserving `half_taps` left-side context.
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
}

/// Converts arbitrary-rate real USB audio (or direct 800 Hz `cf32` complex IQ) into
/// `800 Hz` complex baseband samples ready for `ohf_phy::decode_ohfd_baseband`.
pub struct BasebandFrontend {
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

    /// Flush filter group delay at end-of-file so a burst ending near EOF decodes completely.
    pub fn flush(&mut self) -> Vec<Complex64> {
        let mut out = Vec::new();
        if let Some(ref mut r) = self.resampler {
            let tail = r.flush();
            if !tail.is_empty() {
                out.extend(self.decimator.push_chunk(&tail));
            }
        }
        // ~1.0 s zero tail covers the 513-tap 3.2 kHz brickwall group delay (~80 ms) plus margin.
        let zeros = vec![0.0; (TARGET_AUDIO_FS as usize) / 4];
        out.extend(self.decimator.push_chunk(&zeros));
        out
    }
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

/// Strip an RFC 3550 RTP header (used by `ka9q-radio` `radiod` multicast PCM streams).
/// Returns the payload slice, or `None` if the packet is malformed/truncated.
pub fn strip_rtp_header(pkt: &[u8]) -> Option<&[u8]> {
    if pkt.len() < 12 {
        return None;
    }
    let v = (pkt[0] >> 6) & 0x03;
    if v != 2 {
        return None;
    }
    let has_padding = (pkt[0] & 0x20) != 0;
    let has_ext = (pkt[0] & 0x10) != 0;
    let cc = (pkt[0] & 0x0F) as usize;
    let mut off = 12 + cc * 4;
    if off > pkt.len() {
        return None;
    }
    if has_ext {
        if off + 4 > pkt.len() {
            return None;
        }
        let ext_words = u16::from_be_bytes([pkt[off + 2], pkt[off + 3]]) as usize;
        off += 4 + ext_words * 4;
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
    Some(&pkt[off..end])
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

    while pos + 8 <= raw.len() {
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
            // Support WAVE_FORMAT_EXTENSIBLE (0xFFFE) by inspecting the first 2 bytes of SubFormat GUID.
            let resolved_fmt = if fmt_tag == 0xFFFE && body.len() >= 26 {
                u16::from_le_bytes([body[24], body[25]])
            } else {
                fmt_tag
            };
            audio_format = Some(resolved_fmt);
        } else if id == b"data" {
            data_slice = Some(body);
        }

        // RIFF chunks are word-aligned (padded to even size).
        let advance = 8usize.saturating_add(size).saturating_add(size & 1);
        if advance == 0 {
            break;
        }
        pos = pos.saturating_add(advance);
    }

    let fmt = audio_format.ok_or_else(|| "WAV missing fmt chunk".to_owned())?;
    let data = data_slice.ok_or_else(|| "WAV missing data chunk".to_owned())?;
    if channels == 0 || !(800..=384_000).contains(&sample_rate) {
        return Err(format!(
            "unsupported WAV channels={channels} rate={sample_rate}"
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

/// Write a standard mono 16-bit PCM WAV buffer (used by tests and diagnostics).
#[cfg(test)]
pub fn encode_wav_s16le(sample_rate: u32, samples: &[f64]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36u32 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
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

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::{
        decode_ohfd_baseband, encode_ohfd_symbols, modulate_ohfd_complex, OhfdFrame, OhfdModConfig,
        OhfdPayload, OhfdRxConfig, OhfdTier,
    };

    #[test]
    fn strip_rtp_header_handles_standard_csrc_extension_and_padding() {
        let mut pkt = vec![
            0x80, 0x60, 0x00, 0x01, // V=2, no pad, no ext, CC=0
            0, 0, 0, 10, // ts
            0, 0, 0, 42, // ssrc
            0x12, 0x34, 0x56, 0x78,
        ];
        assert_eq!(strip_rtp_header(&pkt), Some(&[0x12, 0x34, 0x56, 0x78][..]));

        // Version != 2 rejected
        pkt[0] = 0x40;
        assert_eq!(strip_rtp_header(&pkt), None);

        // Extension + 1 CSRC + 2-byte padding
        let pkt2 = vec![
            0xB1, 0x60, 0x00, 0x02, // V=2, P=1, X=1, CC=1
            0, 0, 0, 10, // ts
            0, 0, 0, 42, // ssrc
            0, 0, 0, 99, // CSRC[0]
            0xBE, 0xDE, 0x00, 0x01, // ext header (1 word = 4 bytes)
            1, 2, 3, 4, // ext body
            0xAA, 0xBB, 0x00, 0x02, // payload + 2 bytes padding
        ];
        assert_eq!(strip_rtp_header(&pkt2), Some(&[0xAA, 0xBB][..]));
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
            let mut audio = vec![0.0; (fs as usize) / 2]; // 0.5 s lead-in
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
            audio.extend(vec![0.0; (fs as usize) / 2]); // 0.5 s trail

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
