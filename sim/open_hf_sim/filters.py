"""Root-Raised-Cosine (RRC) pulse shaping and Welch PSD / Part 97 spectral mask analyzer."""

from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import numpy as np


@lru_cache(maxsize=16)
def design_rrc_taps(sps: int, alpha: float, span_symbols: int = 24) -> np.ndarray:
    """Design unit-energy Root-Raised-Cosine FIR taps (length = span_symbols * sps + 1).

    Normalized so sum(h^2) == 1.0 (preserves signal energy on matched filter and unit-gain noise).
    """
    n_taps = span_symbols * sps + 1
    t = (np.arange(n_taps, dtype=np.float64) - (n_taps - 1) / 2.0) / float(sps)
    h = np.zeros_like(t)

    for idx, ti in enumerate(t):
        if abs(ti) < 1e-12:
            h[idx] = 1.0 - alpha + 4.0 * alpha / np.pi
        elif alpha > 0.0 and abs(abs(ti) - 1.0 / (4.0 * alpha)) < 1e-12:
            h[idx] = (alpha / np.sqrt(2.0)) * (
                (1.0 + 2.0 / np.pi) * np.sin(np.pi / (4.0 * alpha))
                + (1.0 - 2.0 / np.pi) * np.cos(np.pi / (4.0 * alpha))
            )
        else:
            num = np.sin(np.pi * ti * (1.0 - alpha)) + 4.0 * alpha * ti * np.cos(np.pi * ti * (1.0 + alpha))
            den = np.pi * ti * (1.0 - (4.0 * alpha * ti) ** 2)
            h[idx] = num / den

    h /= np.sqrt(np.sum(h ** 2))
    return h


def _fast_convolve_full(x: np.ndarray, h: np.ndarray) -> np.ndarray:
    """Exact linear convolution ('full'), using FFT when filter is long for O(N log N) speed."""
    nx = len(x)
    nh = len(h)
    out_len = nx + nh - 1
    if nh <= 64 or nx * nh < 200_000:
        return np.convolve(x, h, mode="full")
    n_fft = 1 << (out_len - 1).bit_length()
    y = np.fft.ifft(np.fft.fft(x, n=n_fft) * np.fft.fft(h, n=n_fft))
    return y[:out_len]


def rrc_upsample_filter(symbols: np.ndarray, sps: int, alpha: float, span_symbols: int = 24) -> np.ndarray:
    """Upsample complex symbols by `sps` and pulse-shape with unit-energy RRC filter.

    Scaling note:
    If symbols have E[|s|^2] = 1.0, then after upsampling and scaling by sqrt(sps),
    the output time-domain waveform has exact E[|x[n]|^2] = 1.0 in steady state!
    """
    h = design_rrc_taps(sps, alpha, span_symbols)
    syms = np.asarray(symbols, dtype=np.complex128)
    up = np.zeros(len(syms) * sps, dtype=np.complex128)
    up[::sps] = syms * np.sqrt(float(sps))
    # Linear convolution, retaining full transients so matched filter has zero edge wrap error
    return _fast_convolve_full(up, h)


def rrc_matched_downsample(
    rx_samples: np.ndarray,
    n_symbols: int,
    sps: int,
    alpha: float,
    span_symbols: int = 24,
) -> np.ndarray:
    """Apply matched RRC filter and downsample to symbol rate with exact group-delay alignment.

    Scaling note:
    With TX scaling sqrt(sps) and unit-energy h on both TX and RX,
    the cascade h * h has peak = sum(h^2) = 1.0 at lag 0.
    Dividing by sqrt(sps) restores exact unit signal amplitude (y_k = s_k + w_k)
    where matched-filtered complex noise variance is E[|w_k|^2] = sigma_sample^2 / sps = N0 * Rs.
    """
    h = design_rrc_taps(sps, alpha, span_symbols)
    mf = _fast_convolve_full(np.asarray(rx_samples, dtype=np.complex128), h)
    # Total filter delay = (len(h) - 1) samples = span_symbols * sps
    delay = len(h) - 1
    idx = delay + np.arange(n_symbols, dtype=np.int64) * sps
    return mf[idx] / np.sqrt(float(sps))


