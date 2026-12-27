//! Deterministic 48 kHz synthetic HF passband signal & interference generator for
//! ML Channel-Busy training (`ohf-busy-datagen`) and held-out A/B benchmarking (`ohf-busy-bench`).
//!
//! All waveforms are real 48 kHz mono USB-DATA receiver audio (300–2700 Hz passband) designed to
//! match realistic HF propagation, impulsive 80m/40m static crashes, shack hum/birdies, weak CW,
//! FT8/JS8 8-FSK, syllabic SSB voice, RTTY/PSK31, excluded OHFD sub-band beacons, and real
//! `HarqPhyModem` Open-HF-2800 bursts.

use std::f64::consts::TAU;

use crate::channel::Rng64;
use ohf_phy::HarqPhyModem;
use ohf_proto::{GearId, AUDIO_FS_HZ, USB_CARRIER_HZ};

pub const FS: f64 = AUDIO_FS_HZ as f64;

#[inline]
fn next_normal(rng: &mut Rng64) -> f64 {
    let u1 = rng.next_f64().clamp(1e-12, 1.0 - 1e-12);
    let u2 = rng.next_f64();
    (-2.0 * u1.ln()).sqrt() * (TAU * u2).cos()
}

/// Simple 2nd-order biquad filter (Direct Form II transposed) for shaping receiver passband,
/// formant speech, and colored QRN impulses.
#[derive(Debug, Clone, Copy)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    pub fn lowpass(fc_hz: f64, q: f64, fs: f64) -> Self {
        let w0 = TAU * (fc_hz / fs).clamp(1e-4, 0.49);
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let c = w0.cos();
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - c) * 0.5) / a0,
            b1: (1.0 - c) / a0,
            b2: ((1.0 - c) * 0.5) / a0,
            a1: (-2.0 * c) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn highpass(fc_hz: f64, q: f64, fs: f64) -> Self {
        let w0 = TAU * (fc_hz / fs).clamp(1e-4, 0.49);
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let c = w0.cos();
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + c) * 0.5) / a0,
            b1: -(1.0 + c) / a0,
            b2: ((1.0 + c) * 0.5) / a0,
            a1: (-2.0 * c) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    pub fn bandpass(fc_hz: f64, q: f64, fs: f64) -> Self {
        let w0 = TAU * (fc_hz / fs).clamp(1e-4, 0.49);
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let c = w0.cos();
        let a0 = 1.0 + alpha;
        Self {
            b0: alpha / a0,
            b1: 0.0,
            b2: -alpha / a0,
            a1: (-2.0 * c) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    pub fn step(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    pub fn process_in_place(&mut self, buf: &mut [f64]) {
        for s in buf.iter_mut() {
            *s = self.step(*s);
        }
    }
}

/// Apply realistic 4th-order SSB receiver IF bandpass (`f_lo..f_hi`) in-place.
pub fn apply_ssb_passband(buf: &mut [f64], f_lo_hz: f64, f_hi_hz: f64) {
    let mut hp1 = Biquad::highpass(f_lo_hz, 0.541, FS);
    let mut hp2 = Biquad::highpass(f_lo_hz, 1.307, FS);
    let mut lp1 = Biquad::lowpass(f_hi_hz, 0.541, FS);
    let mut lp2 = Biquad::lowpass(f_hi_hz, 1.307, FS);
    hp1.process_in_place(buf);
    hp2.process_in_place(buf);
    lp1.process_in_place(buf);
    lp2.process_in_place(buf);
}

pub fn rms(buf: &[f64]) -> f64 {
    if buf.is_empty() {
        return 0.0;
    }
    let e: f64 = buf.iter().map(|&v| v * v).sum::<f64>() / (buf.len() as f64);
    e.sqrt()
}

/// Normalize `buf` to `target_rms` (returning without divide-by-zero if silent).
pub fn scale_to_rms(buf: &mut [f64], target_rms: f64) {
    let r = rms(buf);
    if r > 1e-12 {
        let g = target_rms / r;
        for s in buf.iter_mut() {
            *s *= g;
        }
    }
}

/// Generate colored SSB-filtered band noise with RMS = `noise_rms`, optional slow drift (±`drift_db`).
pub fn gen_band_noise(
    n_samples: usize,
    noise_rms: f64,
    f_lo_hz: f64,
    f_hi_hz: f64,
    drift_db: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let mut out = vec![0.0_f64; n_samples];
    for s in &mut out {
        *s = next_normal(rng);
    }
    apply_ssb_passband(&mut out, f_lo_hz, f_hi_hz);
    scale_to_rms(&mut out, noise_rms);
    if drift_db.abs() > 0.05 {
        let period_s = 18.0 + 25.0 * rng.next_f64();
        let phase = TAU * rng.next_f64();
        for (i, s) in out.iter_mut().enumerate() {
            let t = (i as f64) / FS;
            let db = drift_db * (TAU * t / period_s + phase).sin();
            *s *= 10.0_f64.powf(db / 20.0);
        }
    }
    out
}

/// Overlay clustered impulsive HF static crashes (80m/40m night static / thunderstorm QRN).
#[allow(clippy::too_many_arguments)]
pub fn add_static_crashes(
    buf: &mut [f64],
    noise_rms: f64,
    rate_hz: f64,
    min_peak_db: f64,
    max_peak_db: f64,
    f_lo_hz: f64,
    f_hi_hz: f64,
    rng: &mut Rng64,
) {
    if rate_hz <= 0.0 || buf.is_empty() {
        return;
    }
    let dur_s = (buf.len() as f64) / FS;
    let mut crashes = vec![0.0_f64; buf.len()];
    let mut t = -((1.0 - rng.next_f64()).max(1e-6).ln()) / rate_hz;
    while t < dur_s {
        // 1..3 micro-strokes per lightning cluster (realistic HF QRN)
        let n_strokes = if rng.next_f64() < 0.45 {
            1
        } else if rng.next_f64() < 0.8 {
            2
        } else {
            3
        };
        let mut st_t = t;
        for _ in 0..n_strokes {
            let start = (st_t * FS).round() as usize;
            if start >= buf.len() {
                break;
            }
            let len_ms = 3.0 + 24.0 * rng.next_f64().powf(1.5);
            let len = ((len_ms * 1e-3 * FS).round() as usize).max(32);
            let peak_db = min_peak_db + (max_peak_db - min_peak_db) * rng.next_f64();
            let amp = noise_rms * 10.0_f64.powf(peak_db / 20.0);
            let end = (start + len).min(buf.len());
            for (k, slot) in crashes[start..end].iter_mut().enumerate() {
                let u = (k as f64) / (len as f64);
                // Fast rise, exponential decay burst envelope
                let env = (u * 12.0).min(1.0) * (-4.0 * u).exp();
                *slot += amp * env * next_normal(rng);
            }
            st_t += 0.012 + 0.045 * rng.next_f64();
        }
        t += -((1.0 - rng.next_f64()).max(1e-6).ln()) / rate_hz;
    }
    apply_ssb_passband(&mut crashes, f_lo_hz, f_hi_hz);
    for (dst, &c) in buf.iter_mut().zip(crashes.iter()) {
        *dst += c;
    }
}

/// Overlay persistent narrow shack birdies (SMPS/inverter spurs) + optional 60/120 Hz mains hum.
pub fn add_birdies_and_hum(
    buf: &mut [f64],
    noise_rms: f64,
    birdie_freqs_hz: &[f64],
    birdie_snr_db: f64,
    hum_amp_rel: f64,
    rng: &mut Rng64,
) {
    let n = buf.len();
    for &f in birdie_freqs_hz {
        let phase = TAU * rng.next_f64();
        let amp = noise_rms * 10.0_f64.powf(birdie_snr_db / 20.0) * std::f64::consts::SQRT_2;
        for (i, s) in buf.iter_mut().enumerate().take(n) {
            let t = (i as f64) / FS;
            *s += amp * (TAU * f * t + phase).sin();
        }
    }
    if hum_amp_rel > 0.0 {
        let p60 = TAU * rng.next_f64();
        let p120 = TAU * rng.next_f64();
        let a60 = noise_rms * hum_amp_rel;
        let a120 = a60 * 0.65;
        for (i, s) in buf.iter_mut().enumerate().take(n) {
            let t = (i as f64) / FS;
            *s += a60 * (TAU * 60.0 * t + p60).sin() + a120 * (TAU * 120.0 * t + p120).sin();
        }
    }
}

/// Apply smooth slow Rayleigh-like amplitude fading (0.2..1.5 Hz) to a signal buffer.
fn apply_slow_fading(sig: &mut [f64], doppler_hz: f64, rng: &mut Rng64) {
    if doppler_hz <= 0.01 {
        return;
    }
    let f1 = doppler_hz * (0.7 + 0.6 * rng.next_f64());
    let f2 = doppler_hz * (1.1 + 0.7 * rng.next_f64());
    let p1 = TAU * rng.next_f64();
    let p2 = TAU * rng.next_f64();
    for (i, s) in sig.iter_mut().enumerate() {
        let t = (i as f64) / FS;
        let i_c = 0.6 * (TAU * f1 * t + p1).cos() + 0.4 * (TAU * f2 * t + p2).cos();
        let q_c = 0.6 * (TAU * f1 * t + p1).sin() - 0.4 * (TAU * f2 * t + p2).sin();
        let env = (0.35 + (i_c * i_c + q_c * q_c).sqrt()).min(1.8);
        *s *= env;
    }
}

/// Synthesize an FT8/JS8-style 8-FSK signal (50 Hz wide, 6.25 Hz spacing, 160 ms symbols).
pub fn gen_ft8_signal(
    n_samples: usize,
    base_hz: f64,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let sym_len = (0.160 * FS).round() as usize;
    let mut out = vec![0.0_f64; n_samples];
    let mut phase = TAU * rng.next_f64();
    let mut tone_idx = (rng.next_u64() % 8) as usize;
    for (i, s) in out.iter_mut().enumerate() {
        if i % sym_len == 0 {
            tone_idx = (rng.next_u64() % 8) as usize;
        }
        let f = base_hz + (tone_idx as f64) * 6.25;
        phase += TAU * f / FS;
        *s = phase.sin();
    }
    apply_slow_fading(&mut out, fading_hz, rng);
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    scale_to_rms(&mut out, target_rms);
    out
}

/// Synthesize realistic Morse CW (12..28 WPM, 5 ms raised-cosine keying, optional fading).
pub fn gen_cw_signal(
    n_samples: usize,
    freq_hz: f64,
    wpm: f64,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let dit_s = 1.2 / wpm.clamp(10.0, 35.0);
    let ramp = (0.005 * FS).round() as usize;
    let mut env = vec![0.0_f64; n_samples];
    let mut pos = 0usize;
    while pos < n_samples {
        // Dit (1) or Dah (3)
        let elem_units = if rng.next_f64() < 0.55 { 1.0 } else { 3.0 };
        let on_len = (elem_units * dit_s * FS).round() as usize;
        let on_end = (pos + on_len).min(n_samples);
        for (k, slot) in env[pos..on_end].iter_mut().enumerate() {
            let mut e = 1.0;
            if k < ramp {
                e = 0.5 - 0.5 * (std::f64::consts::PI * (k as f64) / (ramp as f64)).cos();
            } else if on_end - pos > ramp && k >= (on_end - pos - ramp) {
                let rem = (on_end - pos) - k;
                e = 0.5 - 0.5 * (std::f64::consts::PI * (rem as f64) / (ramp as f64)).cos();
            }
            *slot = e;
        }
        pos = on_end;
        // Intra-char (1), inter-char (3), or word space (5)
        let r = rng.next_f64();
        let off_units = if r < 0.65 {
            1.0
        } else if r < 0.90 {
            3.0
        } else {
            5.0
        };
        pos = pos.saturating_add((off_units * dit_s * FS).round() as usize);
    }
    let mut out = vec![0.0_f64; n_samples];
    let p0 = TAU * rng.next_f64();
    for (i, (s, &e)) in out.iter_mut().zip(env.iter()).enumerate() {
        let t = (i as f64) / FS;
        *s = e * (TAU * freq_hz * t + p0).sin();
    }
    apply_slow_fading(&mut out, fading_hz, rng);
    // Scale by key-down RMS so snr_2500_db reflects active CW tone power
    let active_e: f64 = out
        .iter()
        .zip(env.iter())
        .filter_map(|(&s, &e)| if e > 0.5 { Some(s * s) } else { None })
        .sum();
    let active_n = env.iter().filter(|&&e| e > 0.5).count().max(1);
    let keydown_rms = (active_e / (active_n as f64)).sqrt();
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    if keydown_rms > 1e-12 {
        let g = target_rms / keydown_rms;
        for s in &mut out {
            *s *= g;
        }
    }
    out
}

/// Synthesize realistic syllabic SSB voice (3-formant vocal tract + glottal pitch + syllabic cadence).
pub fn gen_ssb_voice(
    n_samples: usize,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let mut out = vec![0.0_f64; n_samples];
    let base_pitch = 105.0 + 95.0 * rng.next_f64();
    let mut phase = 0.0_f64;
    let mut f1 = Biquad::bandpass(520.0 + 180.0 * rng.next_f64(), 4.5, FS);
    let mut f2 = Biquad::bandpass(1350.0 + 550.0 * rng.next_f64(), 6.0, FS);
    let mut f3 = Biquad::bandpass(2250.0 + 250.0 * rng.next_f64(), 7.0, FS);
    let syl_hz = 3.2 + 2.4 * rng.next_f64();
    let syl_p = TAU * rng.next_f64();
    let pause_hz = 0.45 + 0.35 * rng.next_f64();
    let pause_p = TAU * rng.next_f64();

    for (i, s) in out.iter_mut().enumerate() {
        let t = (i as f64) / FS;
        let pitch = base_pitch * (1.0 + 0.14 * (TAU * 1.3 * t).sin());
        phase += TAU * pitch / FS;
        if phase >= TAU {
            phase -= TAU;
        }
        // Rich harmonic glottal sawtooth + breathy fricative noise
        let src = (phase / std::f64::consts::PI - 1.0) + 0.25 * next_normal(rng);
        let voiced = 0.55 * f1.step(src) + 0.35 * f2.step(src) + 0.18 * f3.step(src);
        let syl = 0.5 + 0.5 * (TAU * syl_hz * t + syl_p).sin();
        let phrase = if (TAU * pause_hz * t + pause_p).sin() > -0.65 {
            1.0
        } else {
            0.08
        };
        *s = voiced * (0.20 + 0.80 * syl * syl) * phrase;
    }
    apply_ssb_passband(&mut out, 300.0, 2650.0);
    apply_slow_fading(&mut out, fading_hz, rng);
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    scale_to_rms(&mut out, target_rms);
    out
}

/// Synthesize 170 Hz shift 45.45-baud RTTY.
pub fn gen_rtty_signal(
    n_samples: usize,
    center_hz: f64,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let sym_len = (FS / 45.45).round() as usize;
    let mut out = vec![0.0_f64; n_samples];
    let mut phase = TAU * rng.next_f64();
    let mut mark = true;
    for (i, s) in out.iter_mut().enumerate() {
        if i % sym_len == 0 {
            mark = rng.next_f64() < 0.5;
        }
        let f = center_hz + if mark { 85.0 } else { -85.0 };
        phase += TAU * f / FS;
        *s = phase.sin();
    }
    apply_slow_fading(&mut out, fading_hz, rng);
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    scale_to_rms(&mut out, target_rms);
    out
}

/// Synthesize 31.25-baud cosine-shaped PSK31.
pub fn gen_psk31_signal(
    n_samples: usize,
    carrier_hz: f64,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let sym_len = (FS / 31.25).round() as usize;
    let mut out = vec![0.0_f64; n_samples];
    let p0 = TAU * rng.next_f64();
    let mut sign = 1.0_f64;
    let mut prev_sign = 1.0_f64;
    let mut flip = false;
    for (i, s) in out.iter_mut().enumerate() {
        let k = i % sym_len;
        if k == 0 {
            prev_sign = sign;
            flip = rng.next_f64() < 0.5;
            if flip {
                sign = -sign;
            }
        }
        let env = if flip {
            prev_sign * (std::f64::consts::PI * (k as f64) / (sym_len as f64)).cos()
        } else {
            sign
        };
        let t = (i as f64) / FS;
        *s = env * (TAU * carrier_hz * t + p0).sin();
    }
    apply_slow_fading(&mut out, fading_hz, rng);
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    scale_to_rms(&mut out, target_rms);
    out
}

/// Synthesize real Open-HF-2800 burst audio (Wide or Narrow gear) tiled/trimmed to `n_samples`.
#[allow(clippy::too_many_arguments)]
pub fn gen_ohf_burst_signal(
    phy: &HarqPhyModem,
    n_samples: usize,
    gear: GearId,
    carrier_hz: f64,
    snr_2500_db: f64,
    noise_rms: f64,
    fading_hz: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let pay_len = match gear {
        GearId::G0 => 48,
        GearId::N1 => 96,
        GearId::N2 => 160,
        GearId::G1 => 256,
        GearId::G1H => 384,
        GearId::G2 => 512,
        _ => 768,
    };
    let mut payload = vec![0u8; pay_len];
    rng.fill_bytes(&mut payload);
    let tx = phy
        .encode_harq_burst(&payload, gear, "W7AW", 1, 0, carrier_hz, -1.5)
        .expect("encode ohf burst");
    let mut out = vec![0.0_f64; n_samples];
    let src = &tx.usb_audio;
    if !src.is_empty() {
        let gap = (0.35 * FS) as usize;
        let stride = src.len() + gap;
        for (i, slot) in out.iter_mut().enumerate() {
            let p = i % stride;
            if p < src.len() {
                *slot = src[p];
            }
        }
    }
    apply_slow_fading(&mut out, fading_hz, rng);
    // Scale by active burst RMS (excluding inter-burst gap)
    let active_rms = rms(src);
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    if active_rms > 1e-12 {
        let g = target_rms / active_rms;
        for s in &mut out {
            *s *= g;
        }
    }
    out
}

/// Synthesize an excluded OHFD30-like 8-FSK beacon inside `2520..2680 Hz` (must be ignored when
/// narrow OHFD sub-band exclusion is enabled).
pub fn gen_ohfd_subband_beacon(
    n_samples: usize,
    snr_2500_db: f64,
    noise_rms: f64,
    rng: &mut Rng64,
) -> Vec<f64> {
    let base_hz = 2540.0 + 70.0 * rng.next_f64();
    let sym_len = (0.125 * FS).round() as usize;
    let mut out = vec![0.0_f64; n_samples];
    let mut phase = TAU * rng.next_f64();
    let mut tone_idx = 0usize;
    for (i, s) in out.iter_mut().enumerate() {
        if i % sym_len == 0 {
            tone_idx = (rng.next_u64() % 8) as usize;
        }
        let f = base_hz + (tone_idx as f64) * 8.0;
        phase += TAU * f / FS;
        *s = phase.sin();
    }
    let target_rms = noise_rms * 10.0_f64.powf(snr_2500_db / 20.0);
    scale_to_rms(&mut out, target_rms);
    out
}

/// Overlay `sig` onto `dst` starting at `start_sample`, applying a short 20 ms fade-in/out.
pub fn mix_segment(dst: &mut [f64], start_sample: usize, sig: &[f64]) {
    let end = (start_sample + sig.len()).min(dst.len());
    let len = end.saturating_sub(start_sample);
    if len == 0 {
        return;
    }
    let ramp = ((0.02 * FS) as usize).min(len / 4);
    for (k, (&sv, d)) in sig[..len].iter().zip(dst[start_sample..end].iter_mut()).enumerate() {
        let mut w = 1.0;
        if ramp > 0 && k < ramp {
            w = (k as f64) / (ramp as f64);
        } else if ramp > 0 && k >= len - ramp {
            w = ((len - k) as f64) / (ramp as f64);
        }
        *d += w * sv;
    }
}

pub fn default_wide_carrier() -> f64 {
    USB_CARRIER_HZ as f64
}
