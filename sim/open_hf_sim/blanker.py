"""Pre-FFT time-domain QRN impulse blanker / soft clipper with kurtosis-gated high-SNR protection."""

from __future__ import annotations

import numpy as np

from .config import BlankerConfig


def robust_rms_estimate(x: np.ndarray) -> float:
    """Estimate complex RMS of x robustly in the presence of heavy Middleton Class A impulses.

    For circular complex Gaussian noise/signals, median(|x|) = sigma_rms * sqrt(ln 2),
    so sigma_rms ~= median(|x|) / 0.8325546.
    """
    mag = np.abs(x)
    med = float(np.median(mag))
    return max(med / 0.8325546111576977, 1e-12)


def complex_excess_kurtosis(x: np.ndarray) -> float:
    """Compute complex excess kurtosis E[|x|^4] / (E[|x|^2])^2 - 2.0.

    - Circular complex Gaussian (or OFDM at high SNR): ~ 0.0
    - Single-carrier APSK + RRC: ~ -0.4 to +0.5
    - Middleton Class A impulsive QRN: >> 3.0 (typically 10 to 500+)
    """
    pwr = x.real ** 2 + x.imag ** 2
    m2 = float(np.mean(pwr))
    if m2 <= 1e-18:
        return 0.0
    m4 = float(np.mean(pwr ** 2))
    return (m4 / (m2 * m2)) - 2.0


def apply_qrn_blanker(x: np.ndarray, cfg: BlankerConfig) -> tuple[np.ndarray, float]:
    """Apply time-domain impulse blanking or soft-clipping before FFT / channel filtering.

    When cfg.adaptive_kurtosis is True, the blanker checks complex excess kurtosis first
    and bypasses automatically when the input is Gaussian/signal-dominated (preventing
    clipping of high-order 64/128-APSK or QAM peaks at high SNR).

    Returns:
        y: blanked/clipped complex samples.
        blanked_frac: fraction of samples modified (0.0 if bypassed).
    """
    sig = np.asarray(x, dtype=np.complex128)
    if not cfg.enabled or cfg.stage == "none":
        return sig.copy(), 0.0

    if cfg.adaptive_kurtosis:
        kurt = complex_excess_kurtosis(sig)
        if kurt < cfg.kurtosis_gate:
            return sig.copy(), 0.0

    rms_est = robust_rms_estimate(sig)
    thresh = cfg.threshold_sigma * rms_est
    mag = np.abs(sig)
    mask = mag > thresh
    frac = float(np.mean(mask))
    if not np.any(mask):
        return sig.copy(), 0.0

    y = sig.copy()
    if cfg.mode == "zero_blank":
        y[mask] = 0.0
    else:
        # Phase-preserving soft clipper
        y[mask] = sig[mask] * (thresh / mag[mask])
    return y, frac
