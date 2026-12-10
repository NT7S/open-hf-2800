"""OHFT v1 Binary Telemetry Server (:7351) for open-hf-2800 high-refresh GUI/TUI clients.

Implements the exact little-endian wire layout specified in `docs/15-daemon-ipc-and-telemetry.md`
and `native/crates/ohf-proto/src/telemetry.rs`:
  - 0x01 FFT_ROW       (30..240 Hz sliding 4096-pt Blackman-Harris STFT, 308 bins 0..3609 Hz)
  - 0x02 CONSTELLATION (per-burst equalized I/Q scatter in Q12 fixed-point)
  - 0x03 WATERFALL_TAG (decoded burst callsign/gear/SNR overlay tags)
  - 0x04 AUDIO_METER   (lightweight RMS/peak level tick)
  - 0x10 CLIENT_HELLO  (optional client fps & subscription handshake)

Strictly loss-tolerant (drop-oldest per subscriber) so slow/minimized UI clients never stall audio.
"""

from __future__ import annotations

from collections import deque
import math
import queue
import socket
import struct
import threading
import time
from typing import Callable

import numpy as np

OHFT_MAGIC = b"OHFT"
OHFT_VERSION = 1
_HDR_FMT = "<4sBBHII"
_HDR_BYTES = struct.calcsize(_HDR_FMT)
assert _HDR_BYTES == 16

MSG_FFT_ROW = 0x01
MSG_CONSTELLATION = 0x02
MSG_WATERFALL_TAG = 0x03
MSG_AUDIO_METER = 0x04
MSG_CLIENT_HELLO = 0x10

FLAG_PTT = 1 << 0
FLAG_BUSY = 1 << 1
FLAG_RX_SYNC = 1 << 2
FLAG_RX_CLIP = 1 << 3
FLAG_NARROW_ONLY = 1 << 4
FLAG_TX_CALIBRATE = 1 << 5

TAG_BEACON = 1 << 0
TAG_CRC_OK = 1 << 1
TAG_NARROW = 1 << 2
TAG_TO_US = 1 << 3

SUB_FFT_ROW = 1 << 0
SUB_CONSTELLATION = 1 << 1
SUB_WATERFALL_TAG = 1 << 2
SUB_AUDIO_METER = 1 << 3
SUB_ALL = SUB_FFT_ROW | SUB_CONSTELLATION | SUB_WATERFALL_TAG | SUB_AUDIO_METER


def _pack_frame(msg_type: int, seq: int, payload: bytes, flags: int = 0) -> bytes:
    hdr = struct.pack(_HDR_FMT, OHFT_MAGIC, OHFT_VERSION, msg_type, flags, seq & 0xFFFFFFFF, len(payload))
    return hdr + payload


def _dbfs_array_to_u8(dbfs: np.ndarray) -> bytes:
    q = np.rint((dbfs + 120.0) * 2.0)
    return np.clip(q, 0.0, 255.0).astype(np.uint8).tobytes()


class _Subscriber:
    def __init__(self, conn: socket.socket) -> None:
        self.conn = conn
        self.q: queue.Queue[tuple[int, bytes]] = queue.Queue(maxsize=32)
        self.subscribe_mask = SUB_ALL
        self.seq = 0
        self.closed = False


