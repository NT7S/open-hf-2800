"""Asynchronous self-synchronizing ZC preamble detector, CFO estimator, and UW-based SRO tracker.

Requires zero UTC/GPS wall-clock synchronization:
  1. 2D delay-frequency matched filter on a length-256 CAZAC Zadoff-Chu preamble (+24.1 dB gain)
     captures arbitrary burst arrival time and VFO CFO up to +-250 Hz down to -10..-12 dB SNR.
  2. Oversampled parabolic refinement locks fractional sample timing & earliest multipath arrival.
  3. Periodic Unique Word correlation tracks residual fine CFO (<0.05 Hz) and soundcard
     Sample-Rate Offset (SRO up to +-100 ppm).
"""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import math
from pathlib import Path
import sys
import numpy as np

# Ensure sim/ package is importable for shared RRC & ZC primitives
_REPO_ROOT = Path(__file__).resolve().parents[2]
_SIM_DIR = _REPO_ROOT / "sim"
if str(_SIM_DIR) not in sys.path:
    sys.path.insert(0, str(_SIM_DIR))

from open_hf_sim.filters import design_rrc_taps, rrc_upsample_filter
from open_hf_sim.waveforms.uw_sc_fde import zadoff_chu_sequence
from .audio_io import BASEBAND_FS_HZ, _kaiser_lpf, resample_fractional_sro


WIDE_PREAMBLE_LEN = 256  # 106.7 ms at 2400 baud (+24.1 dB coherent gain)
NARROW_PREAMBLE_LEN = 256  # 640.0 ms at 400 baud (+24.1 dB gain + 7.9 dB narrowband gain)
WIDE_PREAMBLE_ROOT = 11
NARROW_PREAMBLE_ROOT = 7


@dataclass(frozen=True)
class SyncAcquisition:
    """Output of asynchronous preamble acquisition."""

    detected: bool
    metric_z: float  # Normalized CFAR detection statistic (~Exp(1) under noise)
    threshold_z: float
    cfo_hz: float  # Estimated carrier frequency offset (Hz)
    start_sample_bb: float  # Exact fractional sample index in 19.2 kHz baseband where preamble[0] sits
    payload_start_sample_bb: float  # Exact fractional sample index where first post-preamble symbol sits
    narrow_mode: bool
    corr_profile: np.ndarray  # Normalized 1D correlation profile around peak (for diagnostic plot)
    corr_time_ms: np.ndarray


@dataclass(frozen=True)
class TrackingEstimate:
    """Fine CFO and Sample-Rate Offset (SRO) measured from periodic Unique Words."""

    fine_cfo_hz: float
    sro_ppm: float
    uw_snr_db: float
    uw_peaks_offset_sym: np.ndarray


@lru_cache(maxsize=4)
def get_preamble_symbols(narrow_mode: bool = False) -> np.ndarray:
    """Return constant-amplitude dual-chirp CAZAC preamble [ZC(N/2, +r), ZC(N/2, -r)].

    Pairing opposite-slope Zadoff-Chu halves preserves 0 dB PAPR and full +24.1 dB coherent gain
    while turning the ZC delay-Doppler ambiguity ridge into a unique thumbtack peak at (t=0, f=0).
    """
    if narrow_mode:
        half = NARROW_PREAMBLE_LEN // 2
        z_up = zadoff_chu_sequence(half, root=NARROW_PREAMBLE_ROOT)
        return np.concatenate([z_up, np.conj(z_up)])
    half = WIDE_PREAMBLE_LEN // 2
    z_up = zadoff_chu_sequence(half, root=WIDE_PREAMBLE_ROOT)
    return np.concatenate([z_up, np.conj(z_up)])


def _parabolic_peak_offset(y_m1: float, y_0: float, y_p1: float) -> float:
    """Sub-bin parabolic interpolation offset in [-0.5, +0.5] around peak index 0."""
    denom = y_m1 - 2.0 * y_0 + y_p1
    if abs(denom) < 1e-18:
        return 0.0
    delta = 0.5 * (y_m1 - y_p1) / denom
    return float(np.clip(delta, -0.5, 0.5))


def _fast_matched_filter_bb(rx_bb: np.ndarray, sps: int, alpha: float, span_symbols: int = 24) -> np.ndarray:
    """Apply unit-energy RRC matched filter at full 19.2 kHz baseband rate ('same' centered alignment)."""
    h = design_rrc_taps(sps, alpha, span_symbols)
    nx = len(rx_bb)
    nh = len(h)
    out_len = nx + nh - 1
    n_fft = 1 << (out_len - 1).bit_length()
    mf = np.fft.ifft(np.fft.fft(rx_bb, n=n_fft) * np.fft.fft(h, n=n_fft))[:out_len]
    half = (nh - 1) // 2
    return mf[half : half + nx] / math.sqrt(float(sps))