@dataclass(frozen=True)
class SpectralMetrics:
    """Part 97 2.8 kHz mask and ACPR measurement result."""

    freqs_hz: np.ndarray
    psd_db_hz: np.ndarray  # Relative to peak in-band PSD (dB)
    acpr_lower_dbc: float
    acpr_upper_dbc: float
    acpr_worst_dbc: float
    oob_total_dbc: float
    obw_99_hz: float
    inband_power: float
    total_power: float


def welch_psd(
    x: np.ndarray,
    fs_hz: float,
    nperseg: int = 2048,
    noverlap: int | None = None,
) -> tuple[np.ndarray, np.ndarray]:
    """Pure-NumPy two-sided Welch PSD estimate (fftshifted, linear power/Hz)."""
    sig = np.asarray(x, dtype=np.complex128)
    nperseg = min(nperseg, len(sig))
    if noverlap is None:
        noverlap = nperseg // 2
    step = max(1, nperseg - noverlap)

    win = np.hanning(nperseg)
    win_norm = float(np.sum(win ** 2)) * fs_hz

    starts = range(0, max(1, len(sig) - nperseg + 1), step)
    acc = np.zeros(nperseg, dtype=np.float64)
    count = 0
    for st in starts:
        seg = sig[st : st + nperseg]
        if len(seg) < nperseg:
            seg = np.pad(seg, (0, nperseg - len(seg)))
        spec = np.fft.fft(seg * win)
        acc += (spec.real ** 2 + spec.imag ** 2)
        count += 1

    psd = np.fft.fftshift(acc / (count * win_norm))
    freqs = np.fft.fftshift(np.fft.fftfreq(nperseg, d=1.0 / fs_hz))
    return freqs, psd


def measure_spectrum_and_acpr(
    x: np.ndarray,
    fs_hz: float,
    mask_bw_hz: float = 2800.0,
    nperseg: int = 2048,
) -> SpectralMetrics:
    """Measure 99% OBW and adjacent-channel ACPR against the Part 97 2.8 kHz mask."""
    freqs, psd = welch_psd(x, fs_hz=fs_hz, nperseg=nperseg)
    df = freqs[1] - freqs[0]
    half_bw = mask_bw_hz / 2.0

    in_mask = np.abs(freqs) <= half_bw
    lower_mask = (freqs >= -3.0 * half_bw) & (freqs < -half_bw)
    upper_mask = (freqs > half_bw) & (freqs <= 3.0 * half_bw)
    oob_mask = np.abs(freqs) > half_bw

    p_in = float(np.sum(psd[in_mask]) * df)
    p_lo = float(np.sum(psd[lower_mask]) * df)
    p_hi = float(np.sum(psd[upper_mask]) * df)
    p_oob = float(np.sum(psd[oob_mask]) * df)
    p_tot = float(np.sum(psd) * df)

    eps = 1e-18
    acpr_lo = 10.0 * np.log10(max(p_lo, eps) / max(p_in, eps))
    acpr_hi = 10.0 * np.log10(max(p_hi, eps) / max(p_in, eps))
    acpr_worst = max(acpr_lo, acpr_hi)
    oob_dbc = 10.0 * np.log10(max(p_oob, eps) / max(p_in, eps))

    # 99% occupied bandwidth (0.5% to 99.5% cumulative power)
    cdf = np.cumsum(psd)
    cdf /= max(cdf[-1], eps)
    f_low = float(np.interp(0.005, cdf, freqs))
    f_high = float(np.interp(0.995, cdf, freqs))
    obw_99 = f_high - f_low

    peak_psd = max(float(np.max(psd)), eps)
    psd_rel_db = 10.0 * np.log10(np.maximum(psd, eps) / peak_psd)

    return SpectralMetrics(
        freqs_hz=freqs,
        psd_db_hz=psd_rel_db,
        acpr_lower_dbc=acpr_lo,
        acpr_upper_dbc=acpr_hi,
        acpr_worst_dbc=acpr_worst,
        oob_total_dbc=oob_dbc,
        obw_99_hz=obw_99,
        inband_power=p_in,
        total_power=p_tot,
    )
