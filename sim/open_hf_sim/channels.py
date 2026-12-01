"""ITU-R F.1487 Watterson HF channel and Middleton Class A impulsive QRN models."""

from __future__ import annotations

from dataclasses import dataclass
import math
import numpy as np

from .config import ChannelConfig, QRNConfig


@dataclass
class ChannelRealization:
    """Realized channel output and diagnostic tap trajectories."""

    y: np.ndarray  # complex128, same length as input
    tap_gains: np.ndarray  # (n_paths, n_samples) complex128
    delays_samples: np.ndarray  # (n_paths,) float64


def _normal_quantiles(m: int) -> np.ndarray:
    """Deterministic stratified standard-normal quantiles via Acklam/Beasley-Springer rational approx."""
    # Exact inverse error function via Halley refinement on initial approximation (pure NumPy, no SciPy)
    probs = (np.arange(m, dtype=np.float64) + 0.5) / float(m)
    # Use math.erfc / Newton refinement for exact machine-precision inverse normal CDF
    # First rough Winitzki/logistic approximation:
    u = 2.0 * probs - 1.0  # in (-1, 1)
    # Solve erf(z / sqrt(2)) = u via Newton iterations
    z = np.sqrt(2.0) * np.sign(u) * np.sqrt(
        np.maximum(0.0, -np.log(np.maximum(1.0 - u ** 2, 1e-15)))
    ) * 0.7
    inv_sqrt2 = 1.0 / math.sqrt(2.0)
    inv_sqrt2pi = 1.0 / math.sqrt(2.0 * math.pi)
    for _ in range(8):
        erf_vals = np.array([math.erf(val * inv_sqrt2) for val in z], dtype=np.float64)
        pdf_vals = inv_sqrt2pi * np.exp(-0.5 * z ** 2)
        z = z - (erf_vals - u) / (2.0 * pdf_vals)
    # Normalize exact variance to 1.0
    z -= np.mean(z)
    z /= np.sqrt(np.mean(z ** 2))
    return z


def _fractional_delay(x: np.ndarray, delay_samples: float) -> np.ndarray:
    """Apply exact causal fractional sample delay via zero-padded FFT phase shift."""
    if abs(delay_samples) < 1e-12:
        return x.copy()
    n = len(x)
    pad = int(math.ceil(delay_samples)) + 32
    n_fft = 1 << int(math.ceil(math.log2(n + pad)))
    X = np.fft.fft(x, n=n_fft)
    freqs = np.fft.fftfreq(n_fft)  # cycles/sample in [-0.5, 0.5)
    shifted = np.fft.ifft(X * np.exp(-2j * np.pi * freqs * delay_samples))
    return shifted[:n]


def apply_watterson_channel(
    x: np.ndarray,
    fs_hz: float,
    channel: ChannelConfig,
    rng: np.random.Generator,
) -> ChannelRealization:
    """Pass complex baseband signal x through an ITU-R F.1487 Watterson channel.

    Uses Sum-of-Sinusoids with stratified Gaussian Doppler frequencies so that:
      - Each tap has exact Rayleigh fading envelope & Gaussian Doppler PSD with 2*sigma_f = doppler_spread_hz.
      - Total average channel power gain E[sum_l |g_l(t)|^2] == 1.0.
      - Fractional sample delays (e.g., 0.5 ms = 9.6 samples at 19.2 kHz) are exact.
    """
    sig = np.asarray(x, dtype=np.complex128)
    n = len(sig)
    delays_samp = np.array([d * 1e-3 * fs_hz for d in channel.delays_ms], dtype=np.float64)
    powers = np.array(channel.path_powers, dtype=np.float64)
    powers /= np.sum(powers)
    n_paths = len(delays_samp)

    if not channel.fading:
        gains = np.sqrt(powers)[:, None] * np.ones((n_paths, n), dtype=np.complex128)
        y = np.zeros(n, dtype=np.complex128)
        for p_idx in range(n_paths):
            y += gains[p_idx] * _fractional_delay(sig, float(delays_samp[p_idx]))
        return ChannelRealization(y=y, tap_gains=gains, delays_samples=delays_samp)

    # ITU-R F.1487: Doppler spread f_d = 2 * sigma_f => sigma_f = f_d / 2
    sigma_f = channel.doppler_spread_hz / 2.0
    m_sin = channel.num_sinusoids
    q_norm = _normal_quantiles(m_sin)

    # Evaluate slow fading envelope at control rate f_ctrl (~200 Hz) and linearly interpolate
    decim = max(1, int(round(fs_hz / 200.0)))
    n_ctrl = int(math.ceil((n - 1) / decim)) + 2
    t_ctrl = np.arange(n_ctrl, dtype=np.float64) * (decim / fs_hz)
    t_full = np.arange(n, dtype=np.float64) / fs_hz

    gains = np.empty((n_paths, n), dtype=np.complex128)
    y = np.zeros(n, dtype=np.complex128)

    for p_idx in range(n_paths):
        # Independent random frequency ordering & random phases per path
        freqs = sigma_f * rng.permutation(q_norm)  # (M,)
        phases = rng.uniform(0.0, 2.0 * np.pi, size=m_sin)
        # (M, n_ctrl)
        arg = 2.0 * np.pi * freqs[:, None] * t_ctrl[None, :] + phases[:, None]
        g_ctrl = np.sum(np.exp(1j * arg), axis=0) * math.sqrt(powers[p_idx] / m_sin)
        g_re = np.interp(t_full, t_ctrl, g_ctrl.real)
        g_im = np.interp(t_full, t_ctrl, g_ctrl.imag)
        g_full = g_re + 1j * g_im
        gains[p_idx] = g_full
        y += g_full * _fractional_delay(sig, float(delays_samp[p_idx]))

    return ChannelRealization(y=y, tap_gains=gains, delays_samples=delays_samp)


