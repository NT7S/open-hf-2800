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
from open_hf_sim.l1_tables import (
    NARROW_PREAMBLE_LEN,
    WIDE_PREAMBLE_LEN,
    lfsr_preamble_symbols,
)
from open_hf_sim.waveforms.uw_sc_fde import _uw_toeplitz_matrix, zadoff_chu_sequence
from .audio_io import BASEBAND_FS_HZ, _kaiser_lpf, resample_fractional_sro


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
    uw_coherence: float = 1.0


@lru_cache(maxsize=4)
def get_preamble_symbols(narrow_mode: bool = False) -> np.ndarray:
    """Return 256-symbol constant-modulus pi/2-BPSK LFSR m-sequence thumbtack preamble (L1 v2).

    Distinct primitive degree-8 LFSR polynomials for wide (0x11D) and narrow (0x171) give full
    +24.1 dB coherent gain on AWGN and eliminate Zadoff-Chu delay-Doppler ambiguity ridges under
    fast 3 Hz NVIS fading (#10), with zero NumPy RNG dependence (#9).
    """
    return lfsr_preamble_symbols(narrow_mode)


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


@lru_cache(maxsize=32)
def _cached_decim_lpf_fft(cutoff_norm: float, n_taps: int, beta: float, n_fft_in: int) -> tuple[np.ndarray, float]:
    """Cached complex64 FFT of the Kaiser decimation LPF and its ENBW ratio sum(h^2)/sum(h)^2."""
    h_lp = _cached_decim_lpf(cutoff_norm, n_taps, beta)
    enbw_ratio = float(np.sum(h_lp ** 2)) / max(float(np.sum(h_lp)) ** 2, 1e-18)
    h_fft = np.fft.fft(h_lp, n=n_fft_in).astype(np.complex64)
    h_fft.setflags(write=False)
    return h_fft, enbw_ratio


@lru_cache(maxsize=4)
def _cached_preamble_2x(narrow_mode: bool) -> tuple[np.ndarray, float]:
    """Cached 2x-oversampled RRC-shaped preamble template and its energy."""
    alpha = 0.18 if narrow_mode else 0.15
    pre_syms = get_preamble_symbols(narrow_mode)
    pre_2x = rrc_upsample_filter(pre_syms, sps=2, alpha=alpha, span_symbols=12)
    trim = 12 * 2
    pre_2x = pre_2x[trim:-trim].copy()  # exact length 2 * n_pre
    pre_2x.setflags(write=False)
    e_pre = float(np.sum(pre_2x.real ** 2 + pre_2x.imag ** 2))
    return pre_2x, e_pre


@lru_cache(maxsize=16)
def _cached_preamble_fft_c64(narrow_mode: bool, n_fft: int) -> np.ndarray:
    """Cached doubled conj(FFT(pre_2x)) in complex64 for zero-roll batched frequency-shift correlation."""
    pre_2x, _ = _cached_preamble_2x(narrow_mode)
    pf_conj = np.conj(np.fft.fft(pre_2x, n=n_fft)).astype(np.complex64)
    doubled = np.concatenate([pf_conj, pf_conj])
    doubled.setflags(write=False)
    return doubled


