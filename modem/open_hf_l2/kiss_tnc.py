"""Optional KISS-over-TCP (default port :8100) TNC Server for open-hf-2800.

Allows AX.25 / APRS / packet applications (APRSISCE/32, PinPoint APRS, YAAC, BPQ32 KISS ports,
QtTermTCP) to send and receive frames over open-hf-2800's LDPC/OFDM FEC-only datagrams
(`StreamID.KISS = 12`).

Notes:
  - Unconnected UI / APRS / short packet frames map 1:1 to FEC-only DGRAMs with zero double-ARQ.
  - Mandatory FCC § 97.119 station identification, LBT busy gating, and `--unattended` bandplan
    policy are enforced centrally by `OpenHFLinkEngine`.
  - For connected bulk traffic (Winlink, BBS, chat, file transfers), prefer TCP :8300/:8301
    (`WinlinkTncShim`) to get native IR-HARQ + ACM without layering AX.25 stop-and-wait ARQ.
"""

from __future__ import annotations

import socket
import threading
from typing import Any

from .frames import StreamID
from .link_engine import OpenHFLinkEngine

FEND = 0xC0
FESC = 0xDB
TFEND = 0xDC
TFESC = 0xDD

KISS_CMD_DATA = 0x00
KISS_CMD_RETURN = 0xFF
MAX_KISS_FRAME_BYTES = 2048


def kiss_encode(payload: bytes, port: int = 0, cmd: int = KISS_CMD_DATA) -> bytes:
    """Wrap raw AX.25/packet bytes in a standard KISS frame (`FEND <type> <escaped> FEND`)."""
    type_byte = ((port & 0x0F) << 4) | (cmd & 0x0F)
    out = bytearray([FEND, type_byte])
    for b in payload:
        if b == FEND:
            out.extend((FESC, TFEND))
        elif b == FESC:
            out.extend((FESC, TFESC))
        else:
            out.append(b)
    out.append(FEND)
    return bytes(out)


def kiss_decode_stream(buf: bytearray) -> list[tuple[int, int, bytes]]:
    """Extract all complete KISS frames from `buf` in place.

    Returns a list of `(port, cmd, payload)` tuples for each non-empty frame.
    """
    frames: list[tuple[int, int, bytes]] = []
    while True:
        try:
            start = buf.index(FEND)
        except ValueError:
            buf.clear()
            break
        if start > 0:
            del buf[:start]
        # Skip repeated leading FEND delimiters
        pos = 0
        while pos < len(buf) and buf[pos] == FEND:
            pos += 1
        if pos >= len(buf):
            # Keep a single trailing FEND for the next frame start
            del buf[:-1]
            break
        try:
            end = buf.index(FEND, pos)
        except ValueError:
            # Incomplete frame; trim duplicate leading FENDs and wait for more bytes
            if pos > 1:
                del buf[: pos - 1]
            if len(buf) > MAX_KISS_FRAME_BYTES * 2:
                buf.clear()
            break

        raw = bytes(buf[pos:end])
        del buf[:end]  # Keep the closing FEND as potential next-frame opener

        if not raw:
            continue
        type_byte = raw[0]
        if type_byte == KISS_CMD_RETURN:
            frames.append((0, KISS_CMD_RETURN, b""))
            continue
        port = (type_byte >> 4) & 0x0F
        cmd = type_byte & 0x0F
        payload = bytearray()
        i = 1
        n = len(raw)
        while i < n:
            b = raw[i]
            if b == FESC and (i + 1) < n:
                nxt = raw[i + 1]
                if nxt == TFEND:
                    payload.append(FEND)
                elif nxt == TFESC:
                    payload.append(FESC)
                else:
                    payload.append(nxt)
                i += 2
            else:
                payload.append(b)
                i += 1
        if len(payload) <= MAX_KISS_FRAME_BYTES:
            frames.append((port, cmd, bytes(payload)))
    return frames


class KissTncServer:
    """Multi-client KISS-over-TCP server bridging AX.25/packet frames over `StreamID.KISS` DGRAMs."""

    STREAM_ID = int(StreamID.KISS)

    def __init__(
        self,
        engine: OpenHFLinkEngine,
        host: str = "127.0.0.1",
        port: int = 8100,
    ) -> None:
        self.engine = engine
        if "kiss" not in self.engine.capabilities:
            self.engine.capabilities.append("kiss")
        self.host = host
        self.port = int(port)
        self._srv: socket.socket | None = None
        self._clients: list[socket.socket] = []
        self._lock = threading.Lock()
        self._running = False
        self._accept_thread: threading.Thread | None = None

        self._prev_on_dgram_rx_meta = engine.on_dgram_rx_meta
        engine.on_dgram_rx_meta = self._on_dgram_rx_meta

    @property
    def bound_port(self) -> int:
        return int(self._srv.getsockname()[1]) if self._srv is not None else self.port

    def start(self) -> None:
        if self._running:
            return
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind((self.host, self.port))
        self._srv.listen(4)
        self._srv.settimeout(0.25)
        self._running = True
        self._accept_thread = threading.Thread(target=self._accept_loop, name="ohf-kiss-accept", daemon=True)
        self._accept_thread.start()

    def stop(self) -> None:
        self._running = False
        if self._srv is not None:
            try:
                self._srv.close()
            except OSError:
                pass
        with self._lock:
            for c in list(self._clients):
                try:
                    c.close()
                except OSError:
                    pass
            self._clients.clear()
        if self._accept_thread is not None:
            self._accept_thread.join(timeout=1.5)

    def _broadcast_kiss(self, payload: bytes) -> None:
        frame = kiss_encode(payload)
        dead: list[socket.socket] = []
        with self._lock:
            for c in self._clients:
                try:
                    c.sendall(frame)
                except OSError:
                    dead.append(c)
            for c in dead:
                if c in self._clients:
                    self._clients.remove(c)
                try:
                    c.close()
                except OSError:
                    pass

    def _on_dgram_rx_meta(self, meta: dict[str, Any]) -> None:
        if int(meta.get("stream_id", -1)) == self.STREAM_ID:
            payload = meta.get("payload", b"")
            if isinstance(payload, (bytes, bytearray)) and payload:
                self._broadcast_kiss(bytes(payload))
        if self._prev_on_dgram_rx_meta is not None:
            self._prev_on_dgram_rx_meta(meta)

    def _accept_loop(self) -> None:
        assert self._srv is not None
        while self._running:
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.25)
            with self._lock:
                self._clients.append(conn)
            threading.Thread(target=self._client_loop, args=(conn,), daemon=True).start()

    def _client_loop(self, conn: socket.socket) -> None:
        buf = bytearray()
        try:
            while self._running:
                try:
                    chunk = conn.recv(4096)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf.extend(chunk)
                for _port, cmd, payload in kiss_decode_stream(buf):
                    if cmd == KISS_CMD_DATA and payload:
                        tx_gear = "N1" if self.engine.narrow_only else self.engine.acm.current_gear.gear_id
                        try:
                            self.engine.send_datagram(
                                dst_callsign="CQ",
                                payload=payload,
                                gear_id=tx_gear,
                                stream_id=self.STREAM_ID,
                            )
                        except Exception:
                            pass
        except OSError:
            pass
        finally:
            with self._lock:
                if conn in self._clients:
                    self._clients.remove(conn)
            try:
                conn.close()
            except OSError:
                pass