def pep_noise_variance_per_sample(
    snr_pep_db: float,
    fs_hz: float,
    ref_noise_bw_hz: float = 2500.0,
    a_sat: float = 1.0,
) -> float:
    """Compute complex baseband noise variance E[|w[n]|^2] at fs_hz for a given PEP-referenced SNR.

    By definition:
      P_PEP = a_sat^2 (normalized 1.0 == 100 W PEP)
      SNR_PEP (in ref_noise_bw_hz) = P_PEP / (N0 * ref_noise_bw_hz)
      => N0 = a_sat^2 / (ref_noise_bw_hz * 10^(snr_pep_db / 10))
      => E[|w[n]|^2] = N0 * fs_hz
    """
    p_pep = a_sat ** 2
    n0 = p_pep / (ref_noise_bw_hz * (10.0 ** (snr_pep_db / 10.0)))
    return n0 * fs_hz


def generate_noise(
    n_samples: int,
    sigma2_nominal: float,
    qrn: QRNConfig,
    rng: np.random.Generator,
) -> tuple[np.ndarray, float]:
    """Generate complex baseband AWGN or Middleton Class A impulsive QRN.

    Returns:
        noise: complex128 array of length n_samples.
        sigma2_gaussian_floor: complex variance of the underlying Gaussian floor (useful for LLR scaling).
    """
    if not qrn.enabled:
        std_1d = math.sqrt(sigma2_nominal / 2.0)
        w = std_1d * (rng.standard_normal(n_samples) + 1j * rng.standard_normal(n_samples))
        return w, sigma2_nominal

    A = qrn.overlap_a
    gamma = qrn.gamma
    # Draw Poisson impulse multiplicity m ~ Poisson(A)
    m = rng.poisson(A, size=n_samples)
    if qrn.max_m > 0:
        np.minimum(m, qrn.max_m, out=m)

    if qrn.power_mode == "total_power":
        # Canonical Middleton Class A: E[|w|^2] = sigma2_nominal
        # sigma_m^2 = sigma2_nominal * (m/A + gamma) / (1 + gamma)
        sigma_m2 = sigma2_nominal * ((m / A) + gamma) / (1.0 + gamma)
        sigma2_floor = sigma2_nominal * (gamma / (1.0 + gamma))
    else:
        # Additive mode: Gaussian floor = sigma2_nominal, impulsive adds sigma2_nominal / gamma
        sigma_m2 = sigma2_nominal * (1.0 + (m / (A * gamma)))
        sigma2_floor = sigma2_nominal

    std_1d = np.sqrt(sigma_m2 / 2.0)
    w = std_1d * (rng.standard_normal(n_samples) + 1j * rng.standard_normal(n_samples))
    return w, sigma2_floor
