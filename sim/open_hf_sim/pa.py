"""Rapp SSPA nonlinear PA model (Tier 1 Class AB vs. Tier 2 DPD) and exact -43 dBc backoff calibration."""

from __future__ import annotations

from dataclasses import dataclass
import numpy as np

from .config import PAConfig
from .filters import SpectralMetrics, measure_spectrum_and_acpr


@dataclass(frozen=True)
class PACalibration:
    """Calibrated PA operating point meeting Part 97 2.8 kHz / -43 dBc ACPR mask."""

    pa_name: str
    waveform_name: str
    gear_id: str
    modulation: str
    ibo_db: float  # Input Back-Off relative to A_sat = 1.0 (dB)
    obo_db: float  # Output Back-Off relative to 100 W PEP (dB)
    avg_power_w: float  # Clean average radiated power out of 100 W PEP
    papr_pre_999_db: float  # 99.9% CCDF PAPR before PA
    papr_post_999_db: float  # 99.9% CCDF PAPR after PA
    papr_pre_peak_db: float
    acpr_worst_dbc: float
    oob_total_dbc: float
    obw_99_hz: float
    pa_evm_db: float  # In-band Bussgang nonlinear distortion EVM (dB)
    bussgang_gain: complex  # Linear complex gain alpha_B = E[y * conj(x)] / E[|x|^2]


def rapp_sspa(x: np.ndarray, pa: PAConfig, ibo_db: float) -> np.ndarray:
    """Apply normalized Rapp SSPA model to unit-RMS complex baseband waveform x.

    Args:
        x: complex baseband samples, normalized to E[|x|^2] == 1.0 before drive scaling.
        pa: PAConfig (a_sat = 1.0 corresponds to 100 W PEP).
        ibo_db: Input Back-Off in dB: input RMS amplitude = a_sat * 10^(-ibo_db / 20).

    Returns:
        y: PA output samples where |y|^2 == 1.0 corresponds to rated_pep_w (100 W).
    """
    drive = pa.a_sat * (10.0 ** (-ibo_db / 20.0))
    u = np.asarray(x, dtype=np.complex128) * drive

    if pa.linear_bypass:
        return u

    r = np.abs(u)
    ratio = r / pa.a_sat
    p2 = 2.0 * pa.smoothness_p
    # Numerically stable AM/AM: r / (1 + ratio^(2p))^(1/(2p))
    # Avoid overflow for high p (e.g. DPD p=12) when ratio > 1
    with np.errstate(over="ignore"):
        # For ratio <= 1: (1 + ratio^p2)^(-1/p2)
        # For ratio > 1: (1 / ratio) * (1 + ratio^(-p2))^(-1/p2)
        hi = ratio > 1.0
        gain_am = np.empty_like(r)
        r_lo = ratio[~hi]
        gain_am[~hi] = (1.0 + np.power(r_lo, p2)) ** (-1.0 / p2)
        r_hi = ratio[hi]
        gain_am[hi] = (1.0 / r_hi) * ((1.0 + np.power(r_hi, -p2)) ** (-1.0 / p2))

    y = u * gain_am

    if pa.alpha_phi_rad != 0.0:
        phi = (pa.alpha_phi_rad * np.power(ratio, pa.q1)) / (
            1.0 + np.power(ratio / pa.beta_phi, pa.q2)
        )
        y = y * np.exp(1j * phi)

    return y


def measure_papr(x: np.ndarray) -> tuple[float, float]:
    """Return (papr_999_db, papr_peak_db) of complex waveform x."""
    pwr = x.real ** 2 + x.imag ** 2
    avg = float(np.mean(pwr))
    if avg <= 1e-18:
        return 0.0, 0.0
    p999 = float(np.quantile(pwr, 0.999))
    pmax = float(np.max(pwr))
    return 10.0 * np.log10(p999 / avg), 10.0 * np.log10(pmax / avg)


