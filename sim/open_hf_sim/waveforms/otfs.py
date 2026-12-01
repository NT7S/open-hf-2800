"""Phase 2 OTFS (Orthogonal Time Frequency Space) waveform hook.

Provides the clean Delay-Doppler ISFFT/SFFT modulation scaffolding and PA/PAPR calibration
hook conforming to WaveformBase so Phase 2 can drop in Delay-Doppler MP/LMMSE equalization
without changing the benchmark runner, channel suite, PA calibrator, or plotting pipeline.
"""

from __future__ import annotations

import math
import numpy as np

from ..config import BlankerConfig, ChannelConfig, GearSpec, PAConfig, QRNConfig, SimConfig
from ..constellations import get_constellation, map_bits
from ..fec import get_ldpc_code
from ..pa import PACalibration
from .base import BurstMetrics, WaveformBase


def isfft(x_dd: np.ndarray) -> np.ndarray:
    """Inverse Symplectic Finite Fourier Transform: Delay-Doppler (M, N) -> Time-Frequency (M, N)."""
    # FFT along Doppler axis (axis=1), IFFT along Delay axis (axis=0), unitary normalized
    return np.fft.ifft(np.fft.fft(x_dd, axis=1, norm="ortho"), axis=0, norm="ortho")


def sfft(x_tf: np.ndarray) -> np.ndarray:
    """Symplectic Finite Fourier Transform: Time-Frequency (M, N) -> Delay-Doppler (M, N)."""
    return np.fft.fft(np.fft.ifft(x_tf, axis=1, norm="ortho"), axis=0, norm="ortho")


class OTFSWaveform(WaveformBase):
    """Delay-Doppler OTFS waveform hook (TX/PA calibration ready; RX DD-equalizer slated for Phase 2)."""

    name = "OTFS (Delay-Doppler — Phase 2 Hook)"
    short_name = "OTFS"

    N_FFT = 512  # Same 37.5 Hz TF bin grid as W-OFDM for direct comparison inside 2.8 kHz
    N_CP = 160
    N_WIN = 64  # WOLA windowing for clean linear spectral skirts inside 2.8 kHz
    M_DELAY = 64  # 64 active delay bins (+-1200 Hz, matching W-OFDM guard inside 2.8 kHz)
    N_DOPPLER = 8  # 8 Doppler bins (~280 ms frame -> ~3.6 Hz Doppler resolution)
    PILOT_OVERHEAD = 0.125  # Embedded DD impulse + guard region (~12.5% overhead)

    def default_gears(self) -> list[GearSpec]:
        return [
            GearSpec("G1", "OTFS BPSK R1/3", "bpsk", 1.0 / 3.0, narrow_mode=False),
            GearSpec("G2", "OTFS QPSK R1/2", "qpsk", 1.0 / 2.0, narrow_mode=False),
            GearSpec("G3", "OTFS 8-PSK R2/3", "8psk", 2.0 / 3.0, narrow_mode=False),
            GearSpec("G4", "OTFS 16-QAM R3/4", "16qam", 3.0 / 4.0, narrow_mode=False),
            GearSpec("G6", "OTFS 64-QAM R5/6", "64qam", 5.0 / 6.0, narrow_mode=False),
        ]

    def steady_state_info_bps(self, gear: GearSpec) -> float:
        const = get_constellation(gear.modulation)
        ldpc = get_ldpc_code(gear.code_rate)
        t_sym = (self.N_FFT + self.N_CP) / self.sim_cfg.fs_hz
        eff_bins = self.M_DELAY * (1.0 - self.PILOT_OVERHEAD)
        return (eff_bins / t_sym) * const.bits_per_symbol * ldpc.rate

    def generate_calibration_waveform(self, gear: GearSpec, rng: np.random.Generator) -> np.ndarray:
        """Synthesize multi-frame OTFS waveform (ISFFT + Heisenberg/CP-OFDM) for PA/PAPR benchmarking."""
        const = get_constellation(gear.modulation)
        active = list(range(-32, 0)) + list(range(1, 33))
        fft_bins = np.array([b % self.N_FFT for b in active], dtype=np.int32)
        n_frames = 18
        stride = self.N_FFT + self.N_CP
        total_syms = n_frames * self.N_DOPPLER
        scale = float(self.N_FFT) / math.sqrt(float(self.M_DELAY))
        rc_rise = 0.5 * (1.0 - np.cos(np.pi * (np.arange(self.N_WIN) + 0.5) / float(self.N_WIN)))
        rc_fall = rc_rise[::-1]

        out = np.zeros(total_syms * stride + self.N_WIN, dtype=np.complex128)
        sym_cursor = 0
        for _ in range(n_frames):
            bits = rng.integers(
                0, 2, size=self.M_DELAY * self.N_DOPPLER * const.bits_per_symbol, dtype=np.uint8
            )
            x_dd = map_bits(bits, const).reshape(self.M_DELAY, self.N_DOPPLER)
            x_tf = isfft(x_dd)  # (M_DELAY, N_DOPPLER)
            X_full = np.zeros((self.N_DOPPLER, self.N_FFT), dtype=np.complex128)
            X_full[:, fft_bins] = x_tf.T
            time_core = np.fft.ifft(X_full, axis=1) * scale
            cp = time_core[:, -self.N_CP :]
            post = time_core[:, : self.N_WIN]
            sym_ext = np.concatenate([cp, time_core, post], axis=1)
            sym_ext[:, : self.N_WIN] *= rc_rise[None, :]
            sym_ext[:, -self.N_WIN :] *= rc_fall[None, :]
            for s in range(self.N_DOPPLER):
                st = sym_cursor * stride
                out[st : st + stride + self.N_WIN] += sym_ext[s]
                sym_cursor += 1

        # Apply matching linear-phase TX subband filter (flat +-1200 Hz, >65 dB stopband outside 2.8 kHz)
        n_taps = 193
        n_arr = np.arange(n_taps, dtype=np.float64) - (n_taps - 1) / 2.0
        fc = 1310.0 / self.sim_cfg.fs_hz
        h_tx = 2.0 * fc * np.sinc(2.0 * fc * n_arr) * np.blackman(n_taps)
        h_tx /= np.sum(h_tx)
        out = np.convolve(out, h_tx, mode="same")

        tx = out[stride:-stride]
        tx /= np.sqrt(float(np.mean(tx.real ** 2 + tx.imag ** 2)))
        return tx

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
        raise NotImplementedError(
            "OTFS Delay-Doppler MP/LMMSE receiver is scheduled for Phase 2. "
            "TX synthesis and PA/PAPR calibration are already active via generate_calibration_waveform()."
        )
