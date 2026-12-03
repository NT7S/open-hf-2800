"""Pluggable Cross-Platform Audio + Universal PTT Rig Backends for open-hf-2800 Phase 3.

Supports four interchangeable audio/RF backends:
  1. SimHFChannelHub / SimRigBackend: In-memory half-duplex HF RF medium with dynamic
     ITU-R Watterson fading, SNR profiles, Middleton Class A QRN, CFO, SRO, and T/R delay.
  2. UdpAudioBackend: Real-time 48 kHz burst transport over UDP for local/LAN two-daemon tests.
  3. SoundDeviceBackend: Cross-platform (Windows WASAPI/MME, Linux PipeWire/ALSA, macOS CoreAudio)
     live 48 kHz audio via `python-sounddevice` (PortAudio) + continuous ZC preamble RX detector.
  4. PipeWireCivBackend: Zero-pip-dep Linux PipeWire (`paplay`/`parecord`) + ZC preamble RX detector.

Universal PTT Drivers (Windows, Linux, macOS):
  - RigctldPtt: Hamlib `rigctld` TCP (250+ rigs)
  - FlrigPtt:   FLRIG XML-RPC TCP (`localhost:12345`, zero external deps)
  - SerialPtt:  Hardware RTS / DTR serial pin keying via `pyserial` (Digirig, SCU-17, Yaesu/Kenwood)
  - CivPtt:     Direct Icom CI-V serial PTT (pure-stdlib Linux `termios` OR cross-platform `pyserial`)
  - VoxPtt:     No-op driver for SignaLink USB / DATA-VOX interfaces
"""

from __future__ import annotations

from dataclasses import dataclass
import atexit
import math
import os
from pathlib import Path
import queue
import select
import socket
import struct
import subprocess
import sys
import threading
import time
from typing import Any, Callable
import xmlrpc.client
import numpy as np

try:
    import fcntl
    import termios
    _HAS_TERMIOS = True
except ImportError:  # Windows
    fcntl = None  # type: ignore[assignment]
    termios = None  # type: ignore[assignment]
    _HAS_TERMIOS = False

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample  # noqa: E402
from open_hf_sim.config import CHANNEL_PRESETS, QRNConfig  # noqa: E402
from open_hf_bench.audio_io import AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ, usb_audio_to_baseband  # noqa: E402
from open_hf_bench.framing import bits_to_bytes, unpack_header  # noqa: E402
from open_hf_bench.impairments import apply_cfo_and_sro  # noqa: E402
from open_hf_bench.modem import BenchModem, _sample_symbols_fractional  # noqa: E402
from open_hf_bench.sync import (  # noqa: E402
    _fast_matched_filter_bb,
    acquire_preamble,
    track_fine_cfo_and_sro_from_uws,
)


DEFAULT_NARROW_SLOTS_HZ: tuple[float, ...] = (600.0, 1150.0, 1700.0, 2250.0)


@dataclass
class RxBurstPacket:
    """One captured burst delivered by a RigBackend to the L2 receiver."""

    samples: np.ndarray  # Complex128 baseband (19.2 kHz) OR float64 real USB audio (48 kHz)
    is_baseband: bool
    fs_hz: float
    timestamp: float
    carrier_hz: float = USB_CARRIER_HZ
    mode_hint: str = "auto"  # 'auto', 'wide', or 'narrow'
    header_precheck_ok: bool = True


class BaseRigBackend:
    """Abstract half-duplex radio/audio backend."""

    _manual_freq_hz: float | None = None

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        raise NotImplementedError

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        raise NotImplementedError

    def is_rx_active(self) -> bool:
        """True if an incoming RF burst is currently being received (prevents timeout self-collisions)."""
        return False

    def set_manual_freq_hz(self, freq_hz: float | None) -> None:
        self._manual_freq_hz = float(freq_hz) if (freq_hz is not None and freq_hz > 0) else None

    def get_dial_freq_hz(self) -> float | None:
        """Return transceiver dial frequency in Hz (from CAT if available, else manual fallback)."""
        return self._manual_freq_hz

    def get_narrow_slots_hz(self) -> list[float]:
        """Return active multi-slot 500 Hz RX center frequencies, or [] for single-carrier 1500 Hz mode."""
        return []

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        """Sample live RX audio for `duration_sec` and return (peak, rms), or None if not a live audio backend."""
        return None

    def close(self) -> None:
        pass


# ---------------------------------------------------------------------------
# Continuous Sliding-Window ZC Preamble RX Segmenter (Works Down to -12 dB SNR!)
# ---------------------------------------------------------------------------


