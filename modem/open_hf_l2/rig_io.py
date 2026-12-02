"""Pluggable Audio + PTT Rig Backends for open-hf-2800 Phase 3.

Supports three interchangeable backends:
  1. SimHFChannelHub / SimRigBackend: In-memory half-duplex HF RF medium with dynamic
     ITU-R Watterson fading, SNR profiles, Middleton Class A QRN, CFO, SRO, and T/R delay.
  2. UdpAudioBackend: Real-time 48 kHz burst transport over UDP for local/LAN two-daemon tests.
  3. PipeWireCivBackend: Live hardware transceiver backend using PipeWire (`paplay`/`parecord`)
     plus pluggable PTT (`CivPtt` pure-stdlib termios CI-V, `RigctldPtt` Hamlib TCP, or `VoxPtt`).
"""

from __future__ import annotations

from dataclasses import dataclass
import fcntl
import math
import os
from pathlib import Path
import queue
import socket
import struct
import subprocess
import sys
import termios
import threading
import time
from typing import Callable
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample  # noqa: E402
from open_hf_sim.config import CHANNEL_PRESETS, QRNConfig  # noqa: E402
from open_hf_bench.audio_io import AUDIO_FS_HZ, BASEBAND_FS_HZ, USB_CARRIER_HZ, write_wav_mono  # noqa: E402
from open_hf_bench.impairments import apply_cfo_and_sro  # noqa: E402


@dataclass
class RxBurstPacket:
    """One captured burst delivered by a RigBackend to the L2 receiver."""

    samples: np.ndarray  # Complex128 baseband (19.2 kHz) OR float64 real USB audio (48 kHz)
    is_baseband: bool
    fs_hz: float
    timestamp: float


class BaseRigBackend:
    """Abstract half-duplex radio/audio backend."""

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        raise NotImplementedError

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        raise NotImplementedError

    def close(self) -> None:
        pass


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
    tr_turnaround_sec: float = 0.0  # Optional simulated relay turnaround sleep
    drop_next_n: int = 0  # Fault-injection counter to drop N bursts completely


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

        # Pad random silence lead/tail so async preamble acquisition is genuinely exercised!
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
    """Framing 48 kHz mono float32 burst audio over UDP (chunked) for live two-daemon testing."""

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
        # Send 48 kHz s16le mono audio chunks (header: msg_id H, seq H, total H)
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
                # Pad 150 ms silence lead/tail for clean async preamble detection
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
# 3. Real Hardware Transceiver Backend: PipeWire Audio + CI-V / rigctld / VOX PTT
# ---------------------------------------------------------------------------


class BasePttDriver:
    def set_ptt(self, on: bool) -> bool:
        return True

    def close(self) -> None:
        pass


class VoxPtt(BasePttDriver):
    """No-op PTT driver for VOX / SignaLink / audio-keyed interfaces."""


class RigctldPtt(BasePttDriver):
    """Hamlib rigctld TCP PTT driver (`T 1` / `T 0` on localhost:4532)."""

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


class CivPtt(BasePttDriver):
    """Pure-stdlib Linux termios Icom CI-V PTT driver (verified on IC-7300 / IC-705)."""

    def __init__(self, port: str, baud: int = 19200, rig_addr: int = 0x94, pc_addr: int = 0xE0) -> None:
        self.port = port
        self.baud = int(baud)
        self.rig_addr = rig_addr
        self.pc_addr = pc_addr
        self._fd = os.open(port, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        attrs = termios.tcgetattr(self._fd)
        bconst = getattr(termios, f"B{self.baud}")
        attrs[0] = 0
        attrs[1] = 0
        attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
        attrs[3] = 0
        attrs[4] = bconst
        attrs[5] = bconst
        termios.tcsetattr(self._fd, termios.TCSANOW, attrs)
        fcntl.fcntl(self._fd, fcntl.F_SETFL, 0)

    def set_ptt(self, on: bool) -> bool:
        frame = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr, 0x1C, 0x00, 0x01 if on else 0x00, 0xFD])
        termios.tcflush(self._fd, termios.TCIFLUSH)
        os.write(self._fd, frame)
        deadline = time.monotonic() + 0.5
        buf = bytearray()
        while time.monotonic() < deadline:
            try:
                chunk = os.read(self._fd, 64)
                if chunk:
                    buf.extend(chunk)
                    if bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr, 0xFB, 0xFD]) in buf:
                        return True
            except BlockingIOError:
                time.sleep(0.01)
            time.sleep(0.005)
        return False

    def close(self) -> None:
        try:
            self.set_ptt(False)
        finally:
            os.close(self._fd)


