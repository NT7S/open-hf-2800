"""Abstract waveform interface shared by UW-SC-FDE, W-OFDM, and Phase 2 OTFS."""

from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass
import numpy as np

from ..config import BlankerConfig, ChannelConfig, GearSpec, PAConfig, QRNConfig, SimConfig
from ..pa import PACalibration


@dataclass(frozen=True)
class BurstMetrics:
    """Per-burst Monte Carlo measurement statistics."""

    n_info_bits: int
    n_coded_bits: int
    n_codewords: int
    uncoded_bit_errors: int
    coded_bit_errors: int
    block_errors: int
    turbo_pass0_bit_errors: int  # Uncoded errors after pass 0 (MMSE-FDE)
    turbo_final_bit_errors: int  # Hard errors after final Turbo-FDE pass (before final LDPC hard dec)
    blanked_fraction: float


class WaveformBase(ABC):
    """Unified interface for all open-hf-2800 candidate waveforms."""

    name: str
    short_name: str

    def __init__(self, sim_cfg: SimConfig) -> None:
        self.sim_cfg = sim_cfg

    @abstractmethod
    def default_gears(self) -> list[GearSpec]:
        """Return ordered gearbox specs from G0 (deep weak narrow) to G7 (peak throughput)."""

    @abstractmethod
    def steady_state_info_bps(self, gear: GearSpec) -> float:
        """Exact steady-state net information bit rate (bps) at BLER = 0."""

    @abstractmethod
    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        """Generate a long (>= 60k samples) steady-state unit-RMS complex waveform at fs_hz for PA calibration."""

    @abstractmethod
    def simulate_burst(
        self,
        gear: GearSpec,
        pa: PAConfig,
        pa_cal: PACalibration,
        channel: ChannelConfig,
        qrn: QRNConfig,
        blanker: BlankerConfig,
        snr_pep_db: float,
        rng: np.random.Generator,
        turbo_passes: int | None = None,
    ) -> BurstMetrics:
        """Run one end-to-end TX -> PA -> Watterson -> QRN -> Blanker -> RX/EQ/LDPC burst."""