@lru_cache(maxsize=16)
def _cached_decim_lpf(cutoff_norm: float, n_taps: int, beta: float) -> np.ndarray:
    """Cached linear-phase Kaiser FIR anti-aliasing / adjacent-slot channel filter (>85 dB stopband)."""
    return _kaiser_lpf(cutoff_norm, n_taps=n_taps, beta=beta)


def acquire_preamble(
    rx_bb: np.ndarray,
    fs_hz: float = BASEBAND_FS_HZ,
    narrow_mode: bool = False,
    max_cfo_hz: float = 250.0,
    threshold_z: float = 19.5,
) -> SyncAcquisition:
    """Asynchronous 2D delay-frequency matched-filter acquisition of the ZC preamble.

    Args:
        rx_bb: complex128 baseband signal at fs_hz (19.2 kHz), arbitrary arrival time & CFO.
        narrow_mode: False for Wide (2400 baud), True for Narrow (400 baud).
        max_cfo_hz: symmetric CFO search range [-max_cfo_hz, +max_cfo_hz].
        threshold_z: CFAR detection threshold on normalized Z statistic (19.5 => Pfa < 1e-4).
    """
    sig = np.asarray(rx_bb, dtype=np.complex128)
    baud = 400.0 if narrow_mode else 2400.0
    alpha = 0.18 if narrow_mode else 0.15
    sps = int(round(fs_hz / baud))
    pre_syms = get_preamble_symbols(narrow_mode)
    n_pre = len(pre_syms)

    # Decimate to 2x symbol rate (4800 Hz wide / 800 Hz narrow) for fast 2D FFT search
    # Pre-filter softly so out-of-band noise beyond +-1.6 kHz (or +-400 Hz) doesn't dilute CFAR energy
    decim = sps // 2
    fs_2x = fs_hz / float(decim)
    # Build 2x-oversampled RRC-shaped preamble template
    pre_2x = rrc_upsample_filter(pre_syms, sps=2, alpha=alpha, span_symbols=12)
    trim = 12 * 2
    pre_2x = pre_2x[trim:-trim]  # exact length 2 * n_pre
    L_2x = len(pre_2x)
    e_pre = float(np.sum(pre_2x.real ** 2 + pre_2x.imag ** 2))

    # Decimate RX cleanly via FFT brick-wall anti-aliasing filter at fs_2x / 2
    n_in = len(sig)
    n_2x = n_in // decim
    if n_2x < L_2x + 4:
        return SyncAcquisition(False, 0.0, threshold_z, 0.0, 0.0, 0.0, narrow_mode, np.zeros(1), np.zeros(1))

    # Anti-aliasing & adjacent-slot rejection via linear-phase Kaiser FIR (>85-90 dB stopband)
    # Prevents rectangular-FFT spectral leakage from loud adjacent 500 Hz slots false-triggering empty slots!
    bw_keep = min(0.45 * fs_2x, (0.55 if narrow_mode else 0.60) * baud + max_cfo_hz + (0.0 if narrow_mode else 150.0))
    n_taps_lp = 257 if narrow_mode else 65
    beta_lp = 9.0 if narrow_mode else 8.0
    h_lp = _cached_decim_lpf(round(bw_keep / fs_hz, 6), n_taps_lp, beta_lp)
    out_len = n_in + n_taps_lp - 1
    n_fft_in = 1 << (out_len - 1).bit_length()
    sig_lp = np.fft.ifft(np.fft.fft(sig, n=n_fft_in) * np.fft.fft(h_lp, n=n_fft_in))[:out_len]
    half_lp = (n_taps_lp - 1) // 2
    sig_lp = sig_lp[half_lp : half_lp + n_in]
    rx_2x = sig_lp[::decim][:n_2x]

    # Sliding signal energy over window L_2x for exact CFAR normalization.
    # Floor at -60 dB of mean capture energy so exact digital-zero silence padding never blows up 0/0.
    pwr_2x = rx_2x.real ** 2 + rx_2x.imag ** 2
    csum = np.concatenate([[0.0], np.cumsum(pwr_2x)])
    valid_len = n_2x - L_2x + 1
    e_floor = max(1e-12, 1e-6 * float(np.mean(pwr_2x)) * float(L_2x))
    win_energy = np.maximum(csum[L_2x : L_2x + valid_len] - csum[:valid_len], e_floor)

    # Effective independent complex degrees of freedom in L_2x samples after anti-aliasing LPF:
    # Under white complex noise bandlimited to 2*bw_keep inside fs_2x, E[|corr|^2] = N0 * (e_pre / 2) * ...
    # Actually measure exact empirical noise-floor scale directly from median of |corr|^2 / win_energy?
    # Even better: theoretical exact ratio for unit-power template correlated with bandlimited noise:
    # E[|sum r[n+k] p*[k]|^2] = (E_r / L_2x) * (fs_2x / (2 * bw_keep)) * e_pre (noise PSD boosted by fs_2x / 2*bw_keep inside band!)
    # Check: if bw_keep == fs_2x / 2 (white), factor = 1.0, and E[|c|^2] = (E_r / L_2x) * e_pre => Z = L_2x * |c|^2 / (E_r * e_pre) ~ Exp(1)!
    # Wait: with RRC template (BW = Rs) vs noise filtered to 2*bw_keep:
    # Noise power in rx_2x is N0 * (2 * bw_keep), so E_r = L_2x * N0 * (2 * bw_keep).
    # Template captures N0 * e_pre * (1/2) ... wait: sum |p[k]|^2 = e_pre, and matched filter output variance for white N0 is N0 * fs_2x * (e_pre / fs_2x) = N0 * e_pre!
    # Check: E[|sum w[k] p*[k]|^2] where Var(w[k]) = N0 * fs_2x (white) is N0 * fs_2x * e_pre.
    # For bandlimited noise with same N0 inside +-bw_keep, Var(w_lp[k]) = N0 * 2 * bw_keep,
    # while template p[k] lies ENTIRELY inside +-bw_keep, so E[|sum w_lp[k] p*[k]|^2] is STILL N0 * fs_2x * e_pre!
    # Therefore E[|c|^2] / (E_r * e_pre) = (N0 * fs_2x * e_pre) / (L_2x * N0 * 2 * bw_keep * e_pre) = fs_2x / (2 * bw_keep * L_2x)!
    # So Z = (2 * bw_keep / fs_2x) * L_2x * |c|^2 / (E_r * e_pre) has EXACT mean 1.0 under H0!
    norm_factor = (2.0 * bw_keep / fs_2x) * float(L_2x) / max(e_pre, 1e-18)

    # 2D FFT delay-frequency bank
    n_fft = 1 << int(math.ceil(math.log2(n_2x + L_2x)))
    df_fft = fs_2x / float(n_fft)
    # Frequency step <= 0.35 / T_preamble (guarantees < 1.2 dB scalloping loss)
    t_pre = n_pre / baud
    step_hz = max(df_fft, min(3.5, 0.35 / t_pre))
    step_bins = max(1, int(round(step_hz / df_fft)))
    max_bins = int(math.ceil(max_cfo_hz / df_fft))
    bin_shifts = np.arange(-max_bins, max_bins + 1, step_bins, dtype=np.int32)

    RX_F = np.fft.fft(rx_2x, n=n_fft)
    PRE_F = np.fft.fft(pre_2x, n=n_fft)

    best_z = -1.0
    best_idx_2x = 0
    best_cfo_coarse = 0.0
    best_profile = np.zeros(valid_len, dtype=np.float64)

    for b_sh in bin_shifts:
        # Shifting template in frequency by +b_sh matches RX shifted by +b_sh * df_fft
        corr = np.fft.ifft(RX_F * np.conj(np.roll(PRE_F, int(b_sh))))[:valid_len]
        z_curve = norm_factor * (corr.real ** 2 + corr.imag ** 2) / win_energy
        idx_max = int(np.argmax(z_curve))
        val_max = float(z_curve[idx_max])
        if val_max > best_z:
            best_z = val_max
            best_idx_2x = idx_max
            best_cfo_coarse = float(b_sh) * df_fft
            best_profile = z_curve

    # Diagnostic profile window (+-120 ms around peak)
    win_half = min(valid_len // 2, int(round(0.12 * fs_2x)))
    p_lo = max(0, best_idx_2x - win_half)
    p_hi = min(valid_len, best_idx_2x + win_half + 1)
    prof_slice = best_profile[p_lo:p_hi]
    prof_ms = (np.arange(p_lo, p_hi, dtype=np.float64) - best_idx_2x) * (1000.0 / fs_2x)

    if best_z < threshold_z:
        return SyncAcquisition(
            detected=False,
            metric_z=best_z,
            threshold_z=threshold_z,
            cfo_hz=best_cfo_coarse,
            start_sample_bb=float(best_idx_2x * decim),
            payload_start_sample_bb=float(best_idx_2x * decim + n_pre * sps),
            narrow_mode=narrow_mode,
            corr_profile=prof_slice,
            corr_time_ms=prof_ms,
        )

    # --- Stage 2: Fine CFO refinement around best_cfo_coarse (+- step_hz in 15 steps) ---
    seg_2x = rx_2x[best_idx_2x : best_idx_2x + L_2x]
    t_seg = np.arange(L_2x, dtype=np.float64) / fs_2x
    fine_grid = np.linspace(best_cfo_coarse - 1.5 * step_hz, best_cfo_coarse + 1.5 * step_hz, 17)
    fine_scores = np.empty(len(fine_grid), dtype=np.float64)
    for idx_f, f_cand in enumerate(fine_grid):
        derot = seg_2x * np.exp(-2j * np.pi * f_cand * t_seg)
        c_val = np.vdot(pre_2x, derot)
        fine_scores[idx_f] = float(abs(c_val) ** 2)
    f_best_i = int(np.argmax(fine_scores))
    cfo_refined = float(fine_grid[f_best_i])
    if 0 < f_best_i < len(fine_grid) - 1:
        df_fine = float(fine_grid[1] - fine_grid[0])
        cfo_refined += _parabolic_peak_offset(
            fine_scores[f_best_i - 1], fine_scores[f_best_i], fine_scores[f_best_i + 1]
        ) * df_fine

    # --- Stage 3: Full-rate (19.2 kHz) fractional sample timing & earliest multipath lock ---
    # Strip refined coarse CFO from a local window around best_idx_2x * decim
    coarse_samp = best_idx_2x * decim
    search_rad = max(24, 14 * sps)  # +-14 symbols covers > 5 ms multipath + edge margin
    win_lo = max(0, coarse_samp - search_rad)
    win_hi = min(n_in, coarse_samp + (n_pre + 16) * sps + search_rad)
    local_bb = sig[win_lo:win_hi]
    t_loc = np.arange(len(local_bb), dtype=np.float64) / fs_hz
    local_derot = local_bb * np.exp(-2j * np.pi * cfo_refined * t_loc)

    # Full-rate matched RRC filter -> correlate at every sample offset against symbol-spaced pre_syms
    mf_loc = _fast_matched_filter_bb(local_derot, sps=sps, alpha=alpha, span_symbols=24)
    # Build sparse upsampled template of pre_syms (nonzero every `sps` samples)
    tmpl_len = (n_pre - 1) * sps + 1
    tmpl = np.zeros(tmpl_len, dtype=np.complex128)
    tmpl[::sps] = pre_syms

    n_valid_loc = len(mf_loc) - tmpl_len + 1
    if n_valid_loc <= 4:
        start_exact = float(coarse_samp)
    else:
        n_fft_loc = 1 << int(math.ceil(math.log2(len(mf_loc) + tmpl_len)))
        c_loc = np.fft.ifft(np.fft.fft(mf_loc, n=n_fft_loc) * np.conj(np.fft.fft(tmpl, n=n_fft_loc)))[:n_valid_loc]
        mag2 = c_loc.real ** 2 + c_loc.imag ** 2
        pk_max = int(np.argmax(mag2))
        val_max = float(mag2[pk_max])

        # Earliest-path selection for multipath channels (so delayed 2nd path never tricks us into
        # locking onto lag +10 instead of lag 0!): find local peaks within [pk_max - 12*sps .. pk_max]
        # that exceed 22% of val_max (i.e. within -6.5 dB of strongest path, since Watterson paths are equal power)
        earl_lo = max(1, pk_max - 12 * sps)
        chosen = pk_max
        for idx_c in range(earl_lo, pk_max + 1):
            if mag2[idx_c] >= 0.22 * val_max and mag2[idx_c] >= mag2[idx_c - 1] and mag2[idx_c] >= mag2[min(idx_c + 1, n_valid_loc - 1)]:
                chosen = idx_c
                break

        frac_off = 0.0
        if 0 < chosen < n_valid_loc - 1:
            frac_off = _parabolic_peak_offset(
                math.sqrt(mag2[chosen - 1]), math.sqrt(mag2[chosen]), math.sqrt(mag2[chosen + 1])
            )
        start_exact = float(win_lo + chosen) + frac_off

    payload_start = start_exact + float(n_pre * sps)
    return SyncAcquisition(
        detected=True,
        metric_z=best_z,
        threshold_z=threshold_z,
        cfo_hz=cfo_refined,
        start_sample_bb=start_exact,
        payload_start_sample_bb=payload_start,
        narrow_mode=narrow_mode,
        corr_profile=prof_slice,
        corr_time_ms=prof_ms,
    )


def track_fine_cfo_and_sro_from_uws(
    rx_bb_derot: np.ndarray,
    payload_start_sample: float,
    n_total_blocks: int,
    n_data: int,
    n_uw: int,
    baud: float,
    alpha: float,
    fs_hz: float = BASEBAND_FS_HZ,
    zc_root: int = 5,
) -> TrackingEstimate:
    """Measure residual fine CFO (<0.05 Hz) and Sample-Rate Offset (SRO in ppm) across periodic UWs.

    Inspects all (n_total_blocks + 1) UW positions in the full-rate matched-filtered baseband stream.
    """
    sps = int(round(fs_hz / baud))
    n_block = n_data + n_uw
    uw = zadoff_chu_sequence(n_uw, root=zc_root)
    mf = _fast_matched_filter_bb(rx_bb_derot, sps=sps, alpha=alpha, span_symbols=24)

    n_uws = n_total_blocks + 1
    search_half = max(6, int(round(1.5 * sps)))  # Search +-1.5 symbols around nominal UW slot
    uw_peaks_samp = np.empty(n_uws, dtype=np.float64)
    uw_corrs = np.empty(n_uws, dtype=np.complex128)
    uw_weights = np.empty(n_uws, dtype=np.float64)

    offsets = np.arange(n_uw, dtype=np.int64) * sps
    for k in range(n_uws):
        nom = int(round(payload_start_sample + k * n_block * sps))
        best_m2 = -1.0
        best_c = 0.0 + 0.0j
        best_sh = 0
        sh_vals = np.arange(-search_half, search_half + 1, dtype=np.int64)
        mags = np.zeros(len(sh_vals), dtype=np.float64)
        for i_s, sh in enumerate(sh_vals):
            idx = nom + sh + offsets
            if idx[0] < 0 or idx[-1] >= len(mf):
                continue
            c = complex(np.vdot(uw, mf[idx]))
            m2 = c.real * c.real + c.imag * c.imag
            mags[i_s] = math.sqrt(m2)
            if m2 > best_m2:
                best_m2 = m2
                best_c = c
                best_sh = i_s

        frac = 0.0
        if 0 < best_sh < len(sh_vals) - 1:
            frac = _parabolic_peak_offset(mags[best_sh - 1], mags[best_sh], mags[best_sh + 1])
        uw_peaks_samp[k] = float(nom + sh_vals[best_sh]) + frac - (payload_start_sample + k * n_block * sps)
        uw_corrs[k] = best_c
        uw_weights[k] = max(best_m2, 1e-12)

    # Fine CFO from weighted adjacent UW phase advance (unambiguous up to +-baud / (2 * n_block) = +-9.4 Hz)
    adj = np.conj(uw_corrs[:-1]) * uw_corrs[1:]
    mean_adj = complex(np.sum(adj))
    dt_block = float(n_block) / baud
    fine_cfo = math.atan2(mean_adj.imag, mean_adj.real) / (2.0 * math.pi * dt_block)

    # SRO from weighted linear regression of fractional peak drift across UWs
    if n_uws >= 3:
        k_arr = np.arange(n_uws, dtype=np.float64)
        w = uw_weights / max(float(np.sum(uw_weights)), 1e-18)
        k_bar = float(np.sum(w * k_arr))
        y_bar = float(np.sum(w * uw_peaks_samp))
        dk = k_arr - k_bar
        denom = float(np.sum(w * dk * dk))
        slope_samp_per_blk = float(np.sum(w * dk * (uw_peaks_samp - y_bar))) / max(denom, 1e-12)
        # Positive slope means UW arrives later and later => RX clock is running FAST by +sro_ppm
        sro_ppm = (slope_samp_per_blk / float(n_block * sps)) * 1e6
        # Guard against noise-induced wild SRO estimates at very low SNR
        sro_ppm = float(np.clip(sro_ppm, -250.0, 250.0))
    else:
        sro_ppm = 0.0

    # Rough UW SNR estimate from correlation peak vs local power
    sig_pwr = float(np.mean(uw_weights)) / (float(n_uw) ** 2)
    tot_pwr = max(float(np.mean(mf.real ** 2 + mf.imag ** 2)), 1e-12)
    snr_lin = max(sig_pwr / max(tot_pwr - sig_pwr, 1e-6), 1e-3)
    uw_snr_db = 10.0 * math.log10(snr_lin)

    return TrackingEstimate(
        fine_cfo_hz=fine_cfo,
        sro_ppm=sro_ppm,
        uw_snr_db=uw_snr_db,
        uw_peaks_offset_sym=uw_peaks_samp / float(sps),
    )
