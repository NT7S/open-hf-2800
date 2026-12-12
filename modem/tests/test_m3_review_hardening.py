"""Regression tests for M3 review follow-ups (Python side of the shared Rust/Python behaviour).

Covers:
  1. Strict boolean API fields: a wrong-typed `enabled` is rejected, never read as the default
     (for SET_IGNORE_BUSY the default would turn the busy override on).
  2. Bounded API and Winlink control-port line buffers.
  3. Strict numeric API fields (M4 review): wrong-typed or out-of-range numbers are rejected like Rust
     `parse_opt_u64`/`parse_opt_f64`, and a bad SET_FREQ never clears the manual dial frequency.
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

from open_hf_l2.api_server import MAX_API_LINE_BYTES, L2ApiServer, _req_bool, _req_float, _req_uint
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


def test_req_numeric_helpers_are_strict() -> None:
    assert _req_uint({}, "n", 7) == 7
    assert _req_uint({"n": None}, "n", None) is None
    assert _req_uint({"n": 0}, "n", None) == 0
    assert _req_uint({"n": 123_456}, "n", None) == 123_456
    assert _req_uint({"n": 65535}, "n", None, 0xFFFF) == 65535
    assert _req_uint({"n": 255}, "n", None, 0xFF) == 255
    for bad in (-1, 1.5, 1.0, "5", True, False, [], {}):
        try:
            _req_uint({"n": bad}, "n", 0)
        except ValueError as exc:
            assert "'n'" in str(exc)
        else:
            raise AssertionError(f"_req_uint must reject {bad!r}")
    for value, limit in ((65536, 0xFFFF), (256, 0xFF)):
        try:
            _req_uint({"n": value}, "n", 0, limit)
        except ValueError as exc:
            assert "out of range" in str(exc)
        else:
            raise AssertionError(f"{value} must be out of range for max {limit}")

    assert _req_float({}, "x", 1.5) == 1.5
    assert _req_float({"x": None}, "x", None) is None
    assert _req_float({"x": -3.5}, "x", None) == -3.5
    assert _req_float({"x": 42}, "x", None) == 42.0
    for bad in ("1.5", True, False, [], {}, float("nan"), float("inf")):
        try:
            _req_float({"x": bad}, "x", 0.0)
        except ValueError as exc:
            assert "'x'" in str(exc)
        else:
            raise AssertionError(f"_req_float must reject {bad!r}")
    print("[PASS] _req_uint / _req_float accept only in-range JSON numbers of the right kind")


def test_api_rejects_non_numeric_fields_and_preserves_state() -> None:
    api, eng = _make_api()
    r = _cmd(api, {"cmd": "SET_FREQ", "freq_hz": 14_115_000.0})
    assert r["ok"] is True, r
    assert eng.get_status()["dial_freq_hz"] == 14_115_000.0

    # Wrong-typed SET_FREQ fields are errors and must not clear the manual dial frequency.
    for bad in (
        {"cmd": "SET_FREQ", "freq_hz": "bad"},
        {"cmd": "SET_FREQ", "freq_hz": True},
        {"cmd": "SET_FREQ", "freq_mhz": "14.115"},
        {"cmd": "SET_FREQ", "freq": []},
        {"cmd": "QSY", "freq_hz": "14115000"},
    ):
        r = _cmd(api, bad)
        assert r["ok"] is False, (bad, r)
        assert eng.get_status()["dial_freq_hz"] == 14_115_000.0, f"{bad} must keep the dial frequency"

    r = _cmd(api, {"cmd": "SET_FREQ", "freq": 7_088_000})
    assert r["ok"] is True, r
    assert eng.get_status()["dial_freq_hz"] == 7_088_000.0
    r = _cmd(api, {"cmd": "SET_FREQ"})
    assert r["ok"] is True and r["source"] == "cleared", r

    # Same table as the Rust unit test handle_cmd_rejects_non_numeric_fields_and_preserves_state.
    bad_cmds = [
        ({"cmd": "CONNECT", "peer": "W1AW", "carrier_hz": "1500"}, "'carrier_hz'"),
        ({"cmd": "STREAM_OPEN", "stream_id": "1"}, "'stream_id'"),
        ({"cmd": "STREAM_OPEN", "stream_id": 300}, "'stream_id'"),
        ({"cmd": "STREAM_OPEN", "resume_offset": -5}, "'resume_offset'"),
        ({"cmd": "STREAM_DATA", "data_b64": "QQ==", "stream_id": True}, "'stream_id'"),
        ({"cmd": "STREAM_RESUME", "stream_id": 999}, "'stream_id'"),
        ({"cmd": "STREAM_RESUME", "rx_offset": "0"}, "'rx_offset'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "seq": 70_000}, "'seq'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "rv": 256}, "'rv'"),
        ({"cmd": "DGRAM_TX", "data_b64": "QQ==", "backoff_ms": "10"}, "'backoff_ms'"),
        ({"cmd": "TX_CANCEL", "seq": "12"}, "'seq'"),
        ({"cmd": "SET_BUSY_SETTINGS", "extra_offset_db": "2.0"}, "'extra_offset_db'"),
        ({"cmd": "SET_BUSY_SETTINGS", "sensitivity": 123}, "'sensitivity'"),
        ({"cmd": "SET_TX_EXPIRE", "tx_expire_sec": "30"}, "'tx_expire_sec'"),
        ({"cmd": "GET_HEARD", "max_age_sec": "60"}, "'max_age_sec'"),
        ({"cmd": "BEACON_TX", "pwr_dbm": 300}, "'pwr_dbm'"),
        ({"cmd": "BEACON_TX", "caps": "1"}, "'caps'"),
        ({"cmd": "BEACON_CONFIG", "interval_sec": "300"}, "'interval_sec'"),
        ({"cmd": "SET_WATERFALL_FPS", "fps": "60"}, "'fps'"),
        ({"cmd": "SET_WATERFALL_FPS", "fps": -10}, "'fps'"),
        ({"cmd": "PTT_TEST", "duration_ms": "500"}, "'duration_ms'"),
        ({"cmd": "SET_TX_GAIN", "gain": "0.5"}, "'gain'"),
        ({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "duration_sec": "5"}, "'duration_sec'"),
        ({"cmd": "CALIBRATE_TX", "mode": "burst_g4", "gain": True}, "'gain'"),
    ]
    for req, field in bad_cmds:
        r = _cmd(api, req)
        assert r["ok"] is False, (req, r)
        assert field in r.get("error", ""), (req, field, r)

    # The busy settings, TX expiry and gain are untouched by the rejected requests above.
    assert eng.busy_sensitivity == "normal"
    r = _cmd(api, {"cmd": "SET_WATERFALL_FPS", "fps": 5})
    assert r["ok"] is True and r["fps"] == 15, r
    r = _cmd(api, {"cmd": "SET_WATERFALL_FPS", "fps": 500})
    assert r["ok"] is True and r["fps"] == 240, r
    r = _cmd(api, {"cmd": "SET_TX_GAIN", "gain": 0.42})
    assert r["ok"] is True and r["gain"] == 0.42, r
    print("[PASS] API rejects wrong-typed numeric fields (Rust parity) and keeps existing state")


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


def test_ssid_peer_receives_harq_nack_on_crc_fail() -> None:
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import RxBurstPacket

    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("NT7S-2", SimRigBackend(hub, "NT7S-2"), cw_id_enabled=False)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-1")
        eng.session_id = 0x1234
        eng.session_carrier_hz = 1500.0

    tx_phy = HARQPhyModem()
    frame = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("NT7S-1"),
        dst=CallsignAddress.parse("NT7S-2"),
        seq=47482,
        session_id=0x1234,
        payload=bytes([0x5A]) * 600,
    )
    tx_bb = tx_phy.encode_harq_burst(pack_l2_frame(frame), "G5", "NT7S-1", 47482, rv=0).baseband_iq.copy()
    tx_bb[(len(tx_bb) * 6) // 10 :] = 0.0  # Keep preamble/header intact; break payload CRC
    eng._handle_rx_packet(RxBurstPacket(samples=tx_bb, fs_hz=48000, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))

    with eng._lock:
        assert len(eng._pending_control_tx) == 1, f"expected NACK SACK for SSID peer, got {eng._pending_control_tx}"
        sack = eng._pending_control_tx[0].frame
        assert sack.ftype == FrameType.SACK
        assert sack.dst.format() == "NT7S-1"
        assert sack.meta["ack_seq"] == 47482
        assert sack.meta["ok"] is False
        assert sack.meta["next_rv"] == 1
    print("[PASS] SSID peer receives HARQ NACK SACK on payload CRC fail")


def test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear() -> None:
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, SubFrame, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import BaseRigBackend, RxBurstPacket

    tx_times: list[float] = []
    busy_cleared_before_tx: list[bool] = []
    eng_holder: list[OpenHFLinkEngine] = []

    class _GuardedRig(BaseRigBackend):
        def transmit(self, baseband_iq, usb_audio) -> None:
            tx_times.append(time.monotonic())
            if eng_holder:
                busy_cleared_before_tx.append(eng_holder[0]._busy_hold_started == 0.0)

        def receive(self, timeout_sec: float = 0.05):
            return None

        def rx_turnaround_guard_sec(self) -> float:
            return 0.12

        def post_sack_yield_sec(self) -> float:
            return 0.50

    eng = OpenHFLinkEngine("NT7S-1", _GuardedRig(), cw_id_enabled=False)
    eng_holder.append(eng)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-2")
        eng.session_id = 0x4242
        eng.session_carrier_hz = 1500.0
    eng.send_stream_data(1, b"hello mid-file", fin=False, urgent=True, compressible=False)

    tx_phy = HARQPhyModem()
    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=CallsignAddress.parse("NT7S-2"),
        dst=CallsignAddress.parse("NT7S-1"),
        seq=100,
        session_id=0x4242,
        subframes=[SubFrame(stream_id=2, flags=0, stream_offset=0, payload=b"chunk1")],
    )
    bb = tx_phy.encode_harq_burst(pack_l2_frame(burst), "G3", "NT7S-2", 100, rv=0).baseband_iq
    t0 = time.monotonic()
    eng._handle_rx_packet(RxBurstPacket(samples=bb, fs_hz=48000, timestamp=t0, is_baseband=True, carrier_hz=1500.0))

    # Tick 1: SACK waits out the 120 ms RX->TX turnaround guard before transmitting.
    eng._run_tick()
    assert len(tx_times) == 1
    assert (tx_times[0] - t0) >= 0.11, f"SACK fired too early: {tx_times[0] - t0:.3f}s"
    assert eng._sack_yield_until > time.monotonic(), "non-FIN DATA_BURST SACK must arm post-SACK yield"

    # Tick 2 (still inside post-SACK yield): outbound chat DATA must wait.
    eng._run_tick()
    assert len(tx_times) == 1, "outbound DATA collided during post-SACK yield window"

    # Advance past yield with an active busy hold -> DATA transmit must clear _busy_hold_started BEFORE transmit().
    with eng._lock:
        eng._sack_yield_until = time.monotonic() - 0.01
        eng._busy_hold_started = time.monotonic() - 0.2
        eng._busy_hold_items = ["DATA (link with NT7S-2)"]
    eng._run_tick()
    assert len(tx_times) == 2, "outbound DATA should transmit once yield expires"
    assert busy_cleared_before_tx[-1] is True, "_busy_hold_started must clear before DATA transmit()"
    print("[PASS] RX turnaround guard, post-SACK yield, and DATA busy-hold clear")


if __name__ == "__main__":
    test_req_bool_is_strict()
    test_set_ignore_busy_rejects_non_boolean_enabled()
    test_req_numeric_helpers_are_strict()
    test_api_rejects_non_numeric_fields_and_preserves_state()
    test_api_line_buffer_is_capped()
    test_winlink_ctrl_line_buffer_is_capped()
    test_ssid_peer_receives_harq_nack_on_crc_fail()
    test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear()
    print("[PASS] All M3 review hardening tests passed!")
