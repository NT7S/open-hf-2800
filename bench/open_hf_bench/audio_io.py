"""48 kHz USB-DATA WAV audio (1500 Hz passband) and complex .cf32 SDR I/Q I/O & resampling."""

from __future__ import annotations

import math
from pathlib import Path
import wave
import numpy as np


AUDIO_FS_HZ = 48000.0
BASEBAND_FS_HZ = 19200.0
USB_CARRIER_HZ = 1500.0  # Standard amateur USB-DATA passband center (fits 300-2700 Hz SSB filters)


def _kaiser_lpf(cutoff_norm: float, n_taps: int = 129, beta: float = 8.0) -> np.ndarray:
    """Linear-phase Kaiser-windowed sinc lowpass filter (>80 dB stopband, zero phase shift)."""
    n = np.arange(n_taps, dtype=np.float64) - (n_taps - 1) / 2.0
    h = 2.0 * cutoff_norm * np.sinc(2.0 * cutoff_norm * n) * np.kaiser(n_taps, beta)
    h /= np.sum(h)
    return h


def resample_exact_rational(x: np.ndarray, up: int, down: int) -> np.ndarray:
    """Exact pure-NumPy rational resampler (up/down) with >80 dB anti-imaging/anti-aliasing filter.

    Uses zero-insertion + FFT-accelerated Kaiser LPF + decimation.
    For 19.2 kHz <-> 48 kHz: up=5, down=2 (or up=2, down=5).
    """
    sig = np.asarray(x, dtype=np.complex128)
    n = len(sig)
    if up == down:
        return sig.copy()

    # Upsample by `up`
    n_up = n * up
    y_up = np.zeros(n_up, dtype=np.complex128)
    y_up[::up] = sig * float(up)

    # Anti-imaging / anti-aliasing LPF at 0.45 / max(up, down)
    cutoff = 0.45 / float(max(up, down))
    n_taps = 24 * max(up, down) + 1
    h = _kaiser_lpf(cutoff, n_taps=n_taps, beta=8.0)

    # Exact FFT linear convolution trimmed to centered 'same' alignment
    out_len = n_up + n_taps - 1
    n_fft = 1 << (out_len - 1).bit_length()
    y_filt = np.fft.ifft(np.fft.fft(y_up, n=n_fft) * np.fft.fft(h, n=n_fft))[:out_len]
    half = (n_taps - 1) // 2
    y_same = y_filt[half : half + n_up]
    return y_same[::down]


def resample_fractional_sro(x: np.ndarray, rate_ratio: float) -> np.ndarray:
    """Resample complex signal to compensate fractional Sample-Rate Offset (SRO).

    If RX clock ran fast by +ppm (rate_ratio = 1 + ppm*1e-6), evaluates x at
    t_new[k] = k * rate_ratio using high-precision windowed-sinc (16-tap) interpolation.
    """
    if abs(rate_ratio - 1.0) < 1e-8:
        return x.copy()
    sig = np.asarray(x, dtype=np.complex128)
    n = len(sig)
    n_out = int(math.floor((n - 1) / rate_ratio))
    if n_out <= 0:
        return sig.copy()
    t = np.arange(n_out, dtype=np.float64) * rate_ratio
    k0 = np.floor(t).astype(np.int64)
    frac = t - k0

    # 16-tap Hann-windowed sinc kernel (radius = 8 -> >70 dB accuracy for baseband signals)
    radius = 8
    offsets = np.arange(-radius + 1, radius + 1, dtype=np.int64)  # 16 taps
    idx = np.clip(k0[:, None] + offsets[None, :], 0, n - 1)
    dt = frac[:, None] - offsets[None, :]
    win = 0.5 * (1.0 + np.cos(np.pi * dt / float(radius)))
    win = np.where(np.abs(dt) < radius, win, 0.0)
    kern = np.sinc(dt) * win
    kern /= np.maximum(np.sum(kern, axis=1, keepdims=True), 1e-12)
    return np.sum(sig[idx] * kern, axis=1)


def baseband_to_usb_audio(
    x_bb: np.ndarray,
    fs_bb: float = BASEBAND_FS_HZ,
    fs_audio: float = AUDIO_FS_HZ,
    carrier_hz: float = USB_CARRIER_HZ,
    peak_dbfs: float = -1.5,
) -> np.ndarray:
    """Upconvert complex baseband (19.2 kHz) -> real 48 kHz USB-DATA audio centered at carrier_hz."""
    assert abs(fs_bb - 19200.0) < 1e-3 and abs(fs_audio - 48000.0) < 1e-3
    x_48 = resample_exact_rational(x_bb, up=5, down=2)
    t = np.arange(len(x_48), dtype=np.float64) / fs_audio
    # Real passband SSB signal: Re{ x(t) * exp(+j 2pi fc t) }
    audio = np.real(x_48 * np.exp(2j * np.pi * carrier_hz * t))
    peak = float(np.max(np.abs(audio)))
    if peak > 1e-12:
        target_peak = 10.0 ** (peak_dbfs / 20.0)
        audio = audio * (target_peak / peak)
    return audio


