"""Layer 2 Link API TCP/IPC Server and Client for open-hf-2800 (JSON-lines over local TCP).

Exposes the three core Layer 2 primitives from docs/06-upper-layers-and-networking.md:
  1. Multiplexed Reliable Streams (`STREAM_OPEN`, `STREAM_DATA`, `STREAM_RESUME`)
  2. Best-Effort FEC-Only Datagrams (`DGRAM_TX`, `DGRAM_RX`)
  3. Live Link Telemetry & Backpressure (`LINK_STATUS`, `STATE`)
"""

from __future__ import annotations

import base64
import json
from pathlib import Path
import queue
import socket
import threading
from typing import Any

from .callsign import CallsignAddress
from .file_transfer import AutoFileReceiver, FILE_STREAM_ID
from .link_engine import OpenHFLinkEngine


class L2ApiServer:
    """Multi-client local TCP JSON-lines server exposing OpenHFLinkEngine (with optional auto-receive inbox)."""

    def __init__(
        self,
        engine: OpenHFLinkEngine,
        host: str = "127.0.0.1",
        port: int = 7350,
        rx_dir: Path | str | None = None,
    ) -> None:
        self.engine = engine
        self.host = host
        self.port = int(port)
        self._srv: socket.socket | None = None
        self._clients: list[socket.socket] = []
        self._clients_lock = threading.Lock()
        self._running = False
        self._accept_thread: threading.Thread | None = None
        self.file_receiver: AutoFileReceiver | None = (
            AutoFileReceiver(Path(rx_dir), on_event=self._broadcast) if rx_dir else None
        )

        # Chain engine callbacks (preserving any existing callbacks, e.g. WinlinkTncShim!)
        self._prev_on_stream_data = engine.on_stream_data
        self._prev_on_dgram_rx = engine.on_dgram_rx
        self._prev_on_state_change = engine.on_state_change
        self._prev_on_status_update = engine.on_status_update
        self._prev_on_resume_req = engine.on_stream_resume_req

        engine.on_stream_data = self._on_stream_data
        engine.on_dgram_rx = self._on_dgram_rx
        engine.on_state_change = self._on_state_change
        engine.on_status_update = self._on_status_update
        engine.on_stream_resume_req = self._on_resume_req

    @property
    def bound_port(self) -> int:
        if self._srv is None:
            return self.port
        return int(self._srv.getsockname()[1])

    def start(self) -> None:
        if self._running:
            return
        self._srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind((self.host, self.port))
        self._srv.listen(8)
        self._srv.settimeout(0.25)
        self._running = True
        self._accept_thread = threading.Thread(target=self._accept_loop, name="ohf-api-accept", daemon=True)
        self._accept_thread.start()

    def stop(self) -> None:
        self._running = False
        if self._srv is not None:
            try:
                self._srv.close()
            except OSError:
                pass
        with self._clients_lock:
            for c in list(self._clients):
                try:
                    c.close()
                except OSError:
                    pass
            self._clients.clear()
        if self._accept_thread is not None:
            self._accept_thread.join(timeout=1.5)

    def _broadcast(self, msg: dict[str, Any]) -> None:
        raw = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
        dead: list[socket.socket] = []
        with self._clients_lock:
            for c in self._clients:
                try:
                    c.sendall(raw)
                except OSError:
                    dead.append(c)
            for c in dead:
                if c in self._clients:
                    self._clients.remove(c)
                try:
                    c.close()
                except OSError:
                    pass

    def _on_stream_data(self, stream_id: int, offset: int, data: bytes, fin: bool) -> None:
        self._broadcast(
            {
                "event": "STREAM_DATA",
                "stream_id": stream_id,
                "offset": offset,
                "data_b64": base64.b64encode(data).decode("ascii"),
                "fin": fin,
            }
        )
        if stream_id == FILE_STREAM_ID and self.file_receiver is not None:
            self.file_receiver.feed_chunk(offset, data, fin, snr_db=self.engine.last_rx_snr_db)
        if self._prev_on_stream_data is not None:
            self._prev_on_stream_data(stream_id, offset, data, fin)

    def _on_dgram_rx(self, src: CallsignAddress, stream_id: int, payload: bytes, snr_db: float) -> None:
        self._broadcast(
            {
                "event": "DGRAM_RX",
                "src": src.format(),
                "stream_id": stream_id,
                "data_b64": base64.b64encode(payload).decode("ascii"),
                "snr_db": round(float(snr_db), 2),
            }
        )
        if self._prev_on_dgram_rx is not None:
            self._prev_on_dgram_rx(src, stream_id, payload, snr_db)

    def _on_state_change(self, state: str, peer: str | None) -> None:
        self._broadcast({"event": "STATE", "state": state, "peer": peer})
        # If auto-receive inbox has a partial file on disk when peer reconnects, request automatic STREAM_RESUME!
        if state == "CONNECTED" and self.file_receiver is not None and self.file_receiver.partial_bytes > 0:
            self.engine.request_stream_resume(FILE_STREAM_ID, self.file_receiver.partial_bytes)
        if self._prev_on_state_change is not None:
            self._prev_on_state_change(state, peer)

    def _on_status_update(self, status: dict[str, Any]) -> None:
        self._broadcast({"event": "LINK_STATUS", **status})
        if self._prev_on_status_update is not None:
            self._prev_on_status_update(status)

    def _on_resume_req(self, stream_id: int, rx_offset: int) -> None:
        self._broadcast({"event": "STREAM_RESUME_REQ", "stream_id": stream_id, "rx_offset": rx_offset})
        if self._prev_on_resume_req is not None:
            self._prev_on_resume_req(stream_id, rx_offset)

    def _accept_loop(self) -> None:
        assert self._srv is not None
        while self._running:
            try:
                conn, _ = self._srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            conn.settimeout(0.5)
            with self._clients_lock:
                self._clients.append(conn)
            # Push initial status snapshot on connect
            try:
                snap = {"event": "LINK_STATUS", **self.engine.get_status()}
                conn.sendall((json.dumps(snap, separators=(",", ":")) + "\n").encode("utf-8"))
            except OSError:
                pass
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
                while b"\n" in buf:
                    idx = buf.index(b"\n")
                    line = bytes(buf[:idx]).strip()
                    del buf[: idx + 1]
                    if not line:
                        continue
                    resp = self._handle_cmd(line)
                    conn.sendall((json.dumps(resp, separators=(",", ":")) + "\n").encode("utf-8"))
        except OSError:
            pass
        finally:
            with self._clients_lock:
                if conn in self._clients:
                    self._clients.remove(conn)
            try:
                conn.close()
            except OSError:
                pass

    def _handle_cmd(self, line: bytes) -> dict[str, Any]:
        try:
            req = json.loads(line.decode("utf-8"))
            cmd = str(req.get("cmd", "")).upper()
            if cmd == "STATUS":
                return {"ok": True, "event": "LINK_STATUS", **self.engine.get_status()}
            if cmd == "CONNECT":
                self.engine.connect(str(req["peer"]), initial_gear=req.get("gear"))
                return {"ok": True, "cmd": cmd}
            if cmd == "DISCONNECT":
                self.engine.disconnect()
                return {"ok": True, "cmd": cmd}
            if cmd == "STREAM_OPEN":
                self.engine.open_stream(
                    stream_id=int(req.get("stream_id", 1)),
                    name=str(req.get("name", "")),
                    compressible=bool(req.get("compressible", True)),
                    urgent=bool(req.get("urgent", False)),
                    resume_offset=int(req.get("resume_offset", 0)),
                )
                return {"ok": True, "cmd": cmd}
            if cmd == "STREAM_DATA":
                raw = base64.b64decode(req["data_b64"])
                q_len = self.engine.send_stream_data(
                    stream_id=int(req.get("stream_id", 1)),
                    data=raw,
                    fin=bool(req.get("fin", False)),
                    urgent=req.get("urgent"),
                    compressible=req.get("compressible"),
                )
                return {"ok": True, "cmd": cmd, "tx_buf_bytes": q_len}
            if cmd == "STREAM_RESUME":
                self.engine.request_stream_resume(int(req.get("stream_id", 1)), int(req.get("rx_offset", 0)))
                return {"ok": True, "cmd": cmd}
            if cmd == "DGRAM_TX":
                raw = base64.b64decode(req["data_b64"])
                self.engine.send_datagram(
                    dst_callsign=str(req.get("dst", "CQ")),
                    payload=raw,
                    gear_id=req.get("gear"),
                    stream_id=int(req.get("stream_id", 0)),
                )
                return {"ok": True, "cmd": cmd}
            if cmd == "ID_NOW":
                self.engine.send_station_id(str(req.get("text", "")))
                return {"ok": True, "cmd": cmd}
            return {"ok": False, "error": f"Unknown cmd: {cmd}"}
        except Exception as exc:
            return {"ok": False, "error": str(exc)}