class StreamingBurstDetector:
    """Continuous 48 kHz audio burst detector driven by ZC preamble correlation + header length.

    Unlike energy-only squelch (which is blind below ~+6 dB SNR on noisy HF bands and adds
    300 ms silence-hang latency), this detector runs periodic FFT ZC preamble acquisition
    over a rolling 1.6 s audio ring buffer:
      - Acquires signals buried down to -12 dB SNR (Narrow) / -8 dB SNR (Wide)
      - Decodes the rugged 24-byte BurstHeader as soon as header samples arrive to learn the
        EXACT payload length (zero mid-burst QSB cutoff, zero wasted hang-timer latency!)
      - Emits cleanly framed 48 kHz RxBurstPackets ready for HARQPhyModem.
    """

    def __init__(
        self,
        fs_audio: float = AUDIO_FS_HZ,
        carrier_hz: float = USB_CARRIER_HZ,
        max_cfo_hz: float = 250.0,
        scan_interval_sec: float = 0.25,
        check_narrow_every: int = 2,
        enable_wide: bool = True,
        enable_narrow: bool = True,
    ) -> None:
        self.fs_audio = float(fs_audio)
        self.carrier_hz = float(carrier_hz)
        self.max_cfo_hz = float(max_cfo_hz)
        self.scan_step_samples = max(1, int(round(scan_interval_sec * self.fs_audio)))
        self.check_narrow_every = max(1, int(check_narrow_every))
        self.enable_wide = bool(enable_wide)
        self.enable_narrow = bool(enable_narrow)
        self._bench = BenchModem()

        # Rolling buffer state (all indices relative to self._buf_start_abs)
        self._buf = np.zeros(0, dtype=np.float64)
        self._buf_start_abs: int = 0
        self._samples_since_scan: int = 0
        self._scan_count: int = 0

        # Active burst capture state
        self._active: bool = False
        self._burst_start_abs: int = 0
        self._payload_start_abs: int = 0
        self._active_narrow: bool = False
        self._active_cfo: float = 0.0
        self._header_parsed: bool = False
        self._header_ok: bool = False
        self._target_end_abs: int = 0
        self._ignore_before_abs: int = 0

    def reset(self) -> None:
        """Clear rolling buffer (call when TX starts/stops so monitor audio never triggers RX)."""
        self._buf = np.zeros(0, dtype=np.float64)
        self._buf_start_abs = max(self._buf_start_abs, self._ignore_before_abs)
        self._ignore_before_abs = self._buf_start_abs
        self._samples_since_scan = 0
        self._active = False
        self._header_parsed = False

    def _try_parse_header_end(self) -> None:
        """Once header samples have arrived, decode BurstHeader to find the exact burst end sample."""
        baud, alpha, sps, n_data, n_uw, hdr_blk, l_pre, l_post = self._bench._mode_geom(self._active_narrow)
        n_block = n_data + n_uw
        # Samples needed after payload_start to decode header (plus RRC tail margin)
        hdr_dur_sec = (n_uw + hdr_blk * n_block + 32) / baud
        hdr_end_abs = self._payload_start_abs + int(math.ceil(hdr_dur_sec * self.fs_audio))
        cur_end_abs = self._buf_start_abs + len(self._buf)
        if cur_end_abs < hdr_end_abs:
            return

        seg_start = max(0, self._burst_start_abs - self._buf_start_abs)
        seg_end = min(len(self._buf), hdr_end_abs - self._buf_start_abs)
        seg = self._buf[seg_start:seg_end]
        # Re-anchor payload start inside bb (pad 50 ms on edges so FFT Hilbert has zero step transient!)
        pad_n = int(0.05 * self.fs_audio)
        seg_pad = np.concatenate([np.zeros(pad_n, dtype=np.float64), seg, np.zeros(pad_n, dtype=np.float64)])
        bb = usb_audio_to_baseband(seg_pad, fs_audio=self.fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=self.carrier_hz)

        # Re-anchor payload start inside padded bb
        pay_rel_audio = (self._payload_start_abs - (self._buf_start_abs + seg_start)) + pad_n
        pay_rel_bb = pay_rel_audio * (BASEBAND_FS_HZ / self.fs_audio)
        t_all = np.arange(len(bb), dtype=np.float64) / BASEBAND_FS_HZ
        bb_c1 = bb * np.exp(-2j * np.pi * self._active_cfo * t_all)
        trk = track_fine_cfo_and_sro_from_uws(
            bb_c1, pay_rel_bb, hdr_blk, n_data, n_uw, baud, alpha, BASEBAND_FS_HZ, self._bench.ZC_ROOT
        )
        cfo = self._active_cfo + trk.fine_cfo_hz
        mf = _fast_matched_filter_bb(bb * np.exp(-2j * np.pi * cfo * t_all), sps=sps, alpha=alpha, span_symbols=self._bench.RRC_SPAN_SYM)
        hdr_syms = _sample_symbols_fractional(mf, pay_rel_bb, n_uw + hdr_blk * n_block, sps)
        hdr_bits, _, _, _, _, _ = self._bench._equalize_and_decode_blocks(
            hdr_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", "1/3", 1, 0x2800, turbo_passes=2, llr_clip=20.0
        )
        hdr, ok = unpack_header(bits_to_bytes(hdr_bits))
        if not ok:
            # Fallback: re-acquire preamble on the complete padded header capture to recover from any coarse
            # timing/CFO offset before deciding whether this was a true false trigger!
            resync = acquire_preamble(bb, fs_hz=BASEBAND_FS_HZ, narrow_mode=self._active_narrow, max_cfo_hz=self.max_cfo_hz, threshold_z=24.0)
            if resync.detected:
                pay_rel_bb = resync.payload_start_sample_bb
                self._payload_start_abs = (self._buf_start_abs + seg_start) + int(round(pay_rel_bb * (self.fs_audio / BASEBAND_FS_HZ))) - pad_n
                self._active_cfo = resync.cfo_hz
                bb_c1 = bb * np.exp(-2j * np.pi * self._active_cfo * t_all)
                trk = track_fine_cfo_and_sro_from_uws(
                    bb_c1, pay_rel_bb, hdr_blk, n_data, n_uw, baud, alpha, BASEBAND_FS_HZ, self._bench.ZC_ROOT
                )
                cfo = self._active_cfo + trk.fine_cfo_hz
                mf = _fast_matched_filter_bb(bb * np.exp(-2j * np.pi * cfo * t_all), sps=sps, alpha=alpha, span_symbols=self._bench.RRC_SPAN_SYM)
                hdr_syms = _sample_symbols_fractional(mf, pay_rel_bb, n_uw + hdr_blk * n_block, sps)
                hdr_bits, _, _, _, _, _ = self._bench._equalize_and_decode_blocks(
                    hdr_syms, hdr_blk, n_data, n_uw, l_pre, l_post, "pi2_bpsk", "1/3", 1, 0x2800, turbo_passes=2, llr_clip=20.0
                )
                hdr, ok = unpack_header(bits_to_bytes(hdr_bits))
        self._header_parsed = True
        self._header_ok = bool(ok and hdr is not None)
        if self._header_ok and hdr is not None:
            n_tot_blk = hdr_blk + hdr.n_payload_blocks
            total_dur_sec = (n_uw + n_tot_blk * n_block + 36) / baud + 0.08
            self._target_end_abs = self._payload_start_abs + int(math.ceil(total_dur_sec * self.fs_audio))
        else:
            # Header CRC failed (e.g. false trigger or corrupted header): release slot immediately instead
            # of locking blind for the full 5.5 s fallback window!
            self._target_end_abs = hdr_end_abs

    def push(
        self,
        chunk: np.ndarray,
        shared_bb_1500: np.ndarray | None = None,
        shared_bb_start_abs: int = 0,
        shared_carrier_hz: float = USB_CARRIER_HZ,
    ) -> list[RxBurstPacket]:
        """Feed a contiguous 48 kHz mono float64 audio chunk; returns any completed RxBurstPackets."""
        c = np.asarray(chunk, dtype=np.float64)
        if len(c) == 0:
            return []
        self._buf = np.concatenate([self._buf, c]) if len(self._buf) else c.copy()
        self._samples_since_scan += len(c)
        emitted: list[RxBurstPacket] = []

        # Cap idle rolling buffer to 1.8 s so memory stays tiny
        if not self._active:
            max_idle = int(1.8 * self.fs_audio)
            if len(self._buf) > max_idle:
                drop = len(self._buf) - max_idle
                self._buf = self._buf[drop:]
                self._buf_start_abs += drop

        # If actively capturing a detected burst, check header length and completion!
        if self._active:
            if not self._header_parsed:
                self._try_parse_header_end()
            cur_end_abs = self._buf_start_abs + len(self._buf)
            if cur_end_abs >= self._target_end_abs:
                s0 = max(0, self._burst_start_abs - self._buf_start_abs)
                s1 = min(len(self._buf), self._target_end_abs - self._buf_start_abs)
                burst = self._buf[s0:s1].copy()
                # Pad 100 ms silence lead/tail for clean matched-filter edge behavior
                pad = np.zeros(int(0.10 * self.fs_audio), dtype=np.float64)
                emitted.append(
                    RxBurstPacket(
                        samples=np.concatenate([pad, burst, pad]),
                        is_baseband=False,
                        fs_hz=self.fs_audio,
                        timestamp=time.monotonic(),
                        carrier_hz=self.carrier_hz,
                        mode_hint="narrow" if self._active_narrow else "wide",
                        header_precheck_ok=self._header_ok,
                    )
                )
                # Advance past this burst so the same preamble is never double-triggered!
                self._ignore_before_abs = self._target_end_abs - int(0.05 * self.fs_audio)
                keep_from = max(0, s1 - int(0.15 * self.fs_audio))
                self._buf = self._buf[keep_from:]
                self._buf_start_abs += keep_from
                self._active = False
                self._header_parsed = False
                self._samples_since_scan = 0
            return emitted

        # Idle scan: run fast FFT ZC preamble acquisition every scan_interval_sec
        min_scan_samples = int(0.45 * self.fs_audio)
        if self._samples_since_scan < self.scan_step_samples or len(self._buf) < min_scan_samples:
            return emitted

        self._samples_since_scan = 0
        self._scan_count += 1
        if shared_bb_1500 is not None and len(shared_bb_1500) > 0:
            # Reuse the single shared Hilbert baseband (19.2 kHz @ shared_carrier_hz) via a cheap frequency shift!
            shift_hz = self.carrier_hz - float(shared_carrier_hz)
            if abs(shift_hz) < 1e-6:
                bb = shared_bb_1500
            else:
                t_bb = np.arange(len(shared_bb_1500), dtype=np.float64) / BASEBAND_FS_HZ
                bb = shared_bb_1500 * np.exp(-2j * np.pi * shift_hz * t_bb)
            # Always anchor shared_bb to the tail of THIS detector's own buffer coordinate frame so
            # post-TX reset() or per-slot buffer trims can NEVER desynchronize sample offsets!
            seg_len_audio = int(round(len(bb) * (self.fs_audio / BASEBAND_FS_HZ)))
            scan_start_abs = (self._buf_start_abs + len(self._buf)) - seg_len_audio
        else:
            scan_len = min(len(self._buf), int(1.5 * self.fs_audio))
            scan_offset = len(self._buf) - scan_len
            seg = self._buf[scan_offset:]
            bb = usb_audio_to_baseband(seg, fs_audio=self.fs_audio, fs_bb=BASEBAND_FS_HZ, carrier_hz=self.carrier_hz)
            scan_start_abs = self._buf_start_abs + scan_offset
            seg_len_audio = scan_len

        sync = None
        if self.enable_wide:
            sync_w = acquire_preamble(bb, fs_hz=BASEBAND_FS_HZ, narrow_mode=False, max_cfo_hz=self.max_cfo_hz, threshold_z=28.0)
            if sync_w.detected:
                sync = sync_w
        if sync is None and self.enable_narrow and seg_len_audio >= int(1.1 * self.fs_audio):
            if (not self.enable_wide) or (self._scan_count % self.check_narrow_every == 0):
                sync_n = acquire_preamble(bb, fs_hz=BASEBAND_FS_HZ, narrow_mode=True, max_cfo_hz=self.max_cfo_hz, threshold_z=28.0)
                if sync_n.detected:
                    sync = sync_n

        if sync is not None and sync.detected:
            scale = self.fs_audio / BASEBAND_FS_HZ
            sps_mode = 48 if sync.narrow_mode else 8
            pre_start_bb = sync.payload_start_sample_bb - 256.0 * sps_mode
            pre_start_abs = scan_start_abs + int(round(pre_start_bb * scale))
            pay_start_abs = scan_start_abs + int(round(sync.payload_start_sample_bb * scale))
            cur_end_abs = self._buf_start_abs + len(self._buf)
            # Edge guard: wait one more scan tick if the ZC chirp preamble has not fully entered the buffer yet!
            # (A partial ZC chirp triggers early with a false time/CFO slope offset!)
            edge_margin = int((0.08 if sync.narrow_mode else 0.03) * self.fs_audio)
            if pay_start_abs > cur_end_abs - edge_margin:
                return emitted
            if pre_start_abs >= self._ignore_before_abs:
                self._active = True
                self._header_parsed = False
                self._active_narrow = sync.narrow_mode
                self._active_cfo = sync.cfo_hz
                self._burst_start_abs = max(self._buf_start_abs, pre_start_abs - int(0.10 * self.fs_audio))
                self._payload_start_abs = pay_start_abs
                # Conservative fallback cap until BurstHeader gives exact payload length
                fallback_sec = 5.5 if sync.narrow_mode else 2.2
                self._target_end_abs = pay_start_abs + int(round(fallback_sec * self.fs_audio))
                self._try_parse_header_end()
        return emitted