def measure_bussgang_evm(x_unit: np.ndarray, y_out: np.ndarray) -> tuple[complex, float]:
    """Compute Bussgang complex gain and distortion-only EVM (dB) of y_out vs x_unit."""
    px = float(np.mean(x_unit.real ** 2 + x_unit.imag ** 2))
    alpha = complex(np.mean(y_out * np.conj(x_unit)) / max(px, 1e-18))
    err = y_out - alpha * x_unit
    p_err = float(np.mean(err.real ** 2 + err.imag ** 2))
    p_sig = float(abs(alpha) ** 2 * px)
    evm_db = 10.0 * np.log10(max(p_err, 1e-18) / max(p_sig, 1e-18))
    return alpha, evm_db


def calibrate_pa_backoff(
    x_unit: np.ndarray,
    fs_hz: float,
    pa: PAConfig,
    waveform_name: str,
    gear_id: str,
    modulation: str,
    mask_bw_hz: float | None = None,
    nperseg: int = 2048,
    ibo_bounds_db: tuple[float, float] = (0.0, 20.0),
    tol_db: float = 0.05,
) -> tuple[PACalibration, SpectralMetrics]:
    """Exact bisection on IBO to find maximum clean TX power meeting <= -43 dBc ACPR & 2.8 kHz OBW.

    Note: x_unit should be a long steady-state waveform (e.g. >= 60,000 samples) normalized
    to exact unit RMS (E[|x_unit|^2] == 1.0) with leading/trailing filter transients trimmed.
    """
    bw = mask_bw_hz if mask_bw_hz is not None else pa.mask_bw_hz
    target_acpr = pa.acpr_limit_dbc - pa.acpr_margin_db

    # Ensure exact unit RMS normalization
    rms = np.sqrt(float(np.mean(x_unit.real ** 2 + x_unit.imag ** 2)))
    x_norm = x_unit / max(rms, 1e-12)
    papr_pre_999, papr_pre_peak = measure_papr(x_norm)

    def eval_ibo(ibo: float) -> tuple[bool, SpectralMetrics, np.ndarray]:
        y = rapp_sspa(x_norm, pa, ibo)
        spec = measure_spectrum_and_acpr(y, fs_hz=fs_hz, mask_bw_hz=bw, nperseg=nperseg)
        ok = (spec.acpr_worst_dbc <= target_acpr) and (spec.obw_99_hz <= bw)
        return ok, spec, y

    lo, hi = ibo_bounds_db
    ok_lo, spec_lo, y_lo = eval_ibo(lo)
    if ok_lo:
        best_ibo, best_spec, best_y = lo, spec_lo, y_lo
    else:
        ok_hi, spec_hi, y_hi = eval_ibo(hi)
        if not ok_hi:
            # Even at hi dB IBO, linear waveform fails mask; return hi with warning metrics
            best_ibo, best_spec, best_y = hi, spec_hi, y_hi
        else:
            best_ibo, best_spec, best_y = hi, spec_hi, y_hi
            while (hi - lo) > tol_db:
                mid = 0.5 * (lo + hi)
                ok_m, spec_m, y_m = eval_ibo(mid)
                if ok_m:
                    hi = mid
                    best_ibo, best_spec, best_y = mid, spec_m, y_m
                else:
                    lo = mid

    p_out_norm = float(np.mean(best_y.real ** 2 + best_y.imag ** 2))
    obo_db = -10.0 * np.log10(max(p_out_norm, 1e-18) / (pa.a_sat ** 2))
    avg_w = pa.rated_pep_w * (p_out_norm / (pa.a_sat ** 2))
    papr_post_999, _ = measure_papr(best_y)
    b_gain, pa_evm_db = measure_bussgang_evm(x_norm, best_y)

    cal = PACalibration(
        pa_name=pa.name,
        waveform_name=waveform_name,
        gear_id=gear_id,
        modulation=modulation,
        ibo_db=best_ibo,
        obo_db=obo_db,
        avg_power_w=avg_w,
        papr_pre_999_db=papr_pre_999,
        papr_post_999_db=papr_post_999,
        papr_pre_peak_db=papr_pre_peak,
        acpr_worst_dbc=best_spec.acpr_worst_dbc,
        oob_total_dbc=best_spec.oob_total_dbc,
        obw_99_hz=best_spec.obw_99_hz,
        pa_evm_db=pa_evm_db,
        bussgang_gain=b_gain,
    )
    return cal, best_spec
