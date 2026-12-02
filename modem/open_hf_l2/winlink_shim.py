"""Profile 1 Pat / Winlink B2F TCP TNC Compatibility Shim for open-hf-2800.

Exposes the familiar dual-port TCP TNC interface used by Pat/Winlink HF clients:
  - Control port (default 8300, CR-terminated ASCII commands):
      MYCALL <CALL>, LISTEN ON|OFF, BW2750|BW500, CONNECT <SRC> <DST>, DISCONNECT, ABORT, STATUS, ID
      Async notifications: CONNECTED <SRC> <DST> <BW>, DISCONNECTED, BUFFER <bytes>, OK
  - Data port (default 8301, raw cleartext byte stream):
      Pipes raw Winlink B2F / BBS bytes directly over L2 Reliable Stream #1 (IR-HARQ + ACM + zstd),
      eliminating double-ARQ and header tax while keeping existing ham email clients plug-and-play.
"""

from __future__ import annotations

import socket
import threading

from .acm import GEAR_INDEX
from .frames import StreamID
from .link_engine import OpenHFLinkEngine


class WinlinkTncShim:
    """Dual-port TCP TNC bridge (Control + Raw B2F Data) riding on OpenHFLinkEngine Stream #5 (WINLINK)."""

    STREAM_ID = int(StreamID.WINLINK)

    def __init__(
        self,
        engine: OpenHFLinkEngine,
        host: str = "127.0.0.1",
        ctrl_port: int = 8300,
        data_port: int = 8301,
    ) -> None:
        self.engine = engine
        if "winlink" not in self.engine.capabilities:
            self.engine.capabilities.append("winlink")
        self.host = host
        self.ctrl_port = int(ctrl_port)
        self.data_port = int(data_port)
        self.bw_mode: int = 2750
        self.listen_enabled: bool = True

        self._ctrl_srv: socket.socket | None = None
        self._data_srv: socket.socket | None = None
        self._ctrl_clients: list[socket.socket] = []
        self._data_clients: list[socket.socket] = []
        self._lock = threading.Lock()
        self._running = False

        self._prev_on_stream_data = engine.on_stream_data
        self._prev_on_state_change = engine.on_state_change
        self._prev_on_status_update = engine.on_status_update

        engine.on_stream_data = self._on_stream_data
        engine.on_state_change = self._on_state_change
        engine.on_status_update = self._on_status_update

    @property
    def bound_ctrl_port(self) -> int:
        return int(self._ctrl_srv.getsockname()[1]) if self._ctrl_srv else self.ctrl_port

    @property
    def bound_data_port(self) -> int:
        return int(self._data_srv.getsockname()[1]) if self._data_srv else self.data_port

    def start(self) -> None:
        if self._running:
            return
        self._ctrl_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._ctrl_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._ctrl_srv.bind((self.host, self.ctrl_port))
        self._ctrl_srv.listen(4)
        self._ctrl_srv.settimeout(0.25)

        self._data_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._data_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._data_srv.bind((self.host, self.data_port))
        self._data_srv.listen(4)
        self._data_srv.settimeout(0.25)

        self._running = True
        threading.Thread(target=self._accept_ctrl, name="ohf-tnc-ctrl", daemon=True).start()
        threading.Thread(target=self._accept_data, name="ohf-tnc-data", daemon=True).start()

    def stop(self) -> None:
        self._running = False
        for srv in (self._ctrl_srv, self._data_srv):
            if srv is not None:
                try:
                    srv.close()
                except OSError:
                    pass
        with self._lock:
            for c in self._ctrl_clients + self._data_clients:
                try:
                    c.close()
                except OSError:
                    pass
            self._ctrl_clients.clear()
            self._data_clients.clear()

    def _send_ctrl_line(self, line: str) -> None:
        raw = (line + "\r").encode("ascii", errors="replace")
        dead: list[socket.socket] = []
        with self._lock:
            for c in self._ctrl_clients:
                try:
                    c.sendall(raw)
                except OSError:
                    dead.append(c)
            for c in dead:
                if c in self._ctrl_clients:
                    self._ctrl_clients.remove(c)

    def _on_state_change(self, state: str, peer: str | None) -> None:
        if state == "CONNECTED" and peer:
            self._send_ctrl_line(f"CONNECTED {self.engine.local_addr.format()} {peer} {self.bw_mode}")
        elif state == "IDLE":
            self._send_ctrl_line("DISCONNECTED")
        if self._prev_on_state_change is not None:
            self._prev_on_state_change(state, peer)

    def _on_status_update(self, status: dict) -> None:
        self._send_ctrl_line(f"BUFFER {status.get('tx_queue_bytes', 0)}")
        if self._prev_on_status_update is not None:
            self._prev_on_status_update(status)

    def _on_stream_data(self, stream_id: int, offset: int, data: bytes, fin: bool) -> None:
        if stream_id == self.STREAM_ID and data:
            dead: list[socket.socket] = []
            with self._lock:
                for c in self._data_clients:
                    try:
                        c.sendall(data)
                    except OSError:
                        dead.append(c)
                for c in dead:
                    if c in self._data_clients:
                        self._data_clients.remove(c)
        if self._prev_on_stream_data is not None:
            self._prev_on_stream_data(stream_id, offset, data, fin)

    def _accept_ctrl(self) -> None:
        assert self._ctrl_srv is not None
        while self._running:
            try:
                conn, _ = self._ctrl_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._lock:
                self._ctrl_clients.append(conn)
            threading.Thread(target=self._handle_ctrl_client, args=(conn,), daemon=True).start()

    def _accept_data(self) -> None:
        assert self._data_srv is not None
        while self._running:
            try:
                conn, _ = self._data_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._lock:
                self._data_clients.append(conn)
            threading.Thread(target=self._handle_data_client, args=(conn,), daemon=True).start()

    def _handle_ctrl_client(self, conn: socket.socket) -> None:
        buf = bytearray()
        try:
            while self._running:
                try:
                    chunk = conn.recv(1024)
                except socket.timeout:
                    continue
                if not chunk:
                    break
                buf.extend(chunk)
                while b"\r" in buf or b"\n" in buf:
                    cr = buf.find(b"\r")
                    lf = buf.find(b"\n")
                    idx = min(x for x in (cr, lf) if x >= 0)
                    line = bytes(buf[:idx]).decode("ascii", errors="ignore").strip()
                    del buf[: idx + 1]
                    if not line:
                        continue
                    resp = self._exec_tnc_command(line)
                    if resp:
                        conn.sendall((resp + "\r").encode("ascii"))
        except OSError:
            pass
        finally:
            with self._lock:
                if conn in self._ctrl_clients:
                    self._ctrl_clients.remove(conn)
            try:
                conn.close()
            except OSError:
                pass

    def _exec_tnc_command(self, line: str) -> str:
        parts = line.split()
        cmd = parts[0].upper()
        if cmd == "MYCALL":
            return f"REGISTERED {self.engine.local_addr.format()}"
        if cmd == "LISTEN":
            self.listen_enabled = (len(parts) < 2 or parts[1].upper() == "ON")
            return "OK"
        if cmd == "BW500":
            self.bw_mode = 500
            self.engine.acm.min_idx = GEAR_INDEX["G0"]
            self.engine.acm.max_idx = GEAR_INDEX["G0"]
            self.engine.acm.current_idx = GEAR_INDEX["G0"]
            self.engine.control_gear = "G0"
            return "OK"
        if cmd in ("BW2300", "BW2750"):
            self.bw_mode = 2750
            self.engine.acm.max_idx = GEAR_INDEX["G7"]
            self.engine.control_gear = "G1"
            return "OK"
        if cmd == "CONNECT":
            # Accepts either `CONNECT <SRC> <DST>` (VARA style) or `CONNECT <DST>`
            dst = parts[2] if len(parts) >= 3 else (parts[1] if len(parts) == 2 else "")
            if not dst:
                return "WRONG"
            self.engine.open_stream(self.STREAM_ID, name="winlink-b2f", compressible=True, urgent=False)
            self.engine.connect(dst)
            return "OK"
        if cmd in ("DISCONNECT", "ABORT"):
            self.engine.disconnect()
            return "OK"
        if cmd == "ID":
            self.engine.send_station_id()
            return "OK"
        if cmd == "STATUS":
            st = self.engine.get_status()
            return f"STATUS {st['state']} GEAR={st['tx_gear']} BPS={st['tx_bps']} SNR={st['rx_snr_db']} BUFFER={st['tx_queue_bytes']}"
        if cmd == "PUBLIC":
            return "OK"
        return "WRONG"

    def _handle_data_client(self, conn: socket.socket) -> None:
        self.engine.open_stream(self.STREAM_ID, name="winlink-b2f", compressible=True, urgent=False)
        try:
            while self._running:
                try:
                    data = conn.recv(4096)
                except socket.timeout:
                    continue
                if not data:
                    break
                self.engine.send_stream_data(self.STREAM_ID, data)
                st = self.engine.get_status()
                self._send_ctrl_line(f"BUFFER {st['tx_queue_bytes']}")
        except OSError:
            pass
        finally:
            with self._lock:
                if conn in self._data_clients:
                    self._data_clients.remove(conn)
            try:
                conn.close()
            except OSError:
                pass