class MultiSlotBurstDetector:
    """Simultaneous Wide (1500 Hz) + Multi-Slot 500 Hz Narrowband RX detector inside one 2.8 kHz SSB passband.

    Computes a SINGLE shared 48 kHz -> 19.2 kHz analytic Hilbert baseband per scan interval and shifts
    each 500 Hz slot in baseband (cutting CPU ~5x vs independent Hilbert transforms per slot), while
    Kaiser FIR anti-aliasing inside `acquire_preamble` provides >85 dB adjacent-slot rejection.
    """

    def __init__(
        self,
        fs_audio: float = AUDIO_FS_HZ,
        wide_carrier_hz: float = USB_CARRIER_HZ,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        enable_wide: bool = True,
        scan_interval_sec: float = 0.35,
    ) -> None:
        self.fs_audio = float(fs_audio)
        self.wide_carrier_hz = float(wide_carrier_hz)
        slots = tuple(float(f) for f in (narrow_slots_hz or ()))
        self.narrow_slots_hz = slots
        self.scan_step_samples = max(1, int(round(scan_interval_sec * self.fs_audio)))
        self._shared_buf = np.zeros(0, dtype=np.float64)
        self._shared_start_abs: int = 0
        self._samples_since_scan: int = 0
        self._detectors: list[StreamingBurstDetector] = []
        if not slots:
            # Classic single-carrier Wide + Narrow detector at 1500 Hz
            self._detectors.append(
                StreamingBurstDetector(
                    fs_audio=fs_audio,
                    carrier_hz=wide_carrier_hz,
                    max_cfo_hz=250.0,
                    scan_interval_sec=scan_interval_sec,
                    enable_wide=enable_wide,
                    enable_narrow=True,
                )
            )
        else:
            if enable_wide:
                self._detectors.append(
                    StreamingBurstDetector(
                        fs_audio=fs_audio,
                        carrier_hz=wide_carrier_hz,
                        max_cfo_hz=250.0,
                        scan_interval_sec=scan_interval_sec,
                        enable_wide=True,
                        enable_narrow=False,
                    )
                )
            for slot_hz in slots:
                self._detectors.append(
                    StreamingBurstDetector(
                        fs_audio=fs_audio,
                        carrier_hz=slot_hz,
                        max_cfo_hz=120.0,
                        scan_interval_sec=scan_interval_sec,
                        check_narrow_every=1,
                        enable_wide=False,
                        enable_narrow=True,
                    )
                )

    @property
    def _active(self) -> bool:
        return any(d._active for d in self._detectors)

    def reset(self) -> None:
        self._shared_buf = np.zeros(0, dtype=np.float64)
        self._shared_start_abs = 0
        self._samples_since_scan = 0
        for d in self._detectors:
            d.reset()
            d._buf_start_abs = 0
            d._ignore_before_abs = 0

    def push(self, chunk: np.ndarray) -> list[RxBurstPacket]:
        c = np.asarray(chunk, dtype=np.float64)
        if len(c) == 0:
            return []
        self._shared_buf = np.concatenate([self._shared_buf, c]) if len(self._shared_buf) else c.copy()
        max_keep = int(1.8 * self.fs_audio)
        if len(self._shared_buf) > max_keep:
            drop = len(self._shared_buf) - max_keep
            self._shared_buf = self._shared_buf[drop:]
            self._shared_start_abs += drop
        self._samples_since_scan += len(c)

        # Compute ONE shared 19.2 kHz analytic baseband only when a scan tick is due AND at least one slot is idle!
        shared_bb: np.ndarray | None = None
        shared_start = 0
        any_idle_due = any(
            (not d._active) and (d._samples_since_scan + len(c) >= d.scan_step_samples)
            for d in self._detectors
        )
        if any_idle_due and len(self._shared_buf) >= int(0.45 * self.fs_audio):
            scan_len = min(len(self._shared_buf), int(1.5 * self.fs_audio))
            scan_off = len(self._shared_buf) - scan_len
            shared_bb = usb_audio_to_baseband(
                self._shared_buf[scan_off:],
                fs_audio=self.fs_audio,
                fs_bb=BASEBAND_FS_HZ,
                carrier_hz=self.wide_carrier_hz,
            )
            shared_start = self._shared_start_abs + scan_off
            self._samples_since_scan = 0

        out: list[RxBurstPacket] = []
        for d in self._detectors:
            out.extend(
                d.push(
                    c,
                    shared_bb_1500=shared_bb,
                    shared_bb_start_abs=shared_start,
                    shared_carrier_hz=self.wide_carrier_hz,
                )
            )
        # In multi-slot mode, suppress harmless Wide-on-Narrow Hdr=FAIL crosstalk whenever a Narrow slot is
        # actively decoding (or just emitted a valid burst), while preserving genuine standalone failed headers.
        if self.narrow_slots_hz and out:
            narrow_busy = any(
                d._active and d.enable_narrow and not d.enable_wide for d in self._detectors
            ) or any(p.mode_hint == "narrow" and p.header_precheck_ok for p in out)
            if narrow_busy:
                out = [p for p in out if not (p.mode_hint == "wide" and not p.header_precheck_ok)]
        return out


