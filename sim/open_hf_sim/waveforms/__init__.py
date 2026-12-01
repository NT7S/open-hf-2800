"""Candidate PHY waveform implementations."""

from .base import BurstMetrics, WaveformBase
from .otfs import OTFSWaveform, isfft, sfft
from .uw_sc_fde import UWSCFDEWaveform, zadoff_chu_sequence
from .w_ofdm import WindowedOFDMWaveform

WAVEFORM_REGISTRY: dict[str, type[WaveformBase]] = {
    "uw_sc_fde": UWSCFDEWaveform,
    "w_ofdm": WindowedOFDMWaveform,
    "otfs": OTFSWaveform,
}

__all__ = [
    "BurstMetrics",
    "WaveformBase",
    "UWSCFDEWaveform",
    "WindowedOFDMWaveform",
    "OTFSWaveform",
    "WAVEFORM_REGISTRY",
    "zadoff_chu_sequence",
    "isfft",
    "sfft",
]
