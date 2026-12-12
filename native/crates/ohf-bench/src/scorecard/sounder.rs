//! Passive ZC-UW HF Channel Sounder (`ohf-scorecard sound`): extracts real time-varying
//! complex impulse responses `h(t, tau)`, delay/Doppler spread, SNR(t), and empirical in-band
//! HF noise directly from 48 kHz mono USB-DATA WAV recordings (e.g. bench or KiwiSDR captures).

use std::fs;
use std::path::Path;

use num_complex::Complex64;
use ohf_phy::filters::{fast_matched_filter_bb, usb_audio_to_baseband};
use ohf_phy::tables::{RRC_SPAN_SYM, ZC_ROOT};
use ohf_phy::{
    acquire_preamble, doppler_hz_from_coherence, estimate_uw_cirs, measure_uw_channel_metrics,
    mode_geom, refine_earliest_path_from_uws, sample_symbols_fractional,
    track_fine_cfo_and_sro_from_uws, HarqPhyModem,
};
use ohf_proto::{BASEBAND_FS_HZ, USB_CARRIER_HZ};

use crate::channel::{CirSnapshot, EmpiricalChannelTrace};

/// Read an uncompressed 16-bit PCM mono (or multi-channel -> channel 0) RIFF/WAVE file into
/// normalized `f64` samples in `[-1.0, 1.0]` plus sample rate (Hz).
pub fn read_wav_mono_16bit(path: &Path) -> Result<(Vec<f64>, u32), String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("{}: not a RIFF/WAVE file", path.display()));
    }
    let mut pos = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 1u16;
    let mut bits_per_sample = 16u16;
    let mut audio_format = 1u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = (body_start + size).min(bytes.len());
        if id == b"fmt " && body_end >= body_start + 16 {
            audio_format = u16::from_le_bytes([bytes[body_start], bytes[body_start + 1]]);
            channels = u16::from_le_bytes([bytes[body_start + 2], bytes[body_start + 3]]).max(1);
            sample_rate = u32::from_le_bytes(
                bytes[body_start + 4..body_start + 8].try_into().unwrap(),
            );
            bits_per_sample = u16::from_le_bytes([bytes[body_start + 14], bytes[body_start + 15]]);
        } else if id == b"data" {
            data_slice = Some(&bytes[body_start..body_end]);
        }
        pos = body_start + size + (size & 1);
    }

    if sample_rate == 0 {
        return Err("WAV missing valid fmt chunk".to_owned());
    }
    if audio_format != 1 || bits_per_sample != 16 {
        return Err(format!(
            "unsupported WAV format (fmt={audio_format}, bits={bits_per_sample}; expected 16-bit PCM)"
        ));
    }
    let data = data_slice.ok_or("WAV missing data chunk")?;
    let frame_bytes = (channels as usize) * 2;
    let n_frames = data.len() / frame_bytes;
    let mut out = Vec::with_capacity(n_frames);
    for i in 0..n_frames {
        let off = i * frame_bytes;
        let s = i16::from_le_bytes([data[off], data[off + 1]]);
        out.push((s as f64) / 32768.0);
    }
    Ok((out, sample_rate))
}

fn median_val(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let mid = s.len() / 2;
    if s.len() % 2 == 1 {
        s[mid]
    } else {
        0.5 * (s[mid - 1] + s[mid])
    }
}

