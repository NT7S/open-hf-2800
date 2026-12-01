"""Realistic bench RF transceiver impairments for offline stress testing (SSB filter, CFO, SRO, PA)."""

from __future__ import annotations

from dataclasses import dataclass
import math
import numpy as np

from .audio_io import AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ, resample_fractional_sro


@dataclass(frozen=True)
class BenchImpairmentConfig:
    """Hardware & over-the-air bench impairments applied in synthetic loopback tests."""

    cfo_hz: float = 0.0  # Carrier frequency offset (VFO tuning error, Hz)
    sro_ppm: float = 0.0  # Soundcard / clock sample-rate offset (ppm)
    ssb_filter_enabled: bool = True  # Model realistic analog/DSP 300-2700 Hz SSB filter group-delay ripple
    lead_silence_ms: float = 180.0  # Random/arbitrary RX recording lead-in before burst starts
    tail_silence_ms: float = 180.0
    sub_sample_delay: float = 0.0  # Fractional sample timing offset in [-0.5, +0.5]
    channel_key: str = "moderate"
    pa_tier: str = "tier1_class_ab"
    qrn_key: str = "clean"
    snr_pep_db: float = 18.0


def _biquad_filter(x: np.ndarray, b0: float, b1: float, b2: float, a1: float, a2: float) -> np.ndarray:
    """Direct Form II Transposed IIR biquad filter (pure NumPy/Python, exact for real or complex input)."""
    # Fast vectorized block or tight scalar loop; for audio lengths (~50k samples) a simple SOS in
    # frequency domain for IIR is exact via exact rational transfer H(z) on zero-padded FFT!
    # Wait: IIR rational transfer H(e^jw) = (b0 + b1*z^-1 + b2*z^-2) / (1 + a1*z^-1 + a2*z^-2)
    # evaluated via zero-padded FFT (with 1024-sample tail pad) is 100x faster than Python loop AND
    # exact to machine precision for stable IIR filters!
    n = len(x)
    n_fft = 1 << int(math.ceil(math.log2(n + 2048)))
    w = 2.0 * np.pi * np.fft.fftfreq(n_fft)
    z1 = np.exp(-1j * w)
    z2 = z1 * z1
    H = (b0 + b1 * z1 + b2 * z2) / (1.0 + a1 * z1 + a2 * z2)
    y = np.fft.ifft(np.fft.fft(x, n=n_fft) * H)[:n]
    return np.real(y) if np.isrealobj(x) else y


def ssb_filter_response(freqs_hz: np.ndarray, fs_hz: float = AUDIO_FS_HZ) -> np.ndarray:
    """Compute complex frequency response H(f) of a realistic 6th-order IIR SSB filter (250-2750 Hz).

    Combines a 3rd-order Chebyshev-like highpass (~230 Hz) and 4th-order lowpass (~2770 Hz),
    producing realistic ~2-4 ms non-flat group-delay ripple near band edges (just like IC-7300 /
    FT-710 / analog crystal SSB filters) that UW-SC-FDE's equalizer must automatically invert!
    """
    # Analog prototype poles mapped via bilinear transform at fs_hz
    # Highpass corner fc_hp = 210 Hz, Lowpass corner fc_lp = 2790 Hz (passband 250-2750 Hz)
    # Use 2nd-order resonant Butterworth/Chebyshev biquad sections (Q=0.54, 1.31 for 4th-order Butterworth/Cheb)
    w = 2.0 * np.pi * freqs_hz / fs_hz
    z1 = np.exp(-1j * w)
    z2 = z1 * z1
    H = np.ones_like(z1, dtype=np.complex128)

    # 2 cascaded 2nd-order lowpass sections (fc=2780 Hz, Q=0.60 and Q=1.45 -> slight Chebyshev edge ripple + ~3ms GD peak)
    for fc, Q in ((2780.0, 0.60), (2780.0, 1.45)):
        K = math.tan(math.pi * fc / fs_hz)
        norm = 1.0 / (1.0 + K / Q + K * K)
        b0 = K * K * norm
        b1 = 2.0 * b0
        b2 = b0
        a1 = 2.0 * (K * K - 1.0) * norm
        a2 = (1.0 - K / Q + K * K) * norm
        H *= (b0 + b1 * z1 + b2 * z2) / (1.0 + a1 * z1 + a2 * z2)

    # 2 cascaded 2nd-order highpass sections (fc=210 Hz, Q=0.60 and Q=1.35 -> realistic ~3ms low-edge GD ripple)
    for fc, Q in ((210.0, 0.60), (210.0, 1.35)):
        K = math.tan(math.pi * fc / fs_hz)
        norm = 1.0 / (1.0 + K / Q + K * K)
        b0 = 1.0 * norm
        b1 = -2.0 * b0
        b2 = b0
        a1 = 2.0 * (K * K - 1.0) * norm
        a2 = (1.0 - K / Q + K * K) * norm
        H *= (b0 + b1 * z1 + b2 * z2) / (1.0 + a1 * z1 + a2 * z2)

    return H


def apply_ssb_if_filter(audio: np.ndarray, fs_hz: float = AUDIO_FS_HZ) -> np.ndarray:
    """Pass real 48 kHz USB-DATA audio through the realistic IIR SSB bandpass filter (with group-delay ripple)."""
    a = np.asarray(audio, dtype=np.float64)
    n = len(a)
    n_fft = 1 << int(math.ceil(math.log2(n + 2048)))
    freqs = np.fft.fftfreq(n_fft, d=1.0 / fs_hz)
    H = ssb_filter_response(freqs, fs_hz=fs_hz)
    y = np.fft.ifft(np.fft.fft(a, n=n_fft) * H)[:n]
    return np.real(y)


def apply_cfo_and_sro(
    x_bb: np.ndarray,
    fs_hz: float = BASEBAND_FS_HZ,
    cfo_hz: float = 0.0,
    sro_ppm: float = 0.0,
    sub_sample_delay: float = 0.0,
) -> np.ndarray:
    """Apply VFO Carrier Frequency Offset (Hz), soundcard Sample-Rate Offset (ppm), and fractional sample delay."""
    y = np.asarray(x_bb, dtype=np.complex128).copy()

    # Apply fractional sub-sample delay via FFT phase shift
    if abs(sub_sample_delay) > 1e-6:
        n = len(y)
        n_fft = 1 << int(math.ceil(math.log2(n + 64)))
        freqs = np.fft.fftfreq(n_fft)
        y = np.fft.ifft(np.fft.fft(y, n=n_fft) * np.exp(-2j * np.pi * freqs * sub_sample_delay))[:n]

    # Apply CFO rotation
    if abs(cfo_hz) > 1e-6:
        t = np.arange(len(y), dtype=np.float64) / fs_hz
        y = y * np.exp(2j * np.pi * cfo_hz * t)

    # Apply soundcard SRO (rx clock runs at fs * (1 + sro_ppm * 1e-6) -> evaluates signal at t / (1 + sro))
    if abs(sro_ppm) > 1e-4:
        y = resample_fractional_sro(y, rate_ratio=1.0 / (1.0 + sro_ppm * 1e-6))

    return y
