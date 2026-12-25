"""Pre-FFT time-domain QRN impulse blanker / soft clipper with kurtosis-gated high-SNR protection."""

from __future__ import annotations

import numpy as np

from .config import BlankerConfig


def robust_rms_estimate(x: np.ndarray) -> float:
    """Estimate complex RMS of x robustly in the presence of heavy Middleton Class A impulses.

    For circular complex Gaussian noise/signals, median(|x|) = sigma_rms * sqrt(ln 2),
    so sigma_rms ~= median(|x|) / 0.8325546. Ignores non-finite samples and returns 1e-12 on empty.
    """
    arr = np.asarray(x)
    if arr.size == 0:
        return 1e-12
    mag = np.abs(arr)
    finite = mag[np.isfinite(mag)]
    if finite.size == 0:
        return 1e-12
    med = float(np.median(finite))
    return max(med / 0.8325546111576977, 1e-12)


def complex_excess_kurtosis(x: np.ndarray) -> float:
    """Compute complex excess kurtosis E[|x|^4] / (E[|x|^2])^2 - 2.0.

    - Circular complex Gaussian (or OFDM at high SNR): ~ 0.0
    - Single-carrier APSK + RRC: ~ -0.4 to +0.5
    - Middleton Class A impulsive QRN: >> 3.0 (typically 10 to 500+)
    """
    arr = np.asarray(x)
    if arr.size == 0:
        return 0.0
    pwr = arr.real ** 2 + arr.imag ** 2
    finite = pwr[np.isfinite(pwr)]
    if finite.size == 0:
        return 0.0
    m2 = float(np.mean(finite))
    if not np.isfinite(m2) or m2 <= 1e-18:
        return 0.0
    m4 = float(np.mean(finite ** 2))
    k = (m4 / (m2 * m2)) - 2.0
    return float(k) if np.isfinite(k) else 0.0


LOCAL_BLANKER_WIN = 1024
MAX_INTERP_RUN = 4


def apply_qrn_blanker(x: np.ndarray, cfg: BlankerConfig) -> tuple[np.ndarray, float]:
    """Apply time-domain impulse blanking or soft-clipping before FFT / channel filtering.

    When cfg.adaptive_kurtosis is True, the blanker checks complex excess kurtosis first
    (and local 1024-sample block kurtosis in `interp_blank` mode) and bypasses automatically
    when the input is Gaussian/signal-dominated (preventing clipping of high-order 64/128-APSK
    peaks at high SNR). Matches Rust `ohf_phy::blanker::apply_qrn_blanker`.

    Returns:
        y: blanked/clipped complex samples.
        blanked_frac: fraction of samples modified (0.0 if bypassed).
    """
    sig = np.asarray(x, dtype=np.complex128)
    n = len(sig)
    if not cfg.enabled or cfg.stage == "none" or n == 0:
        return sig.copy(), 0.0

    has_non_finite = bool(not np.all(np.isfinite(sig.real) & np.isfinite(sig.imag)))
    if cfg.adaptive_kurtosis and not has_non_finite:
        g_kurt = complex_excess_kurtosis(sig)
        triggered = g_kurt >= cfg.kurtosis_gate
        if not triggered and cfg.mode == "interp_blank" and n >= 2 * LOCAL_BLANKER_WIN:
            local_gate = cfg.kurtosis_gate + 1.5
            for off in range(0, n, LOCAL_BLANKER_WIN):
                blk = sig[off : min(n, off + LOCAL_BLANKER_WIN)]
                if len(blk) >= 256 and complex_excess_kurtosis(blk) >= local_gate:
                    triggered = True
                    break
        if not triggered:
            return sig.copy(), 0.0

    if cfg.mode == "interp_blank":
        global_rms = robust_rms_estimate(sig)
        floor_rms = max(0.25 * global_rms, 1e-12)
        mag = np.abs(sig)
        non_fin = ~(np.isfinite(sig.real) & np.isfinite(sig.imag))
        flagged = np.zeros(n, dtype=bool)
        if n <= LOCAL_BLANKER_WIN:
            flagged[:] = non_fin | (mag > (cfg.threshold_sigma * global_rms))
        else:
            for off in range(0, n, LOCAL_BLANKER_WIN):
                end = min(n, off + LOCAL_BLANKER_WIN)
                blk_rms = max(robust_rms_estimate(sig[off:end]), floor_rms) if (end - off >= 128) else max(global_rms, floor_rms)
                flagged[off:end] = non_fin[off:end] | (mag[off:end] > (cfg.threshold_sigma * blk_rms))
        count = int(np.sum(flagged))
        if count == 0:
            return sig.copy(), 0.0
        y = sig.copy()
        i = 0
        while i < n:
            if not flagged[i]:
                i += 1
                continue
            start = i
            while i < n and flagged[i]:
                i += 1
            end = i
            run_len = end - start
            if (
                run_len <= MAX_INTERP_RUN
                and start > 0
                and end < n
                and not non_fin[start - 1]
                and not non_fin[end]
            ):
                left = sig[start - 1]
                right = sig[end]
                denom = float(run_len + 1)
                for k in range(run_len):
                    t = float(k + 1) / denom
                    y[start + k] = left * (1.0 - t) + right * t
            else:
                y[start:end] = 0.0 + 0.0j
        return y, float(count) / float(n)

    rms_est = robust_rms_estimate(sig)
    thresh = cfg.threshold_sigma * rms_est
    mag = np.abs(sig)
    non_fin = ~(np.isfinite(sig.real) & np.isfinite(sig.imag))
    mask = non_fin | (mag > thresh)
    frac = float(np.mean(mask))
    if not np.any(mask):
        return sig.copy(), 0.0

    y = sig.copy()
    if cfg.mode == "zero_blank":
        y[mask] = 0.0
    else:
        # Phase-preserving soft clipper (non-finite samples zeroed cleanly)
        y[non_fin] = 0.0 + 0.0j
        clip_mask = (~non_fin) & (mag > thresh)
        y[clip_mask] = sig[clip_mask] * (thresh / mag[clip_mask])
    return y, frac


