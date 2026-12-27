//! Kurtosis-gated pre-FFT time-domain QRN impulse blanker / soft clipper.
//!
//! Direct bit-exact port of `sim/open_hf_sim/blanker.py`.

use num_complex::Complex64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlankerMode {
    /// Local 1024-sample (~53 ms) robust-RMS blanker: linearly interpolates short spikes
    /// (`<= 4` baseband samples on 8x-oversampled 19.2 kHz I/Q) and zero-blanks longer crashes.
    InterpBlank,
    SoftClip,
    ZeroBlank,
}

#[derive(Debug, Clone, Copy)]
pub struct BlankerConfig {
    pub enabled: bool,
    pub mode: BlankerMode,
    pub threshold_sigma: f64,
    pub adaptive_kurtosis: bool,
    pub kurtosis_gate: f64,
    pub llr_clip: f64,
}

impl Default for BlankerConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: BlankerMode::InterpBlank,
            threshold_sigma: 3.0,
            adaptive_kurtosis: true,
            kurtosis_gate: 2.5,
            llr_clip: 20.0,
        }
    }
}

/// Robust complex RMS estimator using `median(|x|) / sqrt(ln 2)`.
/// Ignores non-finite samples and returns `1e-12` when empty or all non-finite.
pub fn robust_rms_estimate(x: &[Complex64]) -> f64 {
    let mut mags: Vec<f64> = x
        .iter()
        .filter_map(|v| {
            let m = v.norm();
            m.is_finite().then_some(m)
        })
        .collect();
    if mags.is_empty() {
        return 1e-12;
    }
    mags.sort_by(f64::total_cmp);
    let n = mags.len();
    let med = if n % 2 == 1 {
        mags[n / 2]
    } else {
        0.5 * (mags[n / 2 - 1] + mags[n / 2])
    };
    (med / 0.832_554_611_157_697_7).max(1e-12)
}

