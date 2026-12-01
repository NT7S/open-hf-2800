"""Pre-FFT time-domain QRN impulse blanker / soft clipper and robust noise estimation."""

from __future__ import annotations

import numpy as np

from .config import BlankerConfig


def robust_rms_estimate(x: np.ndarray) -> float:
    """Estimate complex RMS of x robustly in the presence of heavy Middleton Class A impulses.

    Uses the median of |x| (for complex circular Gaussian / signal+noise,
    median(|x|) = sigma_rms * sqrt(ln 2), so sigma_rms ~= median(|x|) / 0.832555).
    """
    mag = np.abs(x)
    med = float(np.median(mag))
    return max(med / 0.8325546111576977, 1e-12)


def apply_qrn_blanker(x: np.ndarray, cfg: BlankerConfig) -> tuple[np.ndarray, float]:
    """Apply time-domain impulse blanking or soft-clipping before FFT / channel filtering.

    Args:
        x: complex baseband samples.
        cfg: BlankerConfig.

    Returns:
        y: blanked/clipped complex samples.
        blanked_frac: fraction of samples modified (diagnostic metric).
    """
    sig = np.asarray(x, dtype=np.complex128)
    if not cfg.enabled or cfg.stage == "none":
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
        # Phase-preserving soft clipper (limits amplitude to threshold without injecting zero-holes)
        y[mask] = sig[mask] * (thresh / mag[mask])
    return y, frac