def apply_pre_acq_qrn_blanker(x: np.ndarray, cfg: BlankerConfig) -> tuple[np.ndarray, bool]:
    """Local-block-only pre-acquisition QRN blanker for silence-padded captures when sync fails.

    Only touches 1024-sample blocks whose own robust RMS is at least 15% of the capture's peak
    block RMS (skipping silence-to-burst transition edges) AND whose local excess kurtosis exceeds
    `max(kurtosis_gate + 3.5, 6.0)` (matches Rust `ohf_phy::blanker::apply_pre_acq_qrn_blanker`).
    """
    sig = np.asarray(x, dtype=np.complex128)
    n = len(sig)
    if not cfg.enabled or cfg.stage == "none" or n < 256:
        return sig.copy(), False
    max_blk_rms = 0.0
    for off in range(0, n, LOCAL_BLANKER_WIN):
        blk = sig[off : min(n, off + LOCAL_BLANKER_WIN)]
        if len(blk) >= 256:
            r = robust_rms_estimate(blk)
            if r > max_blk_rms:
                max_blk_rms = r
    min_active_rms = max(0.15 * max_blk_rms, 1e-9)

    local_gate = max(cfg.kurtosis_gate + 3.5, 6.0)
    out = sig.copy()
    any_blanked = False
    local_cfg = BlankerConfig(
        enabled=True,
        stage=cfg.stage,
        threshold_sigma=cfg.threshold_sigma,
        mode="interp_blank",
        llr_clip=cfg.llr_clip,
        adaptive_kurtosis=False,
        kurtosis_gate=cfg.kurtosis_gate,
    )
    for off in range(0, n, LOCAL_BLANKER_WIN):
        end = min(n, off + LOCAL_BLANKER_WIN)
        blk = sig[off:end]
        if len(blk) >= 256 and robust_rms_estimate(blk) >= min_active_rms and complex_excess_kurtosis(blk) >= local_gate:
            cleaned, frac = apply_qrn_blanker(blk, local_cfg)
            if frac > 0.0:
                out[off:end] = cleaned
                any_blanked = True
    return out, any_blanked