# ---------------------------------------------------------------------------
# 1. In-Memory Simulated HF RF Channel Hub (Watterson + QRN + CFO + Dynamic SNR)
# ---------------------------------------------------------------------------


@dataclass
class HFChannelConditions:
    """Mutable live HF propagation conditions for SimHFChannelHub."""

    channel_name: str = "awgn"  # 'awgn', 'quiet', 'moderate', 'disturbed', 'nvis'
    snr_db: float = 20.0
    cfo_hz: float = -12.5
    sro_ppm: float = 15.0
    qrn_enabled: bool = False
    qrn_A: float = 0.01
    qrn_gamma: float = 0.005
    tr_turnaround_sec: float = 0.0
    drop_next_n: int = 0


class SimHFChannelHub:
    """Shared half-duplex HF channel connecting 2+ SimRigBackend stations in memory."""

    def __init__(self, conditions: HFChannelConditions | None = None, seed: int = 2800) -> None:
        self.conditions = conditions or HFChannelConditions()
        self.rng = np.random.default_rng(seed)
        self._stations: dict[str, "SimRigBackend"] = {}
        self._lock = threading.Lock()
        self.total_bursts: int = 0
        self.total_airtime_sec: float = 0.0
        self.on_burst_hook: Callable[[str, HFChannelConditions, int], None] | None = None

    def register(self, callsign: str) -> "SimRigBackend":
        backend = SimRigBackend(self, callsign)
        with self._lock:
            self._stations[callsign] = backend
        return backend

    def broadcast(self, sender: str, baseband_iq: np.ndarray) -> None:
        with self._lock:
            self.total_bursts += 1
            burst_idx = self.total_bursts
            self.total_airtime_sec += len(baseband_iq) / float(BASEBAND_FS_HZ)
            if self.on_burst_hook is not None:
                self.on_burst_hook(sender, self.conditions, burst_idx)
            cond = HFChannelConditions(**self.conditions.__dict__)
            if self.conditions.drop_next_n > 0:
                self.conditions.drop_next_n -= 1
                return
            peers = [st for cs, st in self._stations.items() if cs != sender]

        if cond.tr_turnaround_sec > 0:
            time.sleep(cond.tr_turnaround_sec)

        lead = int(self.rng.integers(1200, 3200))
        tail = int(self.rng.integers(800, 2000))
        sig = np.concatenate([np.zeros(lead, dtype=np.complex128), baseband_iq, np.zeros(tail, dtype=np.complex128)])

        ch_spec = CHANNEL_PRESETS.get(cond.channel_name, CHANNEL_PRESETS["awgn"])
        if ch_spec.name != "awgn":
            sig = apply_watterson_channel(sig, BASEBAND_FS_HZ, ch_spec, self.rng).y

        if abs(cond.cfo_hz) > 1e-6 or abs(cond.sro_ppm) > 1e-6:
            sig = apply_cfo_and_sro(sig, cfo_hz=cond.cfo_hz, sro_ppm=cond.sro_ppm, fs_hz=BASEBAND_FS_HZ)

        sigma2 = pep_noise_variance_per_sample(cond.snr_db, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
        qrn_cfg = QRNConfig(name="sim", enabled=cond.qrn_enabled, overlap_a=cond.qrn_A, gamma=cond.qrn_gamma)
        noise, _ = generate_noise(len(sig), sigma2, qrn_cfg, self.rng)
        rx_bb = sig + noise

        pkt = RxBurstPacket(samples=rx_bb, is_baseband=True, fs_hz=BASEBAND_FS_HZ, timestamp=time.monotonic())
        for st in peers:
            st._rx_q.put(pkt)


class SimRigBackend(BaseRigBackend):
    """Virtual half-duplex transceiver attached to a SimHFChannelHub."""

    def __init__(self, hub: SimHFChannelHub, callsign: str) -> None:
        self.hub = hub
        self.callsign = callsign
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self.forced_rx_active: bool = False

    def is_rx_active(self) -> bool:
        return bool(self.forced_rx_active)

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        self.hub.broadcast(self.callsign, baseband_iq)

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None


# ---------------------------------------------------------------------------
# 2. Local / LAN UDP Burst Audio Backend (Two Live Daemon Processes)
# ---------------------------------------------------------------------------


class UdpAudioBackend(BaseRigBackend):
    """Framing 48 kHz mono s16le burst audio over UDP for live two-daemon testing."""

    _CHUNK_BYTES = 32768

    def __init__(self, bind_host: str, bind_port: int, peer_host: str, peer_port: int) -> None:
        self.peer = (peer_host, peer_port)
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind((bind_host, bind_port))
        self._sock.settimeout(0.2)
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self._closed = False
        self._tx_id = 0
        self._rx_thread = threading.Thread(target=self._rx_loop, daemon=True)
        self._rx_thread.start()

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        pcm = np.clip(np.round(usb_audio * 32767.0), -32768, 32767).astype("<i2").tobytes()
        self._tx_id = (self._tx_id + 1) & 0xFFFF
        chunks = [pcm[i : i + self._CHUNK_BYTES] for i in range(0, len(pcm), self._CHUNK_BYTES)]
        total = len(chunks)
        for idx, ch in enumerate(chunks):
            pkt = struct.pack(">HHH", self._tx_id, idx, total) + ch
            self._sock.sendto(pkt, self.peer)

    def _rx_loop(self) -> None:
        assemblies: dict[int, dict[int, bytes]] = {}
        totals: dict[int, int] = {}
        while not self._closed:
            try:
                data, _ = self._sock.recvfrom(65535)
            except socket.timeout:
                continue
            except OSError:
                break
            if len(data) < 6:
                continue
            msg_id, idx, total = struct.unpack_from(">HHH", data, 0)
            body = data[6:]
            assemblies.setdefault(msg_id, {})[idx] = body
            totals[msg_id] = total
            if len(assemblies[msg_id]) == total:
                pcm = b"".join(assemblies[msg_id][i] for i in range(total))
                del assemblies[msg_id]
                del totals[msg_id]
                samples = np.frombuffer(pcm, dtype="<i2").astype(np.float64) / 32768.0
                pad = np.zeros(int(0.15 * AUDIO_FS_HZ), dtype=np.float64)
                full = np.concatenate([pad, samples, pad])
                self._rx_q.put(RxBurstPacket(samples=full, is_baseband=False, fs_hz=AUDIO_FS_HZ, timestamp=time.monotonic()))

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass


# ---------------------------------------------------------------------------
# 3. Universal PTT Drivers (Windows, Linux, macOS)
# ---------------------------------------------------------------------------


class BasePttDriver:
    def set_ptt(self, on: bool) -> bool:
        return True

    def get_dial_freq_hz(self) -> float | None:
        """Query transceiver dial frequency in Hz via CAT, or None if unsupported."""
        return None

    def close(self) -> None:
        pass


class PttWatchdog(BasePttDriver):
    """Independent hardware-style TX Time-Out Timer (TOT) wrapping any BasePttDriver.

    Runs its own dedicated monitor thread completely independent of audio playback
    (`sd.play` / `paplay`) and the Layer 2 engine:
      - If PTT remains keyed longer than `max_tx_sec`, invokes `on_timeout()` (e.g. `sd.stop()`)
        and immediately forces `inner.set_ptt(False)` under a lock.
      - Registers an `atexit` hook so unexpected process termination attempts `PTT OFF`.
    """

    def __init__(
        self,
        inner: BasePttDriver,
        max_tx_sec: float = 15.0,
        on_timeout: Callable[[], None] | None = None,
    ) -> None:
        self.inner = inner
        self.max_tx_sec = max(0.2, float(max_tx_sec))
        self.on_timeout = on_timeout
        self._lock = threading.Lock()
        self._tx_started_at: float | None = None
        self._closed = False
        self.trip_count: int = 0
        self._thread = threading.Thread(target=self._watch_loop, name="ohf-ptt-watchdog", daemon=True)
        self._thread.start()
        atexit.register(self._atexit_unkey)

    def _atexit_unkey(self) -> None:
        if not self._closed:
            try:
                self.set_ptt(False)
            except Exception:
                pass

    def _watch_loop(self) -> None:
        while not self._closed:
            time.sleep(0.05)
            tripped = False
            with self._lock:
                if self._tx_started_at is not None and (time.monotonic() - self._tx_started_at) >= self.max_tx_sec:
                    tripped = True
                    self._tx_started_at = None
                    self.trip_count += 1
                    try:
                        if self.on_timeout is not None:
                            self.on_timeout()
                    except Exception:
                        pass
                    try:
                        self.inner.set_ptt(False)
                    except Exception:
                        pass
            if tripped:
                print(
                    f"[WATCHDOG] TX exceeded {self.max_tx_sec:.1f}s limit — FORCED PTT OFF! (trips={self.trip_count})",
                    flush=True,
                )

    def set_ptt(self, on: bool) -> bool:
        with self._lock:
            if on:
                self._tx_started_at = time.monotonic()
            else:
                self._tx_started_at = None
            return self.inner.set_ptt(on)

    def get_dial_freq_hz(self) -> float | None:
        with self._lock:
            if self._tx_started_at is not None:
                return None
            return self.inner.get_dial_freq_hz()

    def close(self) -> None:
        self._closed = True
        with self._lock:
            self._tx_started_at = None
            self.inner.close()


class VoxPtt(BasePttDriver):
    """No-op PTT driver for VOX / SignaLink USB / DATA-VOX interfaces."""


class RigctldPtt(BasePttDriver):
    """Hamlib rigctld TCP PTT driver (`T 1` / `T 0`, 250+ rigs across Windows/Linux/macOS)."""

    def __init__(self, host: str = "127.0.0.1", port: int = 4532, timeout: float = 1.5) -> None:
        self.host = host
        self.port = int(port)
        self.timeout = float(timeout)

    def set_ptt(self, on: bool) -> bool:
        cmd = b"T 1\n" if on else b"T 0\n"
        with socket.create_connection((self.host, self.port), timeout=self.timeout) as s:
            s.sendall(cmd)
            resp = s.recv(128)
            return b"RPRT 0" in resp

    def get_dial_freq_hz(self) -> float | None:
        try:
            with socket.create_connection((self.host, self.port), timeout=self.timeout) as s:
                s.sendall(b"f\n")
                resp = s.recv(128).decode("ascii", errors="ignore").strip().splitlines()
                if resp:
                    val = float(resp[0].strip())
                    return val if val > 0 else None
        except Exception:
            return None
        return None


class FlrigPtt(BasePttDriver):
    """FLRIG XML-RPC PTT driver (default http://127.0.0.1:12345, zero external deps)."""

    def __init__(self, host: str = "127.0.0.1", port: int = 12345) -> None:
        self.url = f"http://{host}:{int(port)}/"
        self._proxy = xmlrpc.client.ServerProxy(self.url, allow_none=True)

    def set_ptt(self, on: bool) -> bool:
        self._proxy.rig.set_ptt(1 if on else 0)
        return True

    def get_dial_freq_hz(self) -> float | None:
        try:
            val = float(self._proxy.rig.get_vfo())
            return val if val > 0 else None
        except Exception:
            return None


class SerialPtt(BasePttDriver):
    """Cross-platform hardware RTS or DTR serial-pin PTT via `pyserial` (Digirig, SCU-17, COMx)."""

    def __init__(self, port: str, line: str = "rts") -> None:
        try:
            import serial  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("Serial RTS/DTR PTT requires `pyserial` (`pip install pyserial`).") from exc
        self.line = line.lower()
        if self.line not in ("rts", "dtr"):
            raise ValueError(f"Serial PTT line must be 'rts' or 'dtr', got {line!r}")
        self._ser = serial.Serial(port=port, baudrate=9600, rtscts=False, dsrdtr=False)
        self._ser.rts = False
        self._ser.dtr = False

    def set_ptt(self, on: bool) -> bool:
        if self.line == "rts":
            self._ser.rts = bool(on)
        else:
            self._ser.dtr = bool(on)
        return True

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            self._ser.close()


class CivPtt(BasePttDriver):
    """Cross-platform Icom CI-V PTT driver (pure-stdlib Linux `termios`, or `pyserial` on Windows/macOS).

    Safety guarantees:
      - Always uses non-blocking `select()` + `VMIN=0/VTIME=1` so `set_ptt()` can NEVER hang waiting for ACK.
      - Clears DTR & RTS immediately on open so Icom `USB SEND = DTR/RTS` never accidentally holds TX.
      - Retries PTT-OFF up to 3 times if no CI-V `0xFB` ACK arrives within 150 ms.
    """

    def __init__(self, port: str, baud: int = 19200, rig_addr: int = 0x94, pc_addr: int = 0xE0) -> None:
        self.port = port
        self.baud = int(baud)
        self.rig_addr = rig_addr
        self.pc_addr = pc_addr
        self._fd: int | None = None
        self._ser: Any = None

        if _HAS_TERMIOS:
            assert termios is not None and fcntl is not None
            self._fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
            attrs = termios.tcgetattr(self._fd)
            bconst = getattr(termios, f"B{self.baud}")
            attrs[0] = 0
            attrs[1] = 0
            attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
            attrs[3] = 0
            attrs[4] = bconst
            attrs[5] = bconst
            attrs[6][termios.VMIN] = 0
            attrs[6][termios.VTIME] = 1
            termios.tcsetattr(self._fd, termios.TCSANOW, attrs)
            # Explicitly de-assert DTR & RTS so Icom USB-SEND=DTR/RTS cannot accidentally hold TX!
            try:
                TIOCMBIC = getattr(termios, "TIOCMBIC", 0x5417)
                TIOCM_DTR = getattr(termios, "TIOCM_DTR", 0x002)
                TIOCM_RTS = getattr(termios, "TIOCM_RTS", 0x004)
                fcntl.ioctl(self._fd, TIOCMBIC, struct.pack("I", TIOCM_DTR | TIOCM_RTS))
            except OSError:
                pass
        else:
            try:
                import serial  # type: ignore[import-not-found]
            except ImportError as exc:
                raise RuntimeError("Icom CI-V on Windows/macOS requires `pyserial` (`pip install pyserial`).") from exc
            self._ser = serial.Serial(port=port, baudrate=self.baud, timeout=0.05, rtscts=False, dsrdtr=False)
            self._ser.dtr = False
            self._ser.rts = False

    def _send_civ_once(self, frame: bytes, ack: bytes, timeout_sec: float = 0.25) -> bool:
        if self._fd is not None and termios is not None:
            termios.tcflush(self._fd, termios.TCIFLUSH)
            os.write(self._fd, frame)
            deadline = time.monotonic() + timeout_sec
            buf = bytearray()
            while time.monotonic() < deadline:
                rem = max(0.0, deadline - time.monotonic())
                rlist, _, _ = select.select([self._fd], [], [], min(0.02, rem))
                if not rlist:
                    continue
                try:
                    chunk = os.read(self._fd, 64)
                    if chunk:
                        buf.extend(chunk)
                        if ack in buf:
                            return True
                except BlockingIOError:
                    continue
            return False

        assert self._ser is not None
        self._ser.reset_input_buffer()
        self._ser.write(frame)
        deadline = time.monotonic() + timeout_sec
        buf = bytearray()
        while time.monotonic() < deadline:
            chunk = self._ser.read(64)
            if chunk:
                buf.extend(chunk)
                if ack in buf:
                    return True
        return False

    def set_ptt(self, on: bool) -> bool:
        frame = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x1C, 0x00, 0x01 if on else 0x00, 0xFD])
        ack = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD])
        attempts = 1 if on else 3
        for _ in range(attempts):
            if self._send_civ_once(frame, ack, timeout_sec=0.25 if on else 0.15):
                return True
            if not on:
                time.sleep(0.03)
        return False

    def get_dial_freq_hz(self) -> float | None:
        """Query Icom operating frequency via CI-V command 0x03 (5-byte LSB-first BCD)."""
        req = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x03, 0xFD])
        prefix = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0x03])
        buf = bytearray()
        deadline = time.monotonic() + 0.2
        try:
            if self._fd is not None:
                while True:
                    rlist, _, _ = select.select([self._fd], [], [], 0.0)
                    if not rlist:
                        break
                    try:
                        if not os.read(self._fd, 256):
                            break
                    except BlockingIOError:
                        break
                os.write(self._fd, req)
                while time.monotonic() < deadline:
                    rem = max(0.0, deadline - time.monotonic())
                    rlist, _, _ = select.select([self._fd], [], [], min(0.02, rem))
                    if not rlist:
                        continue
                    try:
                        chunk = os.read(self._fd, 64)
                        if chunk:
                            buf.extend(chunk)
                            idx = buf.find(prefix)
                            if idx >= 0 and len(buf) >= idx + 11 and buf[idx + 10] == 0xFD:
                                bcd = buf[idx + 5 : idx + 10]
                                hz = 0
                                mul = 1
                                for byte in bcd:
                                    lo = byte & 0x0F
                                    hi = (byte >> 4) & 0x0F
                                    hz += lo * mul + hi * (mul * 10)
                                    mul *= 100
                                return float(hz) if hz > 0 else None
                    except BlockingIOError:
                        continue
            elif self._ser is not None:
                self._ser.reset_input_buffer()
                self._ser.write(req)
                while time.monotonic() < deadline:
                    chunk = self._ser.read(64)
                    if chunk:
                        buf.extend(chunk)
                        idx = buf.find(prefix)
                        if idx >= 0 and len(buf) >= idx + 11 and buf[idx + 10] == 0xFD:
                            bcd = buf[idx + 5 : idx + 10]
                            hz = 0
                            mul = 1
                            for byte in bcd:
                                lo = byte & 0x0F
                                hi = (byte >> 4) & 0x0F
                                hz += lo * mul + hi * (mul * 10)
                                mul *= 100
                            return float(hz) if hz > 0 else None
        except Exception:
            return None
        return None

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            if self._fd is not None:
                os.close(self._fd)
                self._fd = None
            if self._ser is not None:
                self._ser.close()
                self._ser = None