@lru_cache(maxsize=16)
def _cached_seg_ffts_c64(narrow_mode: bool, n_fft: int, n_segs: int = 4) -> tuple[tuple[np.ndarray, ...], tuple[float, ...]]:
    """Cached doubled conj(FFT(seg)) arrays in complex64 and energies for segmented fading fallback."""
    pre_2x, _ = _cached_preamble_2x(narrow_mode)
    seg_len = len(pre_2x) // n_segs
    segs_doubled: list[np.ndarray] = []
    segs_e: list[float] = []
    for s in range(n_segs):
        seg = pre_2x[s * seg_len : (s + 1) * seg_len]
        sf_conj = np.conj(np.fft.fft(seg, n=n_fft)).astype(np.complex64)
        doubled = np.concatenate([sf_conj, sf_conj])
        doubled.setflags(write=False)
        segs_doubled.append(doubled)
        segs_e.append(max(float(np.sum(seg.real ** 2 + seg.imag ** 2)), 1e-18))
    return tuple(segs_doubled), tuple(segs_e)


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
    pre_2x, e_pre = _cached_preamble_2x(narrow_mode)
    L_2x = len(pre_2x)

    # Decimate RX cleanly via FFT brick-wall anti-aliasing filter at fs_2x / 2
    n_in = len(sig)
    n_2x = n_in // decim
    if n_2x < L_2x + 4:
        return SyncAcquisition(False, 0.0, threshold_z, 0.0, 0.0, 0.0, narrow_mode, np.zeros(1), np.zeros(1))

    # Anti-aliasing & adjacent-slot rejection via linear-phase Kaiser FIR (>90 dB stopband before fs_2x/2)
    # Prevents loud adjacent 500 Hz slots (e.g. 1500 Hz aliasing at 750 Hz into 2250 Hz's 800 Hz fs_2x) from ghost-triggering!
    bw_keep = min((0.41 if narrow_mode else 0.45) * fs_2x, (0.55 if narrow_mode else 0.60) * baud + max_cfo_hz + (0.0 if narrow_mode else 150.0))
    n_taps_lp = 513 if narrow_mode else 65
    beta_lp = 9.0 if narrow_mode else 8.0
    out_len = n_in + n_taps_lp - 1
    n_fft_in = 1 << (out_len - 1).bit_length()
    h_lp_fft, enbw_ratio = _cached_decim_lpf_fft(round(bw_keep / fs_hz, 6), n_taps_lp, beta_lp, n_fft_in)
    sig_c64 = sig.astype(np.complex64, copy=False)
    sig_lp = np.fft.ifft(np.fft.fft(sig_c64, n=n_fft_in) * h_lp_fft)[:out_len]
    half_lp = (n_taps_lp - 1) // 2
    rx_2x = sig_lp[half_lp : half_lp + n_in : decim][:n_2x].astype(np.complex128)

    # Sliding signal energy over window L_2x for exact CFAR normalization.
    # Floor at -60 dB of mean capture energy so exact digital-zero silence padding never blows up 0/0.
    pwr_2x = rx_2x.real ** 2 + rx_2x.imag ** 2
    csum = np.concatenate([[0.0], np.cumsum(pwr_2x)])
    valid_len = n_2x - L_2x + 1
    in_pwr = float(np.mean(sig.real ** 2 + sig.imag ** 2)) if n_in > 0 else 0.0
    # Floor against -40 dB of total baseband power so -65 dB RRC sidelobe skirts of an adjacent slot
    # never ghost-trigger on noiseless audio (real weak AWGN/signals sit >= -30 dB of passband power)
    e_floor = max(1e-12, 1e-6 * float(np.mean(pwr_2x)) * float(L_2x), 1e-4 * in_pwr * float(L_2x))
    win_energy = np.maximum(csum[L_2x : L_2x + valid_len] - csum[:valid_len], e_floor)

    # Exact equivalent noise bandwidth of the Kaiser anti-aliasing FIR (so E[Z] == 1.000 under H0)
    enbw_hz = fs_hz * enbw_ratio
    norm_factor = (enbw_hz / fs_2x) * float(L_2x) / max(e_pre, 1e-18)

    # 2D FFT delay-frequency bank (batched complex64 IFFTs for >10x faster real-time RX scanning)
    n_fft = 1 << int(math.ceil(math.log2(n_2x + L_2x)))
    df_fft = fs_2x / float(n_fft)
    # Frequency step <= 0.35 / T_preamble (guarantees < 1.2 dB scalloping loss)
    t_pre = n_pre / baud
    step_hz = max(df_fft, min(3.5, 0.35 / t_pre))
    step_bins = max(1, int(round(step_hz / df_fft)))
    max_bins = int(math.ceil(max_cfo_hz / df_fft))
    bin_shifts = np.arange(-max_bins, max_bins + 1, step_bins, dtype=np.int32)

    RX_F_c64 = np.fft.fft(rx_2x, n=n_fft).astype(np.complex64)
    pre_doubled = _cached_preamble_fft_c64(narrow_mode, n_fft)
    pre_views = np.lib.stride_tricks.sliding_window_view(pre_doubled, n_fft)
    inv_win_energy_f32 = (norm_factor / win_energy).astype(np.float32)

    best_z = -1.0
    best_idx_2x = 0
    best_cfo_coarse = 0.0
    best_profile = np.zeros(valid_len, dtype=np.float64)

    batch_size = 64
    starts_all = (n_fft - (bin_shifts % n_fft)) % n_fft
    for b0 in range(0, len(bin_shifts), batch_size):
        b1 = min(len(bin_shifts), b0 + batch_size)
        # pre_views[starts] is exact equivalent of np.roll(conj(PRE_F), b_sh) without per-bin Python loops
        prod = pre_views[starts_all[b0:b1]] * RX_F_c64[None, :]
        corr = np.fft.ifft(prod, axis=-1)[:, :valid_len]
        mag2 = corr.real * corr.real + corr.imag * corr.imag
        z_batch = mag2 * inv_win_energy_f32[None, :]
        flat_idx = int(np.argmax(z_batch))
        row_i, col_i = divmod(flat_idx, valid_len)
        val_max = float(z_batch[row_i, col_i])
        if val_max > best_z:
            best_z = val_max
            best_idx_2x = col_i
            best_cfo_coarse = float(bin_shifts[b0 + row_i]) * df_fft
            best_profile = z_batch[row_i].astype(np.float64)

    use_segmented = False
    n_segs = 4
    seg_len = L_2x // n_segs
    seg_threshold_z = threshold_z + 20.5  # Gamma(4, 1) CFAR threshold (~40.0 -> zero Pfa in bandlimited noise)

    if best_z < threshold_z and narrow_mode and seg_len >= 16:
        # Pass 2 (Narrow fading fallback, #10): 4x64-symbol (160 ms) non-coherent segment combining
        # rescues fast 3-6 Hz NVIS/auroral fading where coherent 640 ms correlation cancels across flips!
        t_seg = (seg_len / 2.0) / baud
        step_hz_s = max(df_fft, min(3.5, 0.35 / t_seg))
        step_bins_s = max(1, int(round(step_hz_s / df_fft)))
        bin_shifts_s = np.arange(-max_bins, max_bins + 1, step_bins_s, dtype=np.int32)
        segs_doubled, seg_e = _cached_seg_ffts_c64(narrow_mode, n_fft, n_segs)
        seg_views = [np.lib.stride_tricks.sliding_window_view(sd, n_fft) for sd in segs_doubled]
        norm_s = (enbw_hz / fs_2x) * float(seg_len)
        inv_seg_e_f32 = [
            (
                norm_s
                / (
                    np.maximum(
                        csum[(s + 1) * seg_len : (s + 1) * seg_len + valid_len]
                        - csum[s * seg_len : s * seg_len + valid_len],
                        e_floor / float(n_segs),
                    )
                    * seg_e[s]
                )
            ).astype(np.float32)
            for s in range(n_segs)
        ]
        starts_s = (n_fft - (bin_shifts_s % n_fft)) % n_fft
        best_zs = -1.0
        best_idx_s = 0
        best_cfo_s = 0.0
        best_prof_s = best_profile
        for b0 in range(0, len(bin_shifts_s), batch_size):
            b1 = min(len(bin_shifts_s), b0 + batch_size)
            st = starts_s[b0:b1]
            z_sum = np.zeros((b1 - b0, valid_len), dtype=np.float32)
            for s in range(n_segs):
                prod_s = seg_views[s][st] * RX_F_c64[None, :]
                c_s = np.fft.ifft(prod_s, axis=-1)[:, s * seg_len : s * seg_len + valid_len]
                z_sum += (c_s.real * c_s.real + c_s.imag * c_s.imag) * inv_seg_e_f32[s][None, :]
            flat_idx = int(np.argmax(z_sum))
            row_i, col_i = divmod(flat_idx, valid_len)
            val_max = float(z_sum[row_i, col_i])
            if val_max > best_zs:
                best_zs = val_max
                best_idx_s = col_i
                best_cfo_s = float(bin_shifts_s[b0 + row_i]) * df_fft
                best_prof_s = z_sum[row_i].astype(np.float64)
        if best_zs >= seg_threshold_z:
            best_z = best_zs
            best_idx_2x = best_idx_s
            best_cfo_coarse = best_cfo_s
            best_profile = best_prof_s
            step_hz = step_hz_s
            use_segmented = True

    # Diagnostic profile window (+-120 ms around peak)
    win_half = min(valid_len // 2, int(round(0.12 * fs_2x)))
    p_lo = max(0, best_idx_2x - win_half)
    p_hi = min(valid_len, best_idx_2x + win_half + 1)
    prof_slice = best_profile[p_lo:p_hi]
    prof_ms = (np.arange(p_lo, p_hi, dtype=np.float64) - best_idx_2x) * (1000.0 / fs_2x)

    if not use_segmented and best_z < threshold_z:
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

    # --- Stage 2: Fine CFO refinement around best_cfo_coarse (+- 1.5*step_hz in 17 steps) ---
    seg_2x = rx_2x[best_idx_2x : best_idx_2x + L_2x]
    t_seg_arr = np.arange(L_2x, dtype=np.float64) / fs_2x
    fine_grid = np.linspace(best_cfo_coarse - 1.5 * step_hz, best_cfo_coarse + 1.5 * step_hz, 17)
    fine_scores = np.empty(len(fine_grid), dtype=np.float64)
    for idx_f, f_cand in enumerate(fine_grid):
        derot = seg_2x * np.exp(-2j * np.pi * f_cand * t_seg_arr)
        if use_segmented:
            fine_scores[idx_f] = sum(
                float(abs(np.vdot(pre_2x[s * seg_len : (s + 1) * seg_len], derot[s * seg_len : (s + 1) * seg_len])) ** 2)
                for s in range(n_segs)
            )
        else:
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
    coarse_samp = best_idx_2x * decim
    search_rad = max(24, 18 * sps)  # +-18 symbols covers > 6.5 ms multipath + edge margin
    win_lo = max(0, coarse_samp - search_rad)
    win_hi = min(n_in, coarse_samp + (n_pre + 16) * sps + search_rad)
    local_bb = sig[win_lo:win_hi]
    t_loc = np.arange(len(local_bb), dtype=np.float64) / fs_hz
    local_derot = local_bb * np.exp(-2j * np.pi * cfo_refined * t_loc)

    mf_loc = _fast_matched_filter_bb(local_derot, sps=sps, alpha=alpha, span_symbols=24)
    n_valid_loc = len(mf_loc) - (n_pre - 1) * sps
    if n_valid_loc <= 4:
        start_exact = float(coarse_samp)
    else:
        if use_segmented:
            seg_syms = n_pre // n_segs
            tmpl_len = (seg_syms - 1) * sps + 1
            n_fft_loc = 1 << int(math.ceil(math.log2(len(mf_loc) + tmpl_len)))
            MF_F = np.fft.fft(mf_loc, n=n_fft_loc)
            mag2 = np.zeros(n_valid_loc, dtype=np.float64)
            for s in range(n_segs):
                tmpl = np.zeros(tmpl_len, dtype=np.complex128)
                tmpl[::sps] = pre_syms[s * seg_syms : (s + 1) * seg_syms]
                c_s = np.fft.ifft(MF_F * np.conj(np.fft.fft(tmpl, n=n_fft_loc)))[
                    s * seg_syms * sps : s * seg_syms * sps + n_valid_loc
                ]
                mag2 += c_s.real ** 2 + c_s.imag ** 2
        else:
            tmpl_len = (n_pre - 1) * sps + 1
            tmpl = np.zeros(tmpl_len, dtype=np.complex128)
            tmpl[::sps] = pre_syms
            n_fft_loc = 1 << int(math.ceil(math.log2(len(mf_loc) + tmpl_len)))
            c_loc = np.fft.ifft(np.fft.fft(mf_loc, n=n_fft_loc) * np.conj(np.fft.fft(tmpl, n=n_fft_loc)))[:n_valid_loc]
            mag2 = c_loc.real ** 2 + c_loc.imag ** 2
        pk_max = int(np.argmax(mag2))
        val_max = float(mag2[pk_max])

        earl_rad = (4 if narrow_mode else 16) * sps
        earl_lo = max(1, pk_max - earl_rad)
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


def _uw_fit_residual(
    mf_bb: np.ndarray,
    start_sample: float,
    n_blocks: int,
    n_data: int,
    n_uw: int,
    sps: int,
    l_pre: int,
    l_post: int,
    zc_root: int,
) -> float:
    """Energy in the ISI-free UW samples that no channel within [-l_pre, +l_post] can explain at this timing."""
    U, n_start = _uw_toeplitz_matrix(n_uw, l_pre, l_post, root=zc_root)
    q, _ = np.linalg.qr(U)
    starts = int(round(start_sample)) + (np.arange(n_blocks + 1) * (n_data + n_uw) + n_start) * sps
    idx = starts[:, None] + np.arange(U.shape[0]) * sps
    y = mf_bb[np.clip(idx, 0, len(mf_bb) - 1)]
    return float(np.sum(np.abs(y) ** 2) - np.sum(np.abs(y @ q.conj()) ** 2))


def refine_earliest_path_from_uws(
    mf_bb: np.ndarray,
    payload_start_sample: float,
    n_blocks: int,
    n_data: int,
    n_uw: int,
    sps: int,
    l_pre: int,
    l_post: int,
    zc_root: int = 5,
) -> float:
    """Measure averaged UW multipath delay profile across all UWs and re-center onto earliest path (#10).

    Prevents CIR tap clipping when path 1 was faded during preamble acquisition so sync locked onto
    a delayed path (e.g. +4 ms), which later puts path 1 outside [-l_pre, +l_post] when it returns.
    """
    n_block = n_data + n_uw
    n_uws = n_blocks + 1
    if n_uws < 2:
        return payload_start_sample
    uw = zadoff_chu_sequence(n_uw, root=zc_root)
    max_shift_sym = max(16, l_post) if n_data > 48 else max(3, min(12, l_post))
    shifts = np.arange(-max_shift_sym, 3, dtype=np.int64)
    pdp = np.zeros(len(shifts), dtype=np.float64)
    offsets = np.arange(n_uw, dtype=np.int64) * sps
    for i_s, sh_sym in enumerate(shifts):
        acc = 0.0
        count = 0
        for k in range(n_uws):
            base = int(round(payload_start_sample + (k * n_block + int(sh_sym)) * sps))
            idx = base + offsets
            if idx[0] < 0 or idx[-1] >= len(mf_bb):
                continue
            c = complex(np.vdot(uw, mf_bb[idx]))
            acc += c.real * c.real + c.imag * c.imag
            count += 1
        pdp[i_s] = acc / float(max(count, 1))

    pk_val = float(np.max(pdp))
    if pk_val <= 1e-12:
        return payload_start_sample
    floor_val = float(np.median(pdp))
    thresh = max(0.15 * pk_val, 6.0 * floor_val)
    chosen_sym = 0
    chosen_idx: int | None = None
    for i_s, sh_sym in enumerate(shifts):
        if pdp[i_s] >= thresh:
            left_ok = (i_s == 0) or (pdp[i_s] >= pdp[i_s - 1])
            right_ok = (i_s == len(shifts) - 1) or (pdp[i_s] >= pdp[i_s + 1])
            if left_ok and right_ok:
                chosen_sym = int(sh_sym)
                chosen_idx = i_s
                break
    if chosen_sym < -(l_pre - 1) or chosen_sym > 1:
        # Data next to the UWs can correlate like an early path, so only move if the UWs really fit better there.
        shifted = payload_start_sample + float(chosen_sym * sps)
        # Long-path echo (> l_post symbols, e.g. 5 ms = 12 sym) where preamble locked onto Path 1:
        # dense _uw_fit_residual(l_post=11) cannot hold both paths simultaneously, whereas shifting
        # to Path 0 puts the echo at causal lag +12..+16 where sparse extended-lag CIR solves it.
        if chosen_sym <= -l_post and chosen_idx is not None:
            if pdp[chosen_idx] >= 0.25 * pk_val and pdp[chosen_idx] >= 8.0 * floor_val:
                return shifted
        geom = (n_blocks, n_data, n_uw, sps, l_pre, l_post, zc_root)
        if _uw_fit_residual(mf_bb, shifted, *geom) < _uw_fit_residual(mf_bb, payload_start_sample, *geom):
            return shifted
    return payload_start_sample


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
    track_offset_samp = 0.0
    track_peak_ref = 0.0
    for k in range(n_uws):
        nom_f = payload_start_sample + k * n_block * sps
        nom = int(round(nom_f + track_offset_samp))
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
        peak_off = float(nom + sh_vals[best_sh]) + frac - nom_f
        uw_peaks_samp[k] = peak_off
        uw_corrs[k] = best_c
        uw_weights[k] = max(best_m2, 1e-12)
        if k == 0:
            track_peak_ref = max(best_m2, 1e-12)
            track_offset_samp = max(-float(sps), min(float(sps), peak_off))
        else:
            jump = peak_off - track_offset_samp
            # Reject sudden multipath path-swap jumps (> 0.65 sym) during Path-0 Rayleigh nulls
            # and cap per-block slew to 0.05 sym (~390 ppm wide / 780+ ppm narrow) so the tracker
            # easily follows genuine +/-250 ppm crystal SRO without ever slewing onto Path 1.
            if best_m2 >= 0.20 * track_peak_ref and abs(jump) <= 0.65 * float(sps):
                track_peak_ref = 0.85 * track_peak_ref + 0.15 * best_m2
                max_slew = 0.05 * float(sps)
                delta = max(-max_slew, min(max_slew, 0.35 * jump))
                env_lim = (1.0 + 250e-6 * float(k * n_block)) * float(sps)
                track_offset_samp = max(-env_lim, min(env_lim, track_offset_samp + delta))

    # Fine CFO from weighted adjacent UW phase advance (unambiguous up to +-baud / (2 * n_block)).
    # Pre-CFO-removal tracker coherence MUST use complex magnitude |mean_adj| rather than Re():
    # `mean_adj` still carries the residual coarse CFO rotation removed via `fine_cfo` below.
    # Post-CFO-removal stages (`_estimate_uw_cirs`, `measure_uw_channel_metrics`, `_cancel_uw_mains_hum`,
    # and `estimate_preamble_wide_cir` `g_coh`) use Re(sum) to detect residual phase rotation.
    adj = np.conj(uw_corrs[:-1]) * uw_corrs[1:]
    mean_adj = complex(np.sum(adj))
    adj_den = max(float(np.sum(np.abs(uw_corrs[:-1]) * np.abs(uw_corrs[1:]))), 1e-12)
    uw_coh = float(np.clip(abs(mean_adj) / adj_den, 0.0, 1.0))
    dt_block = float(n_block) / baud
    fine_cfo = math.atan2(mean_adj.imag, mean_adj.real) / (2.0 * math.pi * dt_block)

    # SRO from 3-pass Huber/Cauchy IRLS regression + linearity/t-stat gate (matches Rust sync.rs)
    if n_uws >= 3:
        k_arr = np.arange(n_uws, dtype=np.float64)
        w0 = uw_weights / max(float(np.sum(uw_weights)), 1e-18)
        w = w0.copy()
        sps_f = float(sps)
        slope = 0.0
        k_bar = 0.0
        y_bar = 0.0
        for pass_idx in range(3):
            ws = max(float(np.sum(w)), 1e-18)
            wn = w / ws
            k_bar = float(np.sum(wn * k_arr))
            y_bar = float(np.sum(wn * uw_peaks_samp))
            dk = k_arr - k_bar
            denom = float(np.sum(wn * dk * dk))
            slope = float(np.sum(wn * dk * (uw_peaks_samp - y_bar))) / max(denom, 1e-12)
            if pass_idx < 2:
                delta_sym = 0.20
                pred = y_bar + slope * dk
                r_sym = np.abs(uw_peaks_samp - pred) / sps_f
                if pass_idx == 0:
                    rob = np.where(r_sym <= delta_sym, 1.0, delta_sym / np.maximum(r_sym, 1e-12))
                else:
                    u = r_sym / delta_sym
                    rob = 1.0 / ((1.0 + u * u) ** 2)
                w = w0 * rob

        pred = y_bar + slope * (k_arr - k_bar)
        err_sym = (uw_peaks_samp - pred) / sps_f
        e2 = err_sym * err_sym
        total_res2 = float(np.sum(w0 * e2))
        y0_mean = float(np.sum(w0 * uw_peaks_samp))
        dy = (uw_peaks_samp - y0_mean) / sps_f
        ss_tot = float(np.sum(w0 * dy * dy))

        inlier_mask = np.abs(err_sym) <= 0.25
        inlier_w = float(np.sum(w0[inlier_mask]))
        inlier_res2 = float(np.sum(w0[inlier_mask] * e2[inlier_mask]))
        dk_all = k_arr - k_bar
        den_inlier = float(np.sum(w0[inlier_mask] * dk_all[inlier_mask] * dk_all[inlier_mask]))
        w_inlier_sq = float(np.sum(w0[inlier_mask] * w0[inlier_mask]))

        total_rmse_sym = math.sqrt(max(total_res2, 0.0))
        inlier_rmse_sym = math.sqrt(max(inlier_res2 / max(inlier_w, 1e-12), 0.0))
        r2 = float(np.clip(1.0 - total_res2 / ss_tot, 0.0, 1.0)) if ss_tot > 1e-12 else 0.0
        n_eff = max((inlier_w * inlier_w) / max(w_inlier_sq, 1e-18), 1.0)
        den_norm = max(den_inlier / max(inlier_w, 1e-12), 1e-12)
        slope_sym = slope / sps_f
        se_slope_sym = inlier_rmse_sym / max(math.sqrt(n_eff * den_norm), 1e-12)
        if se_slope_sym > 1e-9:
            t_stat = abs(slope_sym) / se_slope_sym
        elif abs(slope_sym) > 1e-6:
            t_stat = 100.0
        else:
            t_stat = 0.0
        cand_ppm = float(np.clip((slope / float(n_block * sps)) * 1e6, -250.0, 250.0))
        est_drift_syms = abs(cand_ppm) * 1e-6 * float(n_total_blocks * n_block)
        linear_ok = (
            inlier_w >= 0.75
            and inlier_rmse_sym <= 0.16
            and total_rmse_sym <= 0.24
            and (est_drift_syms <= 0.04 or (t_stat >= 3.5 and (est_drift_syms <= 0.12 or r2 >= 0.65)))
        )
        sro_ppm = cand_ppm if linear_ok else 0.0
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
        uw_coherence=uw_coh,
    )
