"""Candidate PHY waveform implementations."""

from .base import BurstMetrics, WaveformBase
from .mimo_sc_fde import MIMOUWSCFDEWaveform
from .otfs import OTFSWaveform, dd_to_time_zak, isfft, sfft, time_to_dd_zak
from .uw_sc_fde import UWSCFDEWaveform, zadoff_chu_sequence
from .w_ofdm import WindowedOFDMWaveform

WAVEFORM_REGISTRY: dict[str, type[WaveformBase]] = {
    "uw_sc_fde": UWSCFDEWaveform,
    "w_ofdm": WindowedOFDMWaveform,
    "otfs": OTFSWaveform,
    "mimo_2x2": MIMOUWSCFDEWaveform,
}

__all__ = [
    "BurstMetrics",
    "WaveformBase",
    "UWSCFDEWaveform",
    "WindowedOFDMWaveform",
    "OTFSWaveform",
    "MIMOUWSCFDEWaveform",
    "WAVEFORM_REGISTRY",
    "zadoff_chu_sequence",
    "isfft",
    "sfft",
    "dd_to_time_zak",
    "time_to_dd_zak",
]