class PipeWireCivBackend(BaseRigBackend):
    """Real-time PipeWire (`paplay`/`parecord`) 48 kHz mono audio + hardware PTT backend.

    Uses an adaptive energy-squelch burst segmenter on the continuous 48 kHz `parecord`
    stream with a 250 ms pre-trigger ring buffer so complete asynchronous RF bursts are
    handed cleanly to the PHY receiver without missing the leading ZC preamble.
    """

    def __init__(
        self,
        sink_name: str,
        source_name: str,
        ptt: BasePttDriver | None = None,
        ptt_lead_ms: float = 120.0,
        ptt_tail_ms: float = 120.0,
        squelch_ratio: float = 3.5,
        min_burst_sec: float = 0.25,
        max_burst_sec: float = 4.5,
    ) -> None:
        self.sink_name = sink_name
        self.source_name = source_name
        self.ptt = ptt or VoxPtt()
        self.ptt_lead_ms = float(ptt_lead_ms)
        self.ptt_tail_ms = float(ptt_tail_ms)
        self.squelch_ratio = float(squelch_ratio)
        self.min_burst_sec = float(min_burst_sec)
        self.max_burst_sec = float(max_burst_sec)

        self._tx_active = threading.Event()
        self._closed = False
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue(maxsize=16)
        self._rec_proc: subprocess.Popen[bytes] | None = None
        self._rx_thread = threading.Thread(target=self._rx_capture_loop, daemon=True)
        self._rx_thread.start()

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        self._tx_active.set()
        pcm = np.clip(np.round(usb_audio * 32767.0), -32768, 32767).astype("<i2").tobytes()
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
            assert proc.stdin is not None
            proc.stdin.write(pcm)
            proc.stdin.close()
            proc.wait(timeout=max(5.0, len(usb_audio) / AUDIO_FS_HZ + 3.0))
            time.sleep(self.ptt_tail_ms / 1000.0)
        finally:
            self.ptt.set_ptt(False)
            time.sleep(0.08)  # Let relay settle before re-arming RX squelch
            self._tx_active.clear()

    def _rx_capture_loop(self) -> None:
        block_samples = int(0.05 * AUDIO_FS_HZ)  # 50 ms blocks = 2400 samples
        block_bytes = block_samples * 2
        pre_blocks = 5  # 250 ms pre-trigger buffer
        hang_blocks = 6  # 300 ms silence hang before emitting burst
        max_blocks = int(math.ceil(self.max_burst_sec / 0.05))
        min_blocks = int(math.ceil(self.min_burst_sec / 0.05))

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

        ring: list[np.ndarray] = []
        capturing = False
        capture_buf: list[np.ndarray] = []
        quiet_streak = 0
        noise_floor = 0.015

        while not self._closed:
            raw = self._rec_proc.stdout.read(block_bytes)
            if len(raw) < block_bytes:
                break
            blk = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
            if self._tx_active.is_set():
                capturing = False
                capture_buf.clear()
                ring.clear()
                continue

            rms = float(np.sqrt(np.mean(blk ** 2)))
            if not capturing:
                ring.append(blk)
                if len(ring) > pre_blocks:
                    ring.pop(0)
                if rms > max(noise_floor * self.squelch_ratio, 0.025):
                    capturing = True
                    capture_buf = list(ring)
                    quiet_streak = 0
                else:
                    noise_floor = 0.95 * noise_floor + 0.05 * max(rms, 1e-4)
            else:
                capture_buf.append(blk)
                if rms < max(noise_floor * (self.squelch_ratio * 0.65), 0.015):
                    quiet_streak += 1
                else:
                    quiet_streak = 0
                if quiet_streak >= hang_blocks or len(capture_buf) >= max_blocks:
                    if len(capture_buf) >= min_blocks:
                        audio = np.concatenate(capture_buf)
                        try:
                            self._rx_q.put_nowait(
                                RxBurstPacket(samples=audio, is_baseband=False, fs_hz=AUDIO_FS_HZ, timestamp=time.monotonic())
                            )
                        except queue.Full:
                            pass
                    capturing = False
                    capture_buf.clear()
                    ring.clear()
                    quiet_streak = 0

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