class OhftTelemetryServer:
    """Multi-client non-blocking OHFT v1 binary telemetry broadcaster."""

    def __init__(
        self,
        host: str = "127.0.0.1",
        port: int = 7351,
        fs_hz: int = 48_000,
        fft_size: int = 4096,
        n_bins: int = 308,
        fps: int = 30,
        state_flags_fn: Callable[[], int] | None = None,
    ) -> None:
        self.host = host
        self.port = int(port)
        self.fs_hz = int(fs_hz)
        self.fft_size = int(fft_size)
        self.n_bins = int(n_bins)
        self._fps = max(15, min(240, int(fps)))
        self._state_flags_fn = state_flags_fn

        # 4-term Blackman-Harris window (coherent gain normalized for accurate dBFS)
        n = np.arange(self.fft_size, dtype=np.float64)
        a0, a1, a2, a3 = 0.35875, 0.48829, 0.14128, 0.01168
        w = (
            a0
            - a1 * np.cos(2.0 * math.pi * n / self.fft_size)
            + a2 * np.cos(4.0 * math.pi * n / self.fft_size)
            - a3 * np.cos(6.0 * math.pi * n / self.fft_size)
        )
        self._win = w.astype(np.float32)
        self._win_scale = 2.0 / max(float(np.sum(w)), 1e-12)

        self._ring = np.zeros(self.fft_size, dtype=np.float32)
        self._pending: deque[tuple[np.ndarray, bool]] = deque(maxlen=64)
        self._pending_lock = threading.Lock()
        self._pending_ev = threading.Event()
        self._last_audio_mono = 0.0
        self._t0_mono = time.monotonic()

        self._srv: socket.socket | None = None
        self._subs: list[_Subscriber] = []
        self._subs_lock = threading.Lock()
        self._running = False
        self._accept_thread: threading.Thread | None = None
        self._fft_thread: threading.Thread | None = None

    @property
    def bound_port(self) -> int:
        if self._srv is None:
            return self.port
        return int(self._srv.getsockname()[1])

    @property
    def fps(self) -> int:
        return self._fps

    def set_fps(self, fps: int) -> int:
        self._fps = max(15, min(240, int(fps)))
        return self._fps

    def _now_us(self) -> int:
        return int((time.monotonic() - self._t0_mono) * 1_000_000)

    def start(self) -> None:
        if self._running:
            return
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind((self.host, self.port))
        self._srv.listen(8)
        self._srv.settimeout(0.25)
        self._running = True
        self._accept_thread = threading.Thread(target=self._accept_loop, name="ohf-ohft-accept", daemon=True)
        self._accept_thread.start()
        self._fft_thread = threading.Thread(target=self._fft_loop, name="ohf-ohft-fft", daemon=True)
        self._fft_thread.start()

    def stop(self) -> None:
        self._running = False
        self._pending_ev.set()
        if self._srv is not None:
            try:
                self._srv.close()
            except OSError:
                pass
        with self._subs_lock:
            for sub in list(self._subs):
                sub.closed = True
                try:
                    sub.conn.close()
                except OSError:
                    pass
            self._subs.clear()
        if self._accept_thread is not None:
            self._accept_thread.join(timeout=1.5)
        if self._fft_thread is not None:
            self._fft_thread.join(timeout=1.5)

    def push_audio(self, samples: np.ndarray, is_tx: bool = False) -> None:
        """Non-blocking audio tap called from RX callback or TX transmit path."""
        if not self._running or samples is None or len(samples) == 0:
            return
        with self._subs_lock:
            if not self._subs:
                return
        arr = np.asarray(samples, dtype=np.float32).reshape(-1)
        with self._pending_lock:
            self._pending.append((arr, bool(is_tx)))
        self._pending_ev.set()

    def emit_constellation(
        self,
        gear_idx: int,
        rv: int,
        carrier_hz: float,
        snr_db: float,
        evm_db: float,
        eq_symbols: np.ndarray,
    ) -> None:
        if not self._running or eq_symbols is None or len(eq_symbols) == 0:
            return
        pts = np.asarray(eq_symbols).reshape(-1)
        if len(pts) > 512:
            step = max(1, len(pts) // 512)
            pts = pts[::step][:512]
        iq = np.empty(len(pts) * 2, dtype="<i2")
        iq[0::2] = np.clip(np.rint(pts.real * 4096.0), -32768, 32767).astype("<i2")
        iq[1::2] = np.clip(np.rint(pts.imag * 4096.0), -32768, 32767).astype("<i2")
        payload = (
            struct.pack(
                "<QBBHfff",
                self._now_us(),
                int(gear_idx) & 0xFF,
                int(rv) & 0xFF,
                len(pts),
                float(carrier_hz),
                float(snr_db),
                float(evm_db),
            )
            + iq.tobytes()
        )
        self._broadcast(MSG_CONSTELLATION, SUB_CONSTELLATION, payload)

    def emit_waterfall_tag(
        self,
        duration_sec: float,
        carrier_hz: float,
        bw_hz: float,
        snr_db: float,
        gear_idx: int,
        tag_flags: int,
        callsign: str,
        label: str,
    ) -> None:
        if not self._running:
            return
        t_end = self._now_us()
        t_start = max(0, t_end - int(max(0.05, float(duration_sec)) * 1_000_000))
        cs_b = callsign.encode("utf-8")[:255]
        lbl_b = label.encode("utf-8")[:255]
        payload = (
            struct.pack(
                "<QQfffBBBB",
                t_start,
                t_end,
                float(carrier_hz),
                float(bw_hz),
                float(snr_db),
                int(gear_idx) & 0xFF,
                int(tag_flags) & 0xFF,
                len(cs_b),
                len(lbl_b),
            )
            + cs_b
            + lbl_b
        )
        self._broadcast(MSG_WATERFALL_TAG, SUB_WATERFALL_TAG, payload)

    def _broadcast(self, msg_type: int, sub_bit: int, payload: bytes) -> None:
        with self._subs_lock:
            subs = list(self._subs)
        for sub in subs:
            if sub.closed or not (sub.subscribe_mask & sub_bit):
                continue
            try:
                sub.q.put_nowait((msg_type, payload))
            except queue.Full:
                # Drop oldest frame so telemetry never backpressures audio/DSP
                try:
                    sub.q.get_nowait()
                except queue.Empty:
                    pass
                try:
                    sub.q.put_nowait((msg_type, payload))
                except queue.Full:
                    pass

    def _emit_fft_row(self, ring: np.ndarray, chunk_rms: float, chunk_peak: float, is_tx: bool) -> None:
        spec = np.fft.rfft(ring * self._win)
        mags = np.abs(spec[: self.n_bins]) * self._win_scale
        dbfs = 20.0 * np.log10(np.maximum(mags, 1e-6))
        bins_b = _dbfs_array_to_u8(dbfs)

        flags = self._state_flags_fn() if self._state_flags_fn is not None else 0
        if is_tx:
            flags |= FLAG_PTT
        if not is_tx and chunk_peak >= 0.96:
            flags |= FLAG_RX_CLIP

        rms_db = 20.0 * math.log10(max(chunk_rms, 1e-6))
        peak_db = 20.0 * math.log10(max(chunk_peak, 1e-6))
        rx_rms = -120.0 if is_tx else rms_db
        rx_peak = -120.0 if is_tx else peak_db
        tx_rms = rms_db if is_tx else -120.0
        tx_peak = peak_db if is_tx else -120.0
        ts_us = self._now_us()

        payload = (
            struct.pack(
                "<QIHHHBBfff",
                ts_us,
                self.fs_hz,
                self.fft_size,
                0,
                self.n_bins,
                flags & 0xFF,
                0,
                rx_rms,
                rx_peak,
                tx_rms,
            )
            + bins_b
        )
        self._broadcast(MSG_FFT_ROW, SUB_FFT_ROW, payload)
        if is_tx:
            meter_payload = struct.pack(
                "<QffffB3x",
                ts_us,
                rx_rms,
                rx_peak,
                tx_rms,
                tx_peak,
                flags & 0xFF,
            )
            self._broadcast(MSG_AUDIO_METER, SUB_AUDIO_METER, meter_payload)

    def _fft_loop(self) -> None:
        idle_bins = np.full(self.n_bins, -110.0, dtype=np.float32)
        while self._running:
            item: tuple[np.ndarray, bool] | None = None
            with self._pending_lock:
                if self._pending:
                    item = self._pending.popleft()
                    if not self._pending:
                        self._pending_ev.clear()
            if item is None:
                self._pending_ev.wait(timeout=0.05)
                self._pending_ev.clear()
                # Emit gentle heartbeat/noise-floor row while idle (e.g. UDP test backend)
                with self._subs_lock:
                    has_subs = bool(self._subs)
                if has_subs and (time.monotonic() - self._last_audio_mono) > 0.12:
                    flags = self._state_flags_fn() if self._state_flags_fn is not None else 0
                    payload = (
                        struct.pack(
                            "<QIHHHBBfff",
                            self._now_us(),
                            self.fs_hz,
                            self.fft_size,
                            0,
                            self.n_bins,
                            flags & 0xFF,
                            0,
                            -115.0,
                            -115.0,
                            -120.0,
                        )
                        + _dbfs_array_to_u8(idle_bins)
                    )
                    self._broadcast(MSG_FFT_ROW, SUB_FFT_ROW, payload)
                continue

            samples, is_tx = item
            self._last_audio_mono = time.monotonic()
            fps = self._fps
            hop = max(200, int(round(self.fs_hz / float(fps))))
            n_total = len(samples)
            pos = 0
            # Pace RX sub-hops against the chunk's real-time deadline (and wake immediately if a new
            # audio block arrives) so coarse OS timer ticks (Windows 15.6 ms) can never oversleep past
            # 50 ms and accumulate waterfall backlog or GIL pressure. Pace TX bursts in real time so
            # the TX level bar and waterfall track actual audio playback instead of flashing in <5 ms.
            pace_rx = (not is_tx) and (n_total <= 4800)
            chunk_budget_sec = float(n_total) / float(self.fs_hz)
            chunk_t0 = time.monotonic()
            tx_t0 = chunk_t0
            while pos < n_total and self._running:
                if is_tx:
                    with self._pending_lock:
                        if self._pending and not self._pending[0][1]:
                            # Live RX audio has resumed; yield immediately from TX replay
                            break
                end = min(n_total, pos + hop)
                seg = samples[pos:end]
                m = len(seg)
                if m >= self.fft_size:
                    self._ring[:] = seg[-self.fft_size :]
                else:
                    self._ring[:-m] = self._ring[m:]
                    self._ring[-m:] = seg
                rms = float(np.sqrt(np.mean(seg * seg))) if m else 0.0
                pk = float(np.max(np.abs(seg))) if m else 0.0
                self._last_audio_mono = time.monotonic()
                self._emit_fft_row(self._ring, rms, pk, is_tx)
                pos = end
                if pos < n_total:
                    if is_tx:
                        target_t = tx_t0 + (float(pos) / float(self.fs_hz))
                        rem = target_t - time.monotonic()
                        if rem > 0.001:
                            self._pending_ev.wait(timeout=rem)
                            with self._pending_lock:
                                if not self._pending:
                                    self._pending_ev.clear()
                    elif pace_rx:
                        with self._pending_lock:
                            has_backlog = bool(self._pending)
                        if not has_backlog:
                            target_t = min(
                                chunk_t0 + (float(pos) / float(self.fs_hz)),
                                chunk_t0 + max(0.0, chunk_budget_sec - 0.004),
                            )
                            rem = target_t - time.monotonic()
                            if rem > 0.002:
                                self._pending_ev.wait(timeout=rem)

    def _accept_loop(self) -> None:
        assert self._srv is not None
        while self._running:
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            try:
                conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            conn.settimeout(0.25)
            sub = _Subscriber(conn)
            with self._subs_lock:
                self._subs.append(sub)
            threading.Thread(target=self._sub_writer_loop, args=(sub,), daemon=True).start()
            threading.Thread(target=self._sub_reader_loop, args=(sub,), daemon=True).start()

    def _sub_reader_loop(self, sub: _Subscriber) -> None:
        buf = bytearray()
        try:
            while self._running and not sub.closed:
                try:
                    chunk = sub.conn.recv(256)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf.extend(chunk)
                while len(buf) >= _HDR_BYTES:
                    magic, ver, mtype, _flags, _seq, plen = struct.unpack_from(_HDR_FMT, buf, 0)
                    if magic != OHFT_MAGIC or ver != OHFT_VERSION or plen > 65536:
                        sub.closed = True
                        return
                    if len(buf) < _HDR_BYTES + plen:
                        break
                    payload = bytes(buf[_HDR_BYTES : _HDR_BYTES + plen])
                    del buf[: _HDR_BYTES + plen]
                    if mtype == MSG_CLIENT_HELLO and len(payload) == 4:
                        req_fps, sub_mask = struct.unpack("<HH", payload)
                        if req_fps > 0:
                            self.set_fps(req_fps)
                        sub.subscribe_mask = sub_mask
        except OSError:
            pass
        finally:
            sub.closed = True

    def _sub_writer_loop(self, sub: _Subscriber) -> None:
        try:
            while self._running and not sub.closed:
                try:
                    mtype, payload = sub.q.get(timeout=0.25)
                except queue.Empty:
                    continue
                sub.seq = (sub.seq + 1) & 0xFFFFFFFF
                raw = _pack_frame(mtype, sub.seq, payload)
                sub.conn.sendall(raw)
        except OSError:
            pass
        finally:
            sub.closed = True
            with self._subs_lock:
                if sub in self._subs:
                    self._subs.remove(sub)
            try:
                sub.conn.close()
            except OSError:
                pass