# ---------------------------------------------------------------------------
# 4. Cross-Platform Live Audio Backend (PortAudio via `python-sounddevice`)
# ---------------------------------------------------------------------------


def list_sounddevice_devices() -> list[dict[str, Any]]:
    """Return available PortAudio input/output audio devices (Windows/Linux/macOS)."""
    try:
        import sounddevice as sd  # type: ignore[import-not-found]
    except ImportError as exc:
        raise RuntimeError("`python-sounddevice` is required (`pip install sounddevice`).") from exc
    devs = sd.query_devices()
    out: list[dict[str, Any]] = []
    for idx, d in enumerate(devs):
        out.append(
            {
                "index": idx,
                "name": str(d["name"]),
                "max_in": int(d["max_input_channels"]),
                "max_out": int(d["max_output_channels"]),
                "default_sr": float(d["default_samplerate"]),
            }
        )
    return out


class SoundDeviceBackend(BaseRigBackend):
    """Cross-platform live 48 kHz audio backend (Windows WASAPI/MME, Linux ALSA/PipeWire, macOS CoreAudio)."""

    def __init__(
        self,
        input_device: int | str | None = None,
        output_device: int | str | None = None,
        ptt: BasePttDriver | None = None,
        ptt_lead_ms: float = 120.0,
        ptt_tail_ms: float = 120.0,
        tx_gain: float = 1.0,
        tx_timeout_sec: float = 15.0,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        manual_freq_hz: float | None = None,
    ) -> None:
        try:
            import sounddevice as sd  # type: ignore[import-not-found]
        except ImportError as exc:
            raise RuntimeError("SoundDeviceBackend requires `sounddevice` (`pip install sounddevice`).") from exc
        self._sd = sd
        self.input_device = input_device
        self.output_device = output_device
        raw_ptt = ptt or VoxPtt()
        self.ptt: BasePttDriver = (
            raw_ptt if isinstance(raw_ptt, PttWatchdog) else PttWatchdog(raw_ptt, max_tx_sec=tx_timeout_sec, on_timeout=sd.stop)
        )
        self.ptt_lead_ms = float(ptt_lead_ms)
        self.ptt_tail_ms = float(ptt_tail_ms)
        self.tx_gain = float(tx_gain)
        self._manual_freq_hz = float(manual_freq_hz) if (manual_freq_hz and manual_freq_hz > 0) else None
        self._cached_cat_freq_hz: float | None = None
        self._cached_cat_freq_ts: float = 0.0

        self._tx_active = threading.Event()
        self._closed = False
        self._raw_rx_q: queue.Queue[np.ndarray] = queue.Queue(maxsize=256)
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue(maxsize=32)
        self._detector: StreamingBurstDetector | MultiSlotBurstDetector = (
            MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=narrow_slots_hz)
            if narrow_slots_hz
            else StreamingBurstDetector(fs_audio=AUDIO_FS_HZ)
        )
        self._level_lock = threading.Lock()
        self._recent_peaks: list[float] = []
        self._recent_rms: list[float] = []
        self.input_overflows: int = 0
        self.on_audio_warning: Callable[[str, dict[str, Any]], None] | None = None

        block_samples = int(0.05 * AUDIO_FS_HZ)  # 50 ms blocks
        self._in_stream = sd.InputStream(
            device=self.input_device,
            samplerate=int(AUDIO_FS_HZ),
            channels=1,
            dtype="float32",
            blocksize=block_samples,
            callback=self._audio_callback,
        )
        self._in_stream.start()
        self._proc_thread = threading.Thread(target=self._detector_loop, name="ohf-sd-rx", daemon=True)
        self._proc_thread.start()

    def _audio_callback(self, indata: np.ndarray, _frames: int, _time_info: Any, _status: Any) -> None:
        if _status and getattr(_status, "input_overflow", False):
            self.input_overflows += 1
            if self.on_audio_warning is not None:
                try:
                    self.on_audio_warning("audio_overflow", {"count": self.input_overflows, "status": str(_status)})
                except Exception:
                    pass
        if self._tx_active.is_set() or self._closed:
            return
        blk = indata[:, 0].astype(np.float64, copy=True)
        pk = float(np.max(np.abs(blk))) if len(blk) else 0.0
        rm = float(np.sqrt(np.mean(blk ** 2))) if len(blk) else 0.0
        with self._level_lock:
            self._recent_peaks.append(pk)
            self._recent_rms.append(rm)
            if len(self._recent_peaks) > 12:
                self._recent_peaks.pop(0)
                self._recent_rms.pop(0)
        try:
            self._raw_rx_q.put_nowait(blk)
        except queue.Full:
            pass

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        time.sleep(max(0.15, float(duration_sec)))
        with self._level_lock:
            if not self._recent_peaks:
                return 0.0, 0.0
            return max(self._recent_peaks), float(np.mean(self._recent_rms))

    def _detector_loop(self) -> None:
        while not self._closed:
            try:
                blk = self._raw_rx_q.get(timeout=0.1)
            except queue.Empty:
                continue
            if self._tx_active.is_set():
                self._detector.reset()
                continue
            try:
                for pkt in self._detector.push(blk):
                    try:
                        self._rx_q.put_nowait(pkt)
                    except queue.Full:
                        pass
            except Exception as exc:
                print(f"[ohf-rx] Detector error (recovered): {exc}", flush=True)
                self._detector.reset()

    def is_rx_active(self) -> bool:
        return bool(self._detector._active)

    def get_narrow_slots_hz(self) -> list[float]:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return list(self._detector.narrow_slots_hz)
        return []

    def get_dial_freq_hz(self) -> float | None:
        now = time.monotonic()
        if not self._tx_active.is_set() and (now - self._cached_cat_freq_ts) >= 2.0:
            self._cached_cat_freq_ts = now
            cat_f = self.ptt.get_dial_freq_hz()
            if cat_f is not None and cat_f > 0:
                self._cached_cat_freq_hz = cat_f
        return self._cached_cat_freq_hz if self._cached_cat_freq_hz is not None else self._manual_freq_hz

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        self._tx_active.set()
        self._detector.reset()
        # Pad 100 ms leading + 250 ms trailing silence into the playback buffer so PipeWire/PortAudio/USB-CODEC
        # output buffers completely flush the final payload symbols BEFORE PTT unkeys!
        lead_pad = np.zeros(int(0.10 * AUDIO_FS_HZ), dtype=np.float32)
        tail_pad = np.zeros(int(0.25 * AUDIO_FS_HZ), dtype=np.float32)
        out = np.concatenate([lead_pad, np.clip(usb_audio * self.tx_gain, -0.99, 0.99).astype(np.float32), tail_pad])
        try:
            self.ptt.set_ptt(True)
            time.sleep(self.ptt_lead_ms / 1000.0)
            self._sd.play(out, samplerate=int(AUDIO_FS_HZ), device=self.output_device, blocking=True)
            time.sleep(max(self.ptt_tail_ms, 180.0) / 1000.0)
        finally:
            self.ptt.set_ptt(False)
            time.sleep(0.08)
            # Drain any stale mic chunks captured during TX before re-arming RX
            while True:
                try:
                    self._raw_rx_q.get_nowait()
                except queue.Empty:
                    break
            self._detector.reset()
            self._tx_active.clear()

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        try:
            self._in_stream.stop()
            self._in_stream.close()
        except Exception:
            pass
        self.ptt.close()