/// Complex excess kurtosis `E[|x|^4] / (E[|x|^2])^2 - 2.0`.
pub fn complex_excess_kurtosis(x: &[Complex64]) -> f64 {
    if x.is_empty() {
        return 0.0;
    }
    let mut count = 0usize;
    let mut sum_p = 0.0f64;
    let mut sum_p2 = 0.0f64;
    for v in x {
        let p = v.norm_sqr();
        if p.is_finite() {
            sum_p += p;
            sum_p2 += p * p;
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }
    let n = count as f64;
    let m2 = sum_p / n;
    if !m2.is_finite() || m2 <= 1e-18 {
        return 0.0;
    }
    let m4 = sum_p2 / n;
    let k = (m4 / (m2 * m2)) - 2.0;
    if k.is_finite() { k } else { 0.0 }
}

/// Local window size (1024 samples = 53.3 ms at 19.2 kHz baseband) for fade-tracking QRN blanking.
const LOCAL_BLANKER_WIN: usize = 1024;
/// Maximum contiguous impulse run length linearly interpolated before falling back to zero-blank.
const MAX_INTERP_RUN: usize = 4;

/// Apply kurtosis-gated time-domain QRN blanker/soft-clipper, returning `(cleaned, blanked_fraction)`.
pub fn apply_qrn_blanker(x: &[Complex64], cfg: &BlankerConfig) -> (Vec<Complex64>, f64) {
    let (out, frac, _) = apply_qrn_blanker_with_erasure(x, cfg);
    (out, frac)
}

/// Apply kurtosis-gated time-domain QRN blanker/soft-clipper, returning
/// `(cleaned, blanked_fraction, sample_erasure_severity)`.
///
/// `sample_erasure_severity` is `None` whenever no sample was modified (zero overhead on clean
/// captures). When `Some(e)`, each entry `e[n]` lies in `[0.0, 1.0]`:
/// - `0.0`: untouched sample
/// - `0.0..=0.15`: short spike linearly interpolated by `InterpBlank` (most energy preserved)
/// - `0.0..=1.0`: `SoftClip` attenuation fraction `1 - thresh / |x|`
/// - `1.0`: zero-blanked sample (long impulsive QRN crash or `ZeroBlank`)
pub fn apply_qrn_blanker_with_erasure(
    x: &[Complex64],
    cfg: &BlankerConfig,
) -> (Vec<Complex64>, f64, Option<Vec<f64>>) {
    if !cfg.enabled || x.is_empty() {
        return (x.to_vec(), 0.0, None);
    }
    let has_non_finite = x.iter().any(|v| !v.re.is_finite() || !v.im.is_finite());
    if cfg.adaptive_kurtosis && !has_non_finite {
        let g_kurt = complex_excess_kurtosis(x);
        let triggered = if g_kurt >= cfg.kurtosis_gate {
            true
        } else if cfg.mode == BlankerMode::InterpBlank && x.len() >= 2 * LOCAL_BLANKER_WIN {
            // Check local 53 ms block kurtosis too so QRN spikes inside a Rayleigh fade trough
            // are caught even when global kurtosis is diluted over a long burst.
            let local_gate = cfg.kurtosis_gate + 1.5;
            x.chunks(LOCAL_BLANKER_WIN)
                .any(|blk| blk.len() >= 256 && complex_excess_kurtosis(blk) >= local_gate)
        } else {
            false
        };
        if !triggered {
            return (x.to_vec(), 0.0, None);
        }
    }

    if cfg.mode == BlankerMode::InterpBlank {
        let global_rms = robust_rms_estimate(x);
        let floor_rms = (0.25 * global_rms).max(1e-12);
        let n = x.len();
        let mut flagged = vec![false; n];
        let mut count = 0usize;
        if n <= LOCAL_BLANKER_WIN {
            let thresh = cfg.threshold_sigma * global_rms;
            for i in 0..n {
                let mag = x[i].norm();
                if !mag.is_finite() || mag > thresh {
                    flagged[i] = true;
                    count += 1;
                }
            }
        } else {
            let mut off = 0usize;
            while off < n {
                let end = (off + LOCAL_BLANKER_WIN).min(n);
                let blk_rms = if end - off >= 128 {
                    robust_rms_estimate(&x[off..end]).max(floor_rms)
                } else {
                    global_rms.max(floor_rms)
                };
                let thresh = cfg.threshold_sigma * blk_rms;
                for i in off..end {
                    let mag = x[i].norm();
                    if !mag.is_finite() || mag > thresh {
                        flagged[i] = true;
                        count += 1;
                    }
                }
                off = end;
            }
        }

        if count == 0 {
            return (x.to_vec(), 0.0, None);
        }
        let mut out = x.to_vec();
        let mut erasure = vec![0.0f64; n];
        let mut i = 0usize;
        while i < n {
            if !flagged[i] {
                i += 1;
                continue;
            }
            let start = i;
            while i < n && flagged[i] {
                i += 1;
            }
            let end = i;
            let run_len = end - start;
            if run_len <= MAX_INTERP_RUN
                && start > 0
                && end < n
                && x[start - 1].re.is_finite()
                && x[start - 1].im.is_finite()
                && x[end].re.is_finite()
                && x[end].im.is_finite()
            {
                let left = x[start - 1];
                let right = x[end];
                let denom = (run_len + 1) as f64;
                let frac = (run_len as f64) / (MAX_INTERP_RUN as f64);
                let sev = 0.15 * frac * frac;
                for k in 0..run_len {
                    let t = ((k + 1) as f64) / denom;
                    out[start + k] = left * (1.0 - t) + right * t;
                    erasure[start + k] = sev;
                }
            } else {
                for idx in start..end {
                    out[idx] = Complex64::new(0.0, 0.0);
                    erasure[idx] = 1.0;
                }
            }
        }
        return (out, (count as f64) / (n as f64), Some(erasure));
    }

    let rms = robust_rms_estimate(x);
    let thresh = cfg.threshold_sigma * rms;
    let mut out = x.to_vec();
    let mut erasure = vec![0.0f64; x.len()];
    let mut count = 0usize;
    for (idx, v) in out.iter_mut().enumerate() {
        let mag = v.norm();
        if !mag.is_finite() {
            count += 1;
            *v = Complex64::new(0.0, 0.0);
            erasure[idx] = 1.0;
        } else if mag > thresh {
            count += 1;
            match cfg.mode {
                BlankerMode::ZeroBlank | BlankerMode::InterpBlank => {
                    *v = Complex64::new(0.0, 0.0);
                    erasure[idx] = 1.0;
                }
                BlankerMode::SoftClip => {
                    let att = (thresh / mag).clamp(0.0, 1.0);
                    *v *= att;
                    erasure[idx] = 1.0 - att;
                }
            }
        }
    }
    let mask = if count > 0 { Some(erasure) } else { None };
    (out, (count as f64) / (x.len() as f64), mask)
}

/// Project baseband per-sample blanker erasure severities (`erasure_mask`, covering
/// `[mask_offset .. mask_offset + erasure_mask.len())` in the original 19.2 kHz baseband buffer)
/// onto per-symbol normalized excess interference-to-signal ratio (`excess_isr` in `[0.0, 1.0]`)
/// at the matched-filter sampling grid.
///
/// Accounts for optional SRO resampling (`anchor` + `rate_ratio`) and integrates each symbol's
/// RRC main-lobe energy window (`+/- 0.75 * sps` raised-cosine weighted). Untouched symbols
/// evaluate to `0.0` exact; fully zero-blanked symbols evaluate to `1.0` (signal lost).
#[allow(clippy::too_many_arguments)]
pub fn project_sample_erasures_to_excess_isr(
    erasure_mask: &[f64],
    mask_offset: usize,
    start_sample: f64,
    n_syms: usize,
    sps: usize,
    rate_ratio: f64,
    anchor: usize,
) -> Vec<f64> {
    let mut isr = vec![0.0f64; n_syms];
    if erasure_mask.is_empty()
        || sps == 0
        || n_syms == 0
        || !start_sample.is_finite()
        || !rate_ratio.is_finite()
        || rate_ratio <= 0.0
    {
        return isr;
    }
    let half_span = (0.75 * (sps as f64)).max(1.0);
    let mask_lo = mask_offset as f64;
    let mask_len = erasure_mask.len() as isize;
    for (i, slot) in isr.iter_mut().enumerate() {
        let bb_pos = (anchor as f64) + (start_sample + (i as f64) * (sps as f64)) * rate_ratio;
        let rel_pos = bb_pos - mask_lo;
        let full_lo = (rel_pos - half_span).ceil() as isize;
        let full_hi = (rel_pos + half_span).floor() as isize;
        if full_hi < 0 || full_lo >= mask_len || full_hi < full_lo {
            continue;
        }
        let mut w_sum = 0.0f64;
        let mut e_sum = 0.0f64;
        for idx in full_lo..=full_hi {
            let d = (idx as f64 - rel_pos) / half_span;
            if d.abs() >= 1.0 {
                continue;
            }
            let c = (0.5 * std::f64::consts::PI * d).cos();
            let w = c * c;
            w_sum += w;
            if idx >= 0 && idx < mask_len {
                let e = erasure_mask[idx as usize];
                if e.is_finite() && e > 0.0 {
                    e_sum += w * e.min(1.0);
                }
            }
        }
        if w_sum > 1e-12 && e_sum > 0.0 {
            *slot = (e_sum / w_sum).clamp(0.0, 1.0);
        }
    }
    isr
}

/// Local-block-only pre-acquisition QRN blanker for silence-padded captures when initial preamble
/// sync fails. Only touches 1024-sample blocks whose own local excess kurtosis exceeds `6.0`, so
/// leading/trailing silence can never inflate kurtosis or clip clean burst samples.
pub fn apply_pre_acq_qrn_blanker(x: &[Complex64], cfg: &BlankerConfig) -> (Vec<Complex64>, bool) {
    if !cfg.enabled || x.len() < 256 {
        return (x.to_vec(), false);
    }
    // Find the peak block robust RMS across the capture so silence-to-burst transition blocks
    // (where >50% of the 1024-sample window is digital zero, inflating kurtosis while median -> 0)
    // are never mistaken for QRN and can never clip a burst's leading/trailing edge.
    let mut max_blk_rms = 0.0f64;
    let mut off0 = 0usize;
    while off0 < x.len() {
        let end0 = (off0 + LOCAL_BLANKER_WIN).min(x.len());
        let blk = &x[off0..end0];
        if blk.len() >= 256 {
            let r = robust_rms_estimate(blk);
            if r > max_blk_rms {
                max_blk_rms = r;
            }
        }
        off0 = end0;
    }
    let min_active_rms = (0.15 * max_blk_rms).max(1e-9);

    let local_gate = (cfg.kurtosis_gate + 3.5).max(6.0);
    let mut out = x.to_vec();
    let mut any_blanked = false;
    let mut off = 0usize;
    while off < x.len() {
        let end = (off + LOCAL_BLANKER_WIN).min(x.len());
        let blk = &x[off..end];
        if blk.len() >= 256
            && robust_rms_estimate(blk) >= min_active_rms
            && complex_excess_kurtosis(blk) >= local_gate
        {
            let local_cfg = BlankerConfig {
                enabled: true,
                mode: BlankerMode::InterpBlank,
                threshold_sigma: cfg.threshold_sigma,
                adaptive_kurtosis: false,
                kurtosis_gate: cfg.kurtosis_gate,
                llr_clip: cfg.llr_clip,
            };
            let (cleaned, frac) = apply_qrn_blanker(blk, &local_cfg);
            if frac > 0.0 {
                out[off..end].copy_from_slice(&cleaned);
                any_blanked = true;
            }
        }
        off = end;
    }
    (out, any_blanked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    #[test]
    fn kurtosis_gate_bypasses_constant_modulus_signal() {
        // Constant-modulus complex tone has excess kurtosis = -1.0 (< 2.5 gate)
        let sig: Vec<Complex64> = (0..1024)
            .map(|i| {
                let ang = 2.0 * PI * 0.07 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        assert!(complex_excess_kurtosis(&sig) < 0.0);
        let cfg = BlankerConfig::default();
        let (out, frac) = apply_qrn_blanker(&sig, &cfg);
        assert_eq!(frac, 0.0);
        assert_eq!(out, sig);
    }

    #[test]
    fn impulsive_qrn_triggers_soft_clip_and_zero_blank() {
        let mut sig: Vec<Complex64> = (0..2048)
            .map(|i| {
                let ang = 2.0 * PI * 0.03 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        // Inject 6 huge QRN spikes (~30x amplitude)
        for &idx in &[100usize, 400, 700, 1100, 1500, 1900] {
            sig[idx] = Complex64::new(30.0, -25.0);
        }
        assert!(complex_excess_kurtosis(&sig) > 10.0);
        // Robust RMS should ignore the 6 outliers and stay near 1/sqrt(ln 2)
        let rms = robust_rms_estimate(&sig);
        assert!((rms - 1.0 / 0.832_554_611_157_697_7).abs() < 0.05);

        let cfg_clip = BlankerConfig {
            mode: BlankerMode::SoftClip,
            ..BlankerConfig::default()
        };
        let (clipped, frac_c) = apply_qrn_blanker(&sig, &cfg_clip);
        assert!(frac_c > 0.0 && frac_c < 0.01);
        let thresh = cfg_clip.threshold_sigma * rms;
        assert!((clipped[100].norm() - thresh).abs() < 1e-9);
        // Phase preserved by soft clipper
        assert!((clipped[100].arg() - sig[100].arg()).abs() < 1e-12);

        let cfg_zero = BlankerConfig {
            mode: BlankerMode::ZeroBlank,
            ..BlankerConfig::default()
        };
        let (blanked, frac_z) = apply_qrn_blanker(&sig, &cfg_zero);
        assert_eq!(frac_z, frac_c);
        assert_eq!(blanked[100], Complex64::new(0.0, 0.0));

        // Default InterpBlank linearly interpolates isolated spikes with far lower residual error
        let (interp, frac_i) = apply_qrn_blanker(&sig, &BlankerConfig::default());
        assert_eq!(frac_i, frac_c);
        let expected_mid = (sig[99] + sig[101]) * 0.5;
        assert!((interp[100] - expected_mid).norm() < 1e-12);
    }

    #[test]
    fn interp_blank_zeroes_long_crashes_and_pre_acq_ignores_silence_padding() {
        let mut sig = vec![Complex64::new(0.0, 0.0); 4096];
        for (i, slot) in sig.iter_mut().enumerate().skip(1500).take(1000) {
            let ang = 2.0 * PI * 0.02 * (i as f64);
            *slot = Complex64::new(ang.cos(), ang.sin());
        }
        // Silence-padded clean burst must not be touched by pre-acq blanker
        let (pre_clean, fired) = apply_pre_acq_qrn_blanker(&sig, &BlankerConfig::default());
        assert!(!fired);
        assert_eq!(pre_clean, sig);

        // Long 6-sample lightning crash inside active region is zero-blanked
        let mut active: Vec<Complex64> = (0..2048)
            .map(|i| {
                let ang = 2.0 * PI * 0.02 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        for slot in &mut active[500..506] {
            *slot = Complex64::new(25.0, 25.0);
        }
        let (cleaned, frac) = apply_qrn_blanker(&active, &BlankerConfig::default());
        assert!(frac > 0.0);
        for v in &cleaned[500..506] {
            assert_eq!(*v, Complex64::new(0.0, 0.0));
        }
    }

    #[test]
    fn blanker_handles_nan_and_empty_inputs_cleanly() {
        assert_eq!(robust_rms_estimate(&[]), 1e-12);
        assert_eq!(complex_excess_kurtosis(&[]), 0.0);
        let nans = vec![Complex64::new(f64::NAN, f64::NAN); 64];
        assert_eq!(robust_rms_estimate(&nans), 1e-12);
        for mode in [BlankerMode::InterpBlank, BlankerMode::SoftClip, BlankerMode::ZeroBlank] {
            let cfg = BlankerConfig {
                mode,
                ..BlankerConfig::default()
            };
            let (out, frac) = apply_qrn_blanker(&nans, &cfg);
            assert_eq!(frac, 1.0);
            assert!(out.iter().all(|v| v.re == 0.0 && v.im == 0.0));
        }
    }

    #[test]
    fn qrn_erasure_mask_and_symbol_projection_track_crashes_and_sro() {
        // 1. Clean signal produces None erasure mask (zero overhead path).
        let clean: Vec<Complex64> = (0..2048)
            .map(|i| {
                let ang = 2.0 * PI * 0.02 * (i as f64);
                Complex64::new(ang.cos(), ang.sin())
            })
            .collect();
        let (_, frac0, mask0) = apply_qrn_blanker_with_erasure(&clean, &BlankerConfig::default());
        assert_eq!(frac0, 0.0);
        assert!(mask0.is_none());

        // 2. Single interpolated spike gets small partial severity; 8-sample zero-blanked crash gets 1.0.
        let mut crashed = clean;
        crashed[200] = Complex64::new(30.0, 0.0);
        for s in &mut crashed[800..808] {
            *s = Complex64::new(30.0, -30.0);
        }
        let (out, frac, mask_opt) =
            apply_qrn_blanker_with_erasure(&crashed, &BlankerConfig::default());
        assert!(frac > 0.0);
        let mask = mask_opt.expect("expected erasure mask on QRN signal");
        assert_eq!(mask.len(), crashed.len());
        assert_eq!(mask[50], 0.0);
        assert!(mask[200] > 0.0 && mask[200] < 0.05, "1-sample interp severity={}", mask[200]);
        for idx in 800..808 {
            assert_eq!(out[idx], Complex64::new(0.0, 0.0));
            assert_eq!(mask[idx], 1.0);
        }

        // 3. Project onto symbols at sps=8: symbol 100 (sample 800..808) gets high excess_isr,
        //    untouched symbols stay exact 0.0, and SRO anchor/rate_ratio shifts projection accurately.
        let isr = project_sample_erasures_to_excess_isr(&mask, 0, 4.0, 200, 8, 1.0, 0);
        assert_eq!(isr[5], 0.0);
        assert!(isr[100] > 0.85, "expected zero-blanked symbol ISR > 0.85, got {}", isr[100]);
        assert!(isr[25] > 0.0 && isr[25] < 0.05, "expected 1-sample interp symbol ISR < 0.05, got {}", isr[25]);

        // With anchor=96, start_sample=4.0, rate_ratio=1.0, symbol 88 lands at bb_pos=804 (crash center).
        let isr_sro = project_sample_erasures_to_excess_isr(&mask, 0, 4.0, 200, 8, 1.0, 96);
        assert!(isr_sro[88] > 0.85, "expected SRO-shifted crash center ISR > 0.85, got {}", isr_sro[88]);
        assert_eq!(isr_sro[100], 0.0);

        // Non-zero mask_offset + non-unit SRO rate_ratio (+250 ppm):
        // mask_offset=500 puts the crash at indices 300..308 of a shifted slice.
        let shifted = &mask[500..1500];
        let rr = 1.0 + 250e-6;
        // Choose symbol i=38 at start_sample=0, anchor=500: bb_pos = 500 + 38*8*1.00025 = 804.076 -> crash center!
        let isr_shift = project_sample_erasures_to_excess_isr(shifted, 500, 0.0, 100, 8, rr, 500);
        assert!(isr_shift[38] > 0.85, "expected shifted+SRO crash center ISR > 0.85, got {}", isr_shift[38]);
        assert_eq!(isr_shift[10], 0.0);

        // NaN / non-positive rate_ratio returns clean zeros without hanging.
        assert_eq!(
            project_sample_erasures_to_excess_isr(&mask, 0, f64::NAN, 16, 8, 1.0, 0),
            vec![0.0; 16]
        );
        assert_eq!(
            project_sample_erasures_to_excess_isr(&mask, 0, 0.0, 16, 8, 0.0, 0),
            vec![0.0; 16]
        );
    }
}