class L2ApiClient:
    """Lightweight client for talking to a running L2ApiServer over local TCP."""

    def __init__(self, host: str = "127.0.0.1", port: int = 7350, timeout: float = 3.0) -> None:
        self._sock = socket.create_connection((host, int(port)), timeout=timeout)
        self._sock.settimeout(0.25)
        self.events: queue.Queue[dict[str, Any]] = queue.Queue()
        self._resp_q: queue.Queue[dict[str, Any]] = queue.Queue()
        self._closed = False
        self._rx_thread = threading.Thread(target=self._rx_loop, daemon=True)
        self._rx_thread.start()

    def _rx_loop(self) -> None:
        buf = bytearray()
        while not self._closed:
            try:
                chunk = self._sock.recv(4096)
            except socket.timeout:
                continue
            except OSError:
                break
            if not chunk:
                break
            buf.extend(chunk)
            while b"\n" in buf:
                idx = buf.index(b"\n")
                line = bytes(buf[:idx]).strip()
                del buf[: idx + 1]
                if not line:
                    continue
                try:
                    obj = json.loads(line.decode("utf-8"))
                except Exception:
                    continue
                if "ok" in obj:
                    self._resp_q.put(obj)
                else:
                    self.events.put(obj)

    def send_cmd(self, payload: dict[str, Any], timeout: float = 3.0) -> dict[str, Any]:
        raw = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
        self._sock.sendall(raw)
        return self._resp_q.get(timeout=timeout)

    def connect_peer(self, peer: str, gear: str | None = None) -> dict[str, Any]:
        req: dict[str, Any] = {"cmd": "CONNECT", "peer": peer}
        if gear:
            req["gear"] = gear
        return self.send_cmd(req)

    def disconnect_peer(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "DISCONNECT"})

    def open_stream(
        self,
        stream_id: int,
        name: str = "",
        compressible: bool = True,
        urgent: bool = False,
        resume_offset: int = 0,
    ) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "STREAM_OPEN",
                "stream_id": stream_id,
                "name": name,
                "compressible": compressible,
                "urgent": urgent,
                "resume_offset": resume_offset,
            }
        )

    def send_stream_data(self, stream_id: int, data: bytes, fin: bool = False) -> dict[str, Any]:
        return self.send_cmd(
            {
                "cmd": "STREAM_DATA",
                "stream_id": stream_id,
                "data_b64": base64.b64encode(data).decode("ascii"),
                "fin": fin,
            }
        )

    def send_dgram(self, dst: str, data: bytes, gear: str | None = None) -> dict[str, Any]:
        req: dict[str, Any] = {
            "cmd": "DGRAM_TX",
            "dst": dst,
            "data_b64": base64.b64encode(data).decode("ascii"),
        }
        if gear:
            req["gear"] = gear
        return self.send_cmd(req)

    def get_status(self) -> dict[str, Any]:
        return self.send_cmd({"cmd": "STATUS"})

    def next_event(self, timeout: float = 0.5) -> dict[str, Any] | None:
        try:
            return self.events.get(timeout=timeout)
        except queue.Empty:
            return None

    def close(self) -> None:
        self._closed = True
        try:
            self._sock.close()
        except OSError:
            pass