# ---------------------------------------------------------------------------
# 5. Linux PipeWire Audio Backend (`paplay`/`parecord`, zero pip dependencies)
# ---------------------------------------------------------------------------


class PipeWireCivBackend(BaseRigBackend):
    """Zero-pip-dependency Linux PipeWire (`paplay`/`parecord`) 48 kHz mono audio + ZC preamble RX."""

    def __init__(
        self,
        sink_name: str,
        source_name: str,
        ptt: BasePttDriver | None = None,
        ptt_lead_ms: float = 120.0,
        ptt_tail_ms: float = 120.0,
        tx_gain: float = 1.0,
        tx_timeout_sec: float = 15.0,
        narrow_slots_hz: tuple[float, ...] | list[float] | None = None,
        manual_freq_hz: float | None = None,
    ) -> None:
        self.sink_name = sink_name
        self.source_name = source_name
        self._play_proc: subprocess.Popen[bytes] | None = None
        raw_ptt = ptt or VoxPtt()

        def _kill_play() -> None:
            p = self._play_proc
            if p is not None and p.poll() is None:
                try:
                    p.kill()
                except OSError:
                    pass

        self.ptt: BasePttDriver = (
            raw_ptt if isinstance(raw_ptt, PttWatchdog) else PttWatchdog(raw_ptt, max_tx_sec=tx_timeout_sec, on_timeout=_kill_play)
        )
        self.ptt_lead_ms = float(ptt_lead_ms)
        self.ptt_tail_ms = float(ptt_tail_ms)
        self.tx_gain = float(tx_gain)
        self._manual_freq_hz = float(manual_freq_hz) if (manual_freq_hz and manual_freq_hz > 0) else None
        self._cached_cat_freq_hz: float | None = None
        self._cached_cat_freq_ts: float = 0.0

        self._tx_active = threading.Event()
        self._closed = False
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue(maxsize=32)
        self._detector: StreamingBurstDetector | MultiSlotBurstDetector = (
            MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=narrow_slots_hz)
            if narrow_slots_hz
            else StreamingBurstDetector(fs_audio=AUDIO_FS_HZ)
        )
        self._level_lock = threading.Lock()
        self._recent_peaks: list[float] = []
        self._recent_rms: list[float] = []
        self._rec_proc: subprocess.Popen[bytes] | None = None
        self._rx_thread = threading.Thread(target=self._rx_capture_loop, name="ohf-pw-rx", daemon=True)
        self._rx_thread.start()

    def probe_rx_level(self, duration_sec: float = 0.5) -> tuple[float, float] | None:
        time.sleep(max(0.15, float(duration_sec)))
        with self._level_lock:
            if not self._recent_peaks:
                return 0.0, 0.0
            return max(self._recent_peaks), float(np.mean(self._recent_rms))

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        self._tx_active.set()
        self._detector.reset()
        lead_pad = np.zeros(int(0.10 * AUDIO_FS_HZ), dtype=np.float64)
        tail_pad = np.zeros(int(0.25 * AUDIO_FS_HZ), dtype=np.float64)
        scaled = np.concatenate([lead_pad, np.clip(usb_audio * self.tx_gain, -0.99, 0.99), tail_pad])
        pcm = np.clip(np.round(scaled * 32767.0), -32768, 32767).astype("<i2").tobytes()
        try:
            self.ptt.set_ptt(True)
            time.sleep(self.ptt_lead_ms / 1000.0)
            proc = subprocess.Popen(
                [
                    "paplay",
                    f"--device={self.sink_name}",
                    "--raw",
                    "--format=s16le",
                    f"--rate={int(AUDIO_FS_HZ)}",
                    "--channels=1",
                ],
                stdin=subprocess.PIPE,
            )
            self._play_proc = proc
            assert proc.stdin is not None
            proc.stdin.write(pcm)
            proc.stdin.close()
            proc.wait(timeout=max(5.0, len(scaled) / AUDIO_FS_HZ + 3.0))
            self._play_proc = None
            time.sleep(self.ptt_tail_ms / 1000.0)
        finally:
            self._play_proc = None
            self.ptt.set_ptt(False)
            time.sleep(0.08)
            self._detector.reset()
            self._tx_active.clear()

    def _rx_capture_loop(self) -> None:
        block_samples = int(0.05 * AUDIO_FS_HZ)
        block_bytes = block_samples * 2
        try:
            self._rec_proc = subprocess.Popen(
                [
                    "parecord",
                    f"--device={self.source_name}",
                    "--raw",
                    "--format=s16le",
                    f"--rate={int(AUDIO_FS_HZ)}",
                    "--channels=1",
                ],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
        except OSError:
            return
        assert self._rec_proc.stdout is not None

        while not self._closed:
            raw = self._rec_proc.stdout.read(block_bytes)
            if len(raw) < block_bytes:
                break
            if self._tx_active.is_set():
                self._detector.reset()
                continue
            blk = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
            pk = float(np.max(np.abs(blk))) if len(blk) else 0.0
            rm = float(np.sqrt(np.mean(blk ** 2))) if len(blk) else 0.0
            with self._level_lock:
                self._recent_peaks.append(pk)
                self._recent_rms.append(rm)
                if len(self._recent_peaks) > 12:
                    self._recent_peaks.pop(0)
                    self._recent_rms.pop(0)
            try:
                for pkt in self._detector.push(blk):
                    try:
                        self._rx_q.put_nowait(pkt)
                    except queue.Full:
                        pass
            except Exception as exc:
                print(f"[ohf-rx] PipeWire detector error (recovered): {exc}", flush=True)
                self._detector.reset()

    def is_rx_active(self) -> bool:
        return bool(self._detector._active)

    def get_narrow_slots_hz(self) -> list[float]:
        if isinstance(self._detector, MultiSlotBurstDetector):
            return list(self._detector.narrow_slots_hz)
        return []

    def get_dial_freq_hz(self) -> float | None:
        now = time.monotonic()
        if not self._tx_active.is_set() and (now - self._cached_cat_freq_ts) >= 2.0:
            self._cached_cat_freq_ts = now
            cat_f = self.ptt.get_dial_freq_hz()
            if cat_f is not None and cat_f > 0:
                self._cached_cat_freq_hz = cat_f
        return self._cached_cat_freq_hz if self._cached_cat_freq_hz is not None else self._manual_freq_hz

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        if self._rec_proc is not None:
            try:
                self._rec_proc.terminate()
                self._rec_proc.wait(timeout=1.0)
            except Exception:
                pass
        self.ptt.close()