/// Extract an empirical replayable HF channel trace from a recorded USB-DATA WAV containing
/// one or more `open-hf-2800` bursts (e.g., bench capture or KiwiSDR on-air recording).
pub fn extract_empirical_trace_from_wav(
    path: &Path,
    narrow_mode: bool,
    carrier_hz: f64,
    max_cfo_hz: f64,
) -> Result<EmpiricalChannelTrace, String> {
    let (audio, fs_audio) = read_wav_mono_16bit(path)?;
    if audio.len() < (fs_audio as usize / 2) {
        return Err("WAV recording too short (<0.5 s)".to_owned());
    }

    let fs_bb = BASEBAND_FS_HZ as f64;
    let bb = usb_audio_to_baseband(&audio, fs_audio as f64, carrier_hz);
    let geom = mode_geom(narrow_mode);
    let n_block = geom.n_block();
    let block_dur_sec = (n_block as f64) / geom.baud;

    // Slide across the recording in overlapping 10 s windows to locate all bursts
    let win_len = (10.0 * fs_bb).round() as usize;
    let step_len = (6.0 * fs_bb).round() as usize;
    let mut snapshots: Vec<CirSnapshot> = Vec::new();
    let mut delay_spreads: Vec<f64> = Vec::new();
    let mut dopplers: Vec<f64> = Vec::new();
    let mut busy_spans: Vec<(usize, usize)> = Vec::new();
    let mut decoder = HarqPhyModem::default();

    let mut pos = 0usize;
    while pos < bb.len() {
        let end = (pos + win_len).min(bb.len());
        let slice = &bb[pos..end];
        if slice.len() < (0.8 * fs_bb) as usize {
            break;
        }
        let sync = acquire_preamble(slice, fs_bb, narrow_mode, max_cfo_hz, 8.5);
        if !sync.detected {
            pos += step_len;
            continue;
        }

        // Decode header to learn exact burst length (or fall back to hdr_blocks)
        let rx_res = decoder.decode_harq_baseband(
            slice,
            if narrow_mode {
                ohf_phy::DecodeMode::Narrow
            } else {
                ohf_phy::DecodeMode::Wide
            },
            max_cfo_hz,
            None,
            1,
            carrier_hz,
        );
        // Require a CRC-verified L1 header before accepting a burst into the empirical trace.
        // Without this gate, off-burst HF band noise can trigger low-threshold preamble hits and
        // inject random tap vectors into the replayable CIR trace.
        if !rx_res.header_ok {
            pos += step_len;
            continue;
        }
        let n_pay = rx_res
            .header
            .as_ref()
            .map(|h| h.n_payload_blocks as usize)
            .unwrap_or(0);
        let n_total_blocks = (geom.hdr_blocks + n_pay).max(geom.hdr_blocks);

        // Derotate by acquired + fine CFO and sample matched-filtered symbols
        let cfo_use = rx_res.total_cfo_hz;
        let mut bb_derot = Vec::with_capacity(slice.len());
        for (i, &s) in slice.iter().enumerate() {
            let ph = -std::f64::consts::TAU * cfo_use * (i as f64) / fs_bb;
            bb_derot.push(s * Complex64::new(ph.cos(), ph.sin()));
        }
        let mf = fast_matched_filter_bb(&bb_derot, geom.sps, geom.alpha, RRC_SPAN_SYM);
        let start_sym_bb = refine_earliest_path_from_uws(
            &mf,
            sync.payload_start_sample_bb,
            n_total_blocks.min(16),
            geom.n_data,
            geom.n_uw,
            geom.sps,
            geom.l_pre,
            geom.l_post,
            ZC_ROOT,
        );
        let trk = track_fine_cfo_and_sro_from_uws(
            &bb_derot,
            start_sym_bb,
            n_total_blocks.min(16),
            geom.n_data,
            geom.n_uw,
            geom.baud,
            geom.alpha,
            fs_bb,
            ZC_ROOT,
        );
        let _ = trk;

        // Clamp available blocks inside slice
        let avail_syms = ((mf.len() as f64 - start_sym_bb).max(0.0) / (geom.sps as f64)) as usize;
        let max_blocks = avail_syms.saturating_sub(geom.n_uw) / n_block;
        let use_blocks = n_total_blocks.min(max_blocks);

        if use_blocks >= 2 {
            let rx_syms = sample_symbols_fractional(
                &mf,
                start_sym_bb,
                geom.n_uw + use_blocks * n_block,
                geom.sps,
            );
            let cir = estimate_uw_cirs(
                &rx_syms,
                use_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
            );
            let (tau_ms, coh) = measure_uw_channel_metrics(
                &rx_syms,
                use_blocks,
                geom.n_data,
                geom.n_uw,
                geom.l_pre,
                geom.l_post,
                geom.baud,
            );
            delay_spreads.push(tau_ms);
            dopplers.push(doppler_hz_from_coherence(coh, block_dur_sec));

            // Suppress inactive noise-only CIR taps (using the burst's PDP floor) so replaying a
            // weak-SNR capture at higher SNR does not inject phantom multipath taps.
            let n_uws = use_blocks + 1;
            let n_taps = cir.n_taps;
            let mut pdp = vec![0.0f64; n_taps];
            for k in 0..n_uws {
                let row = &cir.h_uws[k * n_taps..(k + 1) * n_taps];
                for (p_slot, &h_val) in pdp.iter_mut().zip(row.iter()) {
                    *p_slot += h_val.norm_sqr();
                }
            }
            let inv_uws = 1.0 / (n_uws as f64);
            let mut p_max = 0.0f64;
            let mut argmax_t = 0usize;
            for (t, v) in pdp.iter_mut().enumerate() {
                *v *= inv_uws;
                if *v > p_max {
                    p_max = *v;
                    argmax_t = t;
                }
            }
            let tap_thresh = (0.05 * p_max).max(3.0 * cir.est_noise_var / (cir.n_obs.max(1) as f64));
            let mut active = vec![false; n_taps];
            let mut any_active = false;
            for t in 0..n_taps {
                if pdp[t] >= tap_thresh {
                    active[t] = true;
                    any_active = true;
                }
            }
            if !any_active && n_taps > 0 {
                active[argmax_t] = true;
            }

            // Mask inactive taps, and at low SNR (< 12 dB) apply a gentle 3-UW [0.25, 0.50, 0.25]
            // temporal denoising filter (-3 dB bandwidth ~4.2 Hz wide) to prevent thermal UW jitter
            // from turning into artificial Doppler when replayed at higher SNR.
            let mut clean_h = vec![Complex64::new(0.0, 0.0); n_uws * n_taps];
            for k in 0..n_uws {
                for t in 0..n_taps {
                    if active[t] {
                        clean_h[k * n_taps + t] = cir.h_uws[k * n_taps + t];
                    }
                }
            }
            let smooth_h = if cir.est_snr_db < 12.0 && n_uws >= 3 {
                let mut sm = vec![Complex64::new(0.0, 0.0); n_uws * n_taps];
                for k in 0..n_uws {
                    for t in 0..n_taps {
                        if !active[t] {
                            continue;
                        }
                        sm[k * n_taps + t] = if k == 0 {
                            clean_h[t] * 0.75 + clean_h[n_taps + t] * 0.25
                        } else if k + 1 == n_uws {
                            clean_h[(k - 1) * n_taps + t] * 0.25 + clean_h[k * n_taps + t] * 0.75
                        } else {
                            clean_h[(k - 1) * n_taps + t] * 0.25
                                + clean_h[k * n_taps + t] * 0.50
                                + clean_h[(k + 1) * n_taps + t] * 0.25
                        };
                    }
                }
                sm
            } else {
                clean_h
            };

            let burst_t0 = ((pos as f64) + start_sym_bb) / fs_bb;
            for k in 0..n_uws {
                let row = &smooth_h[k * n_taps..(k + 1) * n_taps];
                let taps: Vec<(f64, f64)> = row.iter().map(|c| (c.re, c.im)).collect();
                snapshots.push(CirSnapshot {
                    t_sec: burst_t0 + (k as f64) * block_dur_sec,
                    taps,
                    noise_var: cir.est_noise_var,
                    snr_db: cir.est_snr_db,
                });
            }
            let span_hi = (pos + (start_sym_bb as usize) + (geom.n_uw + use_blocks * n_block) * geom.sps)
                .min(bb.len());
            let span_lo = pos.saturating_add(sync.payload_start_sample_bb as usize)
                .saturating_sub(256 * geom.sps);
            busy_spans.push((span_lo, span_hi));
            pos = span_hi.max(pos + step_len);
        } else {
            pos += step_len;
        }
    }

    if snapshots.is_empty() {
        return Err(format!(
            "No open-hf-2800 {} bursts detected in {}",
            if narrow_mode { "narrow" } else { "wide" },
            path.display()
        ));
    }

    // Re-zero snapshot timestamps cleanly
    let t0 = snapshots[0].t_sec;
    for s in &mut snapshots {
        s.t_sec = (s.t_sec - t0).max(0.0);
    }
    let duration_sec = snapshots.last().map(|s| s.t_sec).unwrap_or(1.0).max(block_dur_sec);

    // Harvest off-burst real in-band noise pool (up to 48,000 samples = 2.5 s) + excess kurtosis
    let mut raw_noise: Vec<Complex64> = Vec::new();
    for (i, &c) in bb.iter().enumerate() {
        if raw_noise.len() >= 48_000 {
            break;
        }
        let in_burst = busy_spans.iter().any(|&(lo, hi)| i >= lo && i <= hi);
        if !in_burst {
            raw_noise.push(c);
        }
    }
    let (noise_pool, noise_excess_kurtosis) = if raw_noise.len() >= 256 {
        let m2 = raw_noise.iter().map(|c| c.norm_sqr()).sum::<f64>() / (raw_noise.len() as f64);
        let m4 = raw_noise
            .iter()
            .map(|c| {
                let p = c.norm_sqr();
                p * p
            })
            .sum::<f64>()
            / (raw_noise.len() as f64);
        // For complex circular Gaussian, E[|z|^4] / (E[|z|^2])^2 == 2.0
        let kurt = if m2 > 1e-18 { (m4 / (m2 * m2)) - 2.0 } else { 0.0 };
        let inv_rms = 1.0 / m2.sqrt().max(1e-12);
        let pool: Vec<(f32, f32)> = raw_noise
            .iter()
            .map(|c| ((c.re * inv_rms) as f32, (c.im * inv_rms) as f32))
            .collect();
        (pool, kurt)
    } else {
        (Vec::new(), 0.0)
    };

    let snrs: Vec<f64> = snapshots.iter().map(|s| s.snr_db).collect();
    let source_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("capture.wav")
        .to_owned();

    Ok(EmpiricalChannelTrace {
        source_name,
        narrow_mode,
        baud_hz: geom.baud,
        l_pre: geom.l_pre,
        l_post: geom.l_post,
        duration_sec,
        median_snr_db: median_val(&snrs),
        median_delay_spread_ms: median_val(&delay_spreads),
        median_doppler_hz: median_val(&dopplers),
        noise_excess_kurtosis,
        snapshots,
        noise_pool,
    })
}

/// Default USB-DATA carrier frequency helper for CLI defaults.
pub fn default_usb_carrier_hz() -> f64 {
    USB_CARRIER_HZ as f64
}