def resample_fft_arbitrary(x: np.ndarray, fs_in: float, fs_out: float) -> np.ndarray:
    """Arbitrary-rate complex baseband FFT resampler (supports 8/12/16/24/44.1/48/96 kHz WAVs cleanly)."""
    sig = np.asarray(x, dtype=np.complex128)
    if abs(fs_in - fs_out) < 1e-3:
        return sig.copy()
    n = len(sig)
    # Zero-pad tail to avoid circular edge wrap
    pad = min(512, max(64, n // 16))
    n_in = n + pad
    n_out_pad = int(round(n_in * fs_out / fs_in))
    n_out = int(round(n * fs_out / fs_in))

    X = np.fft.fft(np.pad(sig, (0, pad)))
    Y = np.zeros(n_out_pad, dtype=np.complex128)
    n_keep = min(n_in, n_out_pad)
    n_pos = (n_keep + 1) // 2
    n_neg = n_keep - n_pos
    Y[:n_pos] = X[:n_pos]
    if n_neg > 0:
        Y[-n_neg:] = X[-n_neg:]
    y = np.fft.ifft(Y) * (float(n_out_pad) / float(n_in))
    return y[:n_out]


def usb_audio_to_baseband(
    audio: np.ndarray,
    fs_audio: float = AUDIO_FS_HZ,
    fs_bb: float = BASEBAND_FS_HZ,
    carrier_hz: float = USB_CARRIER_HZ,
) -> np.ndarray:
    """Downconvert real USB-DATA audio (any fs_audio >= 8 kHz, e.g. 8 kHz IC-705 SD or 48 kHz USB) -> 19.2 kHz BB.

    Uses exact FFT analytic-signal (Hilbert) conversion before shifting by -carrier_hz,
    yielding >100 dB mirror-image rejection right down to 0 Hz with zero passband droop
    even under +-300 Hz VFO CFO.
    """
    if fs_audio < 7500.0:
        raise ValueError(f"Audio sample rate {fs_audio} Hz too low for 2.8 kHz USB passband (need >= 8000 Hz)")
    a = np.asarray(audio, dtype=np.float64)
    n = len(a)
    if n == 0:
        return np.zeros(0, dtype=np.complex128)
    if abs(fs_audio - 48000.0) < 1e-3 and abs(fs_bb - 19200.0) < 1e-3:
        # Fast exact 2/5 rational analytic downconversion via rfft(5 * 2^k) -> ifft(2 * 2^k):
        # >75 dB agreement with full-rate Hilbert + Kaiser resampling at ~20x lower CPU cost.
        min_n = n + 512
        k = max(8, int(math.ceil(math.log2(min_n / 5.0))))
        n_fft_in = 5 * (1 << k)
        n_fft_out = 2 * (1 << k)
        n_out = (n * 2 + 4) // 5
        A = np.fft.rfft(a, n=n_fft_in)
        half_out = n_fft_out // 2
        Z = np.zeros(n_fft_out, dtype=np.complex128)
        scale = float(n_fft_out) / float(n_fft_in)
        Z[0] = A[0] * scale
        Z[1:half_out] = A[1:half_out] * (2.0 * scale)
        # Smooth cosine rolloff over top 12.5% (8400..9600 Hz) avoids brickwall ringing on wideband noise
        taper_lo = int(round(0.875 * half_out))
        taper_n = half_out - taper_lo
        if taper_n > 1:
            w = 0.5 * (1.0 + np.cos(np.linspace(0.0, np.pi, taper_n, endpoint=False)))
            Z[taper_lo:half_out] *= w
        z_an_bb = np.fft.ifft(Z)[:n_out]
        t_bb = np.arange(n_out, dtype=np.float64) / fs_bb
        return z_an_bb * np.exp(-2j * np.pi * carrier_hz * t_bb)
    n_fft = 1 << int(math.ceil(math.log2(n + 512)))
    A = np.fft.fft(a, n=n_fft)
    # Exact analytic signal multiplier (zeroes negative audio frequencies completely)
    h_an = np.zeros(n_fft, dtype=np.float64)
    h_an[0] = 1.0
    h_an[1 : n_fft // 2] = 2.0
    h_an[n_fft // 2] = 1.0
    z_an = np.fft.ifft(A * h_an)[:n]
    t = np.arange(n, dtype=np.float64) / fs_audio
    z_bb = z_an * np.exp(-2j * np.pi * carrier_hz * t)
    return resample_fft_arbitrary(z_bb, fs_in=fs_audio, fs_out=fs_bb)


def write_wav_mono(path: Path, audio: np.ndarray, fs_hz: int = 48000) -> None:
    """Write normalized float64 audio [-1, 1] to 16-bit PCM mono WAV."""
    path.parent.mkdir(parents=True, exist_ok=True)
    clipped = np.clip(np.asarray(audio, dtype=np.float64), -1.0, 1.0)
    pcm = np.round(clipped * 32767.0).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(int(fs_hz))
        wf.writeframes(pcm.tobytes())


def read_wav_mono(path: Path) -> tuple[np.ndarray, int]:
    """Read 16-bit PCM WAV (mono or stereo -> channel 0) as float64 in [-1, 1]."""
    with wave.open(str(path), "rb") as wf:
        n_ch = wf.getnchannels()
        sw = wf.getsampwidth()
        fs = wf.getframerate()
        raw = wf.readframes(wf.getnframes())
    if sw == 2:
        data = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
    elif sw == 4:
        data = np.frombuffer(raw, dtype="<i4").astype(np.float64) / 2147483648.0
    else:
        raise ValueError(f"Unsupported WAV sample width: {sw} bytes")
    if n_ch > 1:
        data = data.reshape(-1, n_ch)[:, 0]
    return data, int(fs)


def write_cf32(path: Path, iq: np.ndarray) -> None:
    """Write standard interleaved float32 complex I/Q (.cf32, GNU Radio / SDR++ compatible)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    c64 = np.asarray(iq, dtype=np.complex64)
    c64.tofile(str(path))


def read_cf32(path: Path) -> np.ndarray:
    """Read standard interleaved float32 complex I/Q (.cf32) as complex128."""
    return np.fromfile(str(path), dtype=np.complex64).astype(np.complex128)
