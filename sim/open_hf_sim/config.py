"""Configuration dataclasses and canonical ITU-R F.1487 / Part 97 presets."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Literal


@dataclass(frozen=True)
class PAConfig:
    """Rapp Solid-State Power Amplifier (SSPA) model parameters.

    Normalized so A_sat = 1.0 corresponds to rated_pep_w (100 W PEP).
    AM/AM: g(r) = r / (1 + (r / A_sat)^(2p))^(1 / (2p))
    AM/PM: phi(r) = alpha_phi * (r / A_sat)^q1 / (1 + (r / (A_sat * beta_phi))^q2)
    """

    name: str
    rated_pep_w: float = 100.0
    a_sat: float = 1.0
    smoothness_p: float = 2.0
    alpha_phi_rad: float = 0.25
    beta_phi: float = 0.8
    q1: float = 2.0
    q2: float = 2.0
    acpr_limit_dbc: float = -43.0
    acpr_margin_db: float = 0.2  # Calibrate to <= -43.2 dBc for MC headroom
    mask_bw_hz: float = 2800.0
    linear_bypass: bool = False


@dataclass(frozen=True)
class ChannelConfig:
    """ITU-R F.1487 Watterson two-path Rayleigh fading channel parameters."""

    name: str
    delays_ms: tuple[float, ...]
    doppler_spread_hz: float  # 2*sigma_f per ITU-R F.1487
    path_powers: tuple[float, ...] = (0.5, 0.5)
    fading: bool = True
    num_sinusoids: int = 64


@dataclass(frozen=True)
class QRNConfig:
    """Middleton Class A impulsive atmospheric noise parameters.

    A: overlap index (smaller => rarer, spikier lightning crashes).
    gamma: ratio of Gaussian background power to impulsive power (sigma_G^2 / sigma_I^2).
    power_mode:
      - 'total_power': total (Gaussian + impulsive) variance equals nominal N0*fs.
      - 'additive': Gaussian floor equals N0*fs and impulsive power adds sigma_G^2 / gamma.
    """

    name: str
    enabled: bool = False
    overlap_a: float = 0.05
    gamma: float = 0.1
    power_mode: Literal["total_power", "additive"] = "total_power"
    max_m: int = 12


@dataclass(frozen=True)
class BlankerConfig:
    """Pre-FFT time-domain QRN impulse blanker & Huber LLR guard."""

    enabled: bool = True
    stage: Literal["pre_filter", "post_filter", "none"] = "pre_filter"
    threshold_sigma: float = 3.0
    mode: Literal["interp_blank", "soft_clip", "zero_blank"] = "interp_blank"
    llr_clip: float = 20.0
    adaptive_kurtosis: bool = True
    kurtosis_gate: float = 2.5  # Engage blanking only when complex excess kurtosis >= gate


@dataclass(frozen=True)
class GearSpec:
    """One modulation + coding gear in the adaptive fallback gearbox."""

    gear_id: str
    label: str
    modulation: str
    code_rate: float
    narrow_mode: bool = False
    uw_len_override: int | None = None


@dataclass(frozen=True)
class SimConfig:
    """Global baseband RF simulation parameters."""

    fs_hz: float = 19200.0  # Exact 8x for 2400 baud, 48x for 400 baud, 512-FFT -> 37.5 Hz
    ref_noise_bw_hz: float = 2500.0  # Standard HF SNR reference bandwidth (2.5 kHz)
    mask_bw_hz: float = 2800.0  # FCC 47 CFR § 97.307(f)(3)
    acpr_limit_dbc: float = -43.0  # FCC 47 CFR § 97.307(d)
    ldpc_block_bits: int = 576
    ldpc_max_iter: int = 40
    turbo_passes: int = 3  # Pass 0 (MMSE-FDE) + 2 Turbo-FDE soft-IC passes
    perfect_csi: bool = False
    seed: int = 2800


# --- Canonical Hardware Tier PA Presets ---
PA_PRESETS: dict[str, PAConfig] = {
    "tier1_class_ab": PAConfig(
        name="Tier 1: 100W Class AB SSB",
        rated_pep_w=100.0,
        a_sat=1.0,
        smoothness_p=2.2,
        alpha_phi_rad=0.12,
        beta_phi=0.85,
        q1=4.0,
        q2=4.0,
        acpr_limit_dbc=-43.0,
        acpr_margin_db=0.2,
    ),
    "tier2_dpd": PAConfig(
        name="Tier 2: 100W SDR + DPD",
        rated_pep_w=100.0,
        a_sat=1.0,
        smoothness_p=12.0,
        alpha_phi_rad=0.0,
        beta_phi=1.0,
        q1=4.0,
        q2=4.0,
        acpr_limit_dbc=-43.0,
        acpr_margin_db=0.2,
    ),
}

# --- Canonical ITU-R F.1487 Watterson Channel Presets ---
CHANNEL_PRESETS: dict[str, ChannelConfig] = {
    "awgn": ChannelConfig(
        name="AWGN (Reference)",
        delays_ms=(0.0,),
        doppler_spread_hz=0.0,
        path_powers=(1.0,),
        fading=False,
    ),
    "quiet": ChannelConfig(
        name="ITU-R F.1487 Quiet",
        delays_ms=(0.0, 0.5),
        doppler_spread_hz=0.1,
        path_powers=(0.5, 0.5),
        fading=True,
    ),
    "moderate": ChannelConfig(
        name="ITU-R F.1487 Moderate",
        delays_ms=(0.0, 1.0),
        doppler_spread_hz=0.5,
        path_powers=(0.5, 0.5),
        fading=True,
    ),
    "disturbed": ChannelConfig(
        name="ITU-R F.1487 Disturbed",
        delays_ms=(0.0, 2.0),
        doppler_spread_hz=1.0,
        path_powers=(0.5, 0.5),
        fading=True,
    ),
    "nvis": ChannelConfig(
        name="Disturbed NVIS / High-Lat",
        delays_ms=(0.0, 4.0),
        doppler_spread_hz=3.0,
        path_powers=(0.5, 0.5),
        fading=True,
    ),
    "auroral": ChannelConfig(
        name="Severe Auroral / Flutter",
        delays_ms=(0.0, 4.0),
        doppler_spread_hz=6.0,
        path_powers=(0.5, 0.5),
        fading=True,
    ),
}

# --- Canonical Middleton Class A QRN Presets ---
QRN_PRESETS: dict[str, QRNConfig] = {
    "clean": QRNConfig(
        name="Gaussian Only (No QRN)",
        enabled=False,
    ),
    "moderate_qrn": QRNConfig(
        name="Moderate QRN (A=0.05, G=0.1)",
        enabled=True,
        overlap_a=0.05,
        gamma=0.1,
        power_mode="total_power",
    ),
    "summer_40m_qrn": QRNConfig(
        name="Heavy Summer 40m QRN (A=0.01, G=0.01)",
        enabled=True,
        overlap_a=0.01,
        gamma=0.01,
        power_mode="total_power",
    ),
}
