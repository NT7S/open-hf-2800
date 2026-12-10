"""Regression tests for M3 review follow-ups (Python side of the shared Rust/Python behaviour).

Covers:
  1. Strict boolean API fields: a wrong-typed `enabled` is rejected, never read as the default
     (for SET_IGNORE_BUSY the default would turn the busy override on).
  2. Bounded API and Winlink control-port line buffers.
"""

from __future__ import annotations

import json
from pathlib import Path
import socket
import sys
import time

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "sim", _ROOT / "bench", _ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import MAX_API_LINE_BYTES, L2ApiServer, _req_bool
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import SimHFChannelHub, SimRigBackend
from open_hf_l2.winlink_shim import MAX_TNC_CTRL_LINE_BYTES, WinlinkTncShim


def _make_api() -> tuple[L2ApiServer, OpenHFLinkEngine]:
    eng = OpenHFLinkEngine("N0BOOL", SimRigBackend(SimHFChannelHub(), "N0BOOL"), cw_id_enabled=False)
    return L2ApiServer(eng, port=0), eng


def _cmd(api: L2ApiServer, obj: dict) -> dict:
    return api._handle_cmd(json.dumps(obj).encode("utf-8"))


def test_req_bool_is_strict() -> None:
    assert _req_bool({}, "x", True) is True
    assert _req_bool({"x": None}, "x", False) is False
    assert _req_bool({}, "x", None) is None
    assert _req_bool({"x": True}, "x", False) is True
    assert _req_bool({"x": 0}, "x", True) is False
    assert _req_bool({"x": 1}, "x", False) is True
    for bad in ("false", "true", "", 0.0, 2, -1, [], {}):
        try:
            _req_bool({"x": bad}, "x", True)
        except ValueError as exc:
            assert "'x' must be a boolean" in str(exc)
        else:
            raise AssertionError(f"{bad!r} must be rejected")
    print("[PASS] _req_bool accepts only booleans and 0/1")


def test_set_ignore_busy_rejects_non_boolean_enabled() -> None:
    api, eng = _make_api()
    assert eng.ignore_busy is False
    for bad in ("false", "true", 0.0, 2, [], {}):
        r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": bad})
        assert r["ok"] is False and "'enabled' must be a boolean" in r["error"], (bad, r)
        assert eng.ignore_busy is False, f"enabled={bad!r} must not change the override"
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": 1})
    assert r["ok"] is True and r["ignore_busy"] is True, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": 0})
    assert r["ok"] is True and r["ignore_busy"] is False, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": True})
    assert r["ignore_busy"] is True, r
    r = _cmd(api, {"cmd": "SET_IGNORE_BUSY", "enabled": False})
    assert r["ignore_busy"] is False, r
    r = _cmd(api, {"cmd": "SET_TX_HOLD", "enabled": "yes"})
    assert r["ok"] is False, f"SET_TX_HOLD must also reject non-booleans: {r}"
    print("[PASS] SET_IGNORE_BUSY / SET_TX_HOLD reject non-boolean 'enabled'")


def _flood_without_newline(port: int, n_bytes: int) -> bytes:
    """Send `n_bytes` with no line terminator; return everything the server sends until it hangs up."""
    with socket.create_connection(("127.0.0.1", port), timeout=10.0) as s:
        s.settimeout(10.0)
        block = b"x" * 65536
        sent = 0
        try:
            while sent < n_bytes:
                sent += s.send(block[: min(len(block), n_bytes - sent)])
        except OSError:
            pass  # server may hang up before we finish
        got = bytearray()
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline:
            try:
                chunk = s.recv(65536)
            except socket.timeout:
                break
            except OSError:
                # Closing with our unread flood still queued makes the kernel send RST: also a hang-up.
                return bytes(got)
            if not chunk:
                return bytes(got)
            got.extend(chunk)
        raise AssertionError(f"server did not close the connection; got {bytes(got[-200:])!r}")


def test_api_line_buffer_is_capped() -> None:
    api, _eng = _make_api()
    api.start()
    try:
        got = _flood_without_newline(api.bound_port, MAX_API_LINE_BYTES + 200_000)
        lines = [json.loads(x) for x in got.decode("utf-8").splitlines() if x.strip()]
        errs = [x for x in lines if x.get("ok") is False]
        assert errs and "exceeds" in errs[-1]["error"], lines[-3:]
        # Server still serves new clients
        with socket.create_connection(("127.0.0.1", api.bound_port), timeout=5.0) as s:
            s.sendall(b'{"cmd":"STATUS"}\n')
            f = s.makefile("rb")
            seen = [json.loads(f.readline()) for _ in range(3)]
            assert any(x.get("event") == "LINK_STATUS" and x.get("ok") is True for x in seen), seen
    finally:
        api.stop()
    print("[PASS] API closes a client whose line exceeds MAX_API_LINE_BYTES")


def test_winlink_ctrl_line_buffer_is_capped() -> None:
    _api, eng = _make_api()
    shim = WinlinkTncShim(eng, ctrl_port=0, data_port=0)
    shim.start()
    try:
        got = _flood_without_newline(shim.bound_ctrl_port, MAX_TNC_CTRL_LINE_BYTES * 4)
        assert got.endswith(b"WRONG\r"), got[-50:]
    finally:
        shim.stop()
    print("[PASS] Winlink control port closes a client whose line exceeds MAX_TNC_CTRL_LINE_BYTES")


if __name__ == "__main__":
    test_req_bool_is_strict()
    test_set_ignore_busy_rejects_non_boolean_enabled()
    test_api_line_buffer_is_capped()
    test_winlink_ctrl_line_buffer_is_capped()
    print("[PASS] All M3 review hardening tests passed!")
