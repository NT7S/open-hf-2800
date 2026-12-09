"""Regression tests for Override BUSY sync, live CAT frequency updates, and paced TX level telemetry."""

from __future__ import annotations

import json
import queue
import socket
import struct
import sys
import time
from pathlib import Path

import numpy as np

REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (REPO_ROOT / "sim", REPO_ROOT / "bench", REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import L2ApiClient, L2ApiServer
from open_hf_l2.cli import build_daemon_parser
from open_hf_l2.kiss_tnc import FEND, FESC, KissTncServer, kiss_decode_stream, kiss_encode
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import SimHFChannelHub, SimRigBackend, parse_kenwood_fa_response
from open_hf_l2.winlink_shim import WinlinkTncShim
from open_hf_l2.telemetry_stream import (
    FLAG_PTT,
    MSG_AUDIO_METER,
    MSG_FFT_ROW,
    OHFT_MAGIC,
    OHFT_VERSION,
    OhftTelemetryServer,
)


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("socket closed")
        buf.extend(chunk)
    return bytes(buf)


def _next_event(cli: L2ApiClient, timeout: float = 0.25) -> dict | None:
    try:
        return cli.events.get(timeout=timeout)
    except queue.Empty:
        return None


def test_override_busy_broadcasts_link_status() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", rig)
    srv = L2ApiServer(eng, host="127.0.0.1", port=0)
    srv.start()
    try:
        cli = L2ApiClient("127.0.0.1", srv.bound_port)
        try:
            # Drain initial LINK_STATUS snapshot
            ev0 = _next_event(cli, timeout=1.0)
            assert ev0 is not None and ev0["event"] == "LINK_STATUS"
            assert ev0["ignore_busy"] is False

            resp = cli.set_ignore_busy(True)
            assert resp["ok"] is True
            assert resp["ignore_busy"] is True

            # Daemon must broadcast updated LINK_STATUS immediately
            saw_true = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.2)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("ignore_busy") is True:
                    saw_true = True
                    break
            assert saw_true, "Expected LINK_STATUS broadcast with ignore_busy=True"

            resp2 = cli.set_ignore_busy(False)
            assert resp2["ok"] is True
            assert resp2["ignore_busy"] is False

            saw_false = False
            deadline = time.monotonic() + 2.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.2)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("ignore_busy") is False:
                    saw_false = True
                    break
            assert saw_false, "Expected LINK_STATUS broadcast with ignore_busy=False"
        finally:
            cli.close()
    finally:
        srv.stop()


def test_cat_frequency_change_pushes_link_status_while_idle() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    rig.simulated_cat_freq_hz = 14_115_000.0
    eng = OpenHFLinkEngine("NT7S", rig)
    srv = L2ApiServer(eng, host="127.0.0.1", port=0)
    srv.start()
    try:
        cli = L2ApiClient("127.0.0.1", srv.bound_port)
        try:
            ev0 = _next_event(cli, timeout=1.0)
            assert ev0 is not None and ev0["event"] == "LINK_STATUS"
            assert ev0["dial_freq_hz"] == 14_115_000.0

            # Tune radio VFO to 40m while modem is completely idle (no RX/TX frames)
            rig.simulated_cat_freq_hz = 7_088_000.0

            saw_40m = False
            deadline = time.monotonic() + 3.0
            while time.monotonic() < deadline:
                ev = _next_event(cli, timeout=0.25)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("dial_freq_hz") == 7_088_000.0:
                    saw_40m = True
                    break
            assert saw_40m, "Expected periodic LINK_STATUS update with new 40m CAT dial_freq_hz"
        finally:
            cli.close()
    finally:
        srv.stop()


def test_tx_audio_telemetry_is_paced_and_reports_rms_and_peak() -> None:
    tel = OhftTelemetryServer(host="127.0.0.1", port=0, fps=30)
    tel.start()
    try:
        sock = socket.create_connection(("127.0.0.1", tel.bound_port), timeout=2.0)
        sock.settimeout(1.5)
        try:
            # Give accept thread a moment to register subscriber
            time.sleep(0.05)

            # Push a 0.35 s 1500 Hz tone at amplitude 0.5 (~ -9 dBFS RMS, -6 dBFS peak)
            t = np.arange(int(0.35 * 48_000), dtype=np.float32) / 48_000.0
            tone = (0.5 * np.sin(2.0 * np.pi * 1500.0 * t)).astype(np.float32)
            t_push = time.monotonic()
            tel.push_audio(tone, is_tx=True)

            tx_fft_times: list[float] = []
            tx_rms_vals: list[float] = []
            tx_peak_vals: list[float] = []

            deadline = time.monotonic() + 1.0
            while time.monotonic() < deadline:
                try:
                    hdr = _recv_exact(sock, 16)
                except socket.timeout:
                    break
                magic, ver, mtype, _flags, _seq, plen = struct.unpack("<4sBBHII", hdr)
                assert magic == OHFT_MAGIC and ver == OHFT_VERSION
                payload = _recv_exact(sock, plen)
                now = time.monotonic() - t_push
                if mtype == MSG_FFT_ROW:
                    _ts, _fs, _nfft, _b0, _nb, st_flags, _pad, _rx_r, _rx_p, tx_r = struct.unpack_from(
                        "<QIHHHBBfff", payload, 0
                    )
                    if (st_flags & FLAG_PTT) and tx_r > -30.0:
                        tx_fft_times.append(now)
                        tx_rms_vals.append(tx_r)
                elif mtype == MSG_AUDIO_METER:
                    _ts, _rx_r, _rx_p, tx_r, tx_p, st_flags = struct.unpack("<QffffB3x", payload)
                    if (st_flags & FLAG_PTT) and tx_r > -30.0:
                        tx_peak_vals.append(tx_p)
                if len(tx_fft_times) >= 8 and len(tx_peak_vals) >= 8:
                    break

            assert len(tx_fft_times) >= 6, f"Expected multiple live TX FFT rows, got {len(tx_fft_times)}"
            assert len(tx_peak_vals) >= 6, f"Expected live TX AUDIO_METER peak frames, got {len(tx_peak_vals)}"
            span = tx_fft_times[-1] - tx_fft_times[0]
            assert span >= 0.12, f"TX telemetry burst was not paced in real time (span={span:.4f}s)"
            assert max(tx_rms_vals) > -12.0 and max(tx_rms_vals) < -5.0
            assert max(tx_peak_vals) > -8.0 and max(tx_peak_vals) < -4.0
        finally:
            sock.close()
    finally:
        tel.stop()


def test_wide_gear_datagram_clamps_carrier_to_1500_hz() -> None:
    hub = SimHFChannelHub()
    rig = hub.register("NT7S")
    eng = OpenHFLinkEngine("NT7S", rig)
    # Wide gear G2 with an off-center narrow slot must clamp to 1500 Hz (#16)
    eng.send_datagram("CQ", b"CQ CQ NT7S", gear_id="G2", carrier_hz=600.0)
    assert len(eng._pending_dgrams_tx) == 1
    assert eng._pending_dgrams_tx[0].carrier_hz == 1500.0

    # Narrow gear N2 preserves its 600 Hz narrow slot
    eng.send_datagram("CQ", b"CQ CQ NT7S", gear_id="N2", carrier_hz=600.0)
    assert len(eng._pending_dgrams_tx) == 2
    assert eng._pending_dgrams_tx[1].carrier_hz == 600.0


def test_kenwood_cat_fa_parser_and_cli_flags() -> None:
    assert parse_kenwood_fa_response("FA00014115000;") == 14_115_000.0
    assert parse_kenwood_fa_response("IF00014115000;FA00007088000;") == 7_088_000.0
    assert parse_kenwood_fa_response("FA00000000000;") is None
    assert parse_kenwood_fa_response("?;") is None

    args = build_daemon_parser().parse_args(
        [
            "--ptt",
            "kenwood",
            "--kenwood-port",
            "COM5",
            "--kenwood-baud",
            "38400",
            "--kenwood-ptt-mode",
            "rts",
            "--kenwood-ptt-port",
            "COM6",
        ]
    )
    assert args.ptt == "kenwood"
    assert args.kenwood_port == "COM5"
    assert args.kenwood_baud == 38400
    assert args.kenwood_ptt_mode == "rts"
    assert args.kenwood_ptt_port == "COM6"

    args2 = build_daemon_parser().parse_args(["--list-audio-json", "--list-serial-json", "--kiss-port", "8100"])
    assert args2.list_audio_json is True
    assert args2.list_serial_json is True
    assert args2.kiss_port == 8100


def test_tnc_mycall_alias_pending_and_ping_pong() -> None:
    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("N0CALL")
    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G2", ack_timeout_sec=1.0)
    eng_b = OpenHFLinkEngine("N0CALL", rig_b, initial_gear="G2", ack_timeout_sec=1.0)
    tnc_a = WinlinkTncShim(eng_a, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_b = WinlinkTncShim(eng_b, host="127.0.0.1", ctrl_port=0, data_port=0)
    tnc_a.start()
    tnc_b.start()
    eng_a.start()
    eng_b.start()
    try:
        sock_a = socket.create_connection(("127.0.0.1", tnc_a.bound_ctrl_port), timeout=2.0)
        sock_b = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=2.0)
        sock_a.settimeout(2.0)
        sock_b.settimeout(2.0)
        try:
            def _cmd(s: socket.socket, line: str) -> str:
                s.sendall((line + "\r").encode("ascii"))
                buf = bytearray()
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline:
                    ch = s.recv(512)
                    if not ch:
                        break
                    buf.extend(ch)
                    if b"\r" in buf:
                        break
                return buf.decode("ascii", errors="ignore")

            # Station B dynamically sets primary + alias callsign via MYCALL (#22)
            assert "OK" in _cmd(sock_b, "MYCALL K5CG K5CG-10")
            assert eng_b.local_addr.format() == "K5CG"
            assert "REGISTERED K5CG" in _cmd(sock_b, "REGISTERED")
            assert "BITRATE " in _cmd(sock_a, "BITRATE")

            # Station A sends PING to K5CG-10 alias -> receives PONG over RF
            assert "OK" in _cmd(sock_a, "PING NT7S K5CG-10")
            pong_buf = ""
            deadline = time.monotonic() + 5.0
            sock_a.settimeout(0.25)
            while time.monotonic() < deadline and "PONG " not in pong_buf:
                try:
                    pong_buf += sock_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    continue
            assert "PONG " in pong_buf, f"Expected PONG reply, got {pong_buf!r}"

            # Station A connects to Station B's alias K5CG-10 -> PENDING then CONNECTED NT7S K5CG-10
            sock_a.sendall(b"CONNECT NT7S K5CG-10\r")
            ev_a = ""
            ev_b = ""
            sock_b.settimeout(0.25)
            deadline = time.monotonic() + 6.0
            while time.monotonic() < deadline and ("CONNECTED NT7S K5CG-10" not in ev_a or "CONNECTED NT7S K5CG-10" not in ev_b):
                try:
                    ev_a += sock_a.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
                try:
                    ev_b += sock_b.recv(512).decode("ascii", errors="ignore")
                except socket.timeout:
                    pass
            assert "PENDING" in ev_a, f"Expected PENDING on caller, got {ev_a!r}"
            assert "CONNECTED NT7S K5CG-10" in ev_a, f"Caller did not see CONNECTED to alias: {ev_a!r}"
            assert "CONNECTED NT7S K5CG-10" in ev_b, f"Callee did not see CONNECTED to alias: {ev_b!r}"
        finally:
            sock_a.close()
            sock_b.close()
    finally:
        eng_a.stop()
        eng_b.stop()
        tnc_a.stop()
        tnc_b.stop()


def test_kiss_framing_and_over_the_air_roundtrip() -> None:
    # Pure framing + escaping edge cases (embedded FEND 0xC0 and FESC 0xDB, split chunks)
    raw = bytes([0x82, 0xA0, FEND, 0x01, FESC, 0x02, FEND, FESC])
    enc = kiss_encode(raw)
    buf = bytearray(enc[:5])
    assert kiss_decode_stream(buf) == []
    buf.extend(enc[5:])
    decoded = kiss_decode_stream(buf)
    assert len(decoded) == 1
    assert decoded[0] == (0, 0, raw)

    # Full 2-station KISS-over-TCP -> RF DGRAM (StreamID.KISS) -> KISS-over-TCP roundtrip (#23)
    hub = SimHFChannelHub()
    rig_a = hub.register("NT7S")
    rig_b = hub.register("K5CG")
    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G2", monitor_dgrams=True)
    eng_b = OpenHFLinkEngine("K5CG", rig_b, initial_gear="G2", monitor_dgrams=True)
    kiss_a = KissTncServer(eng_a, host="127.0.0.1", port=0)
    kiss_b = KissTncServer(eng_b, host="127.0.0.1", port=0)
    kiss_a.start()
    kiss_b.start()
    eng_a.start()
    eng_b.start()
    try:
        sock_a = socket.create_connection(("127.0.0.1", kiss_a.bound_port), timeout=2.0)
        sock_b = socket.create_connection(("127.0.0.1", kiss_b.bound_port), timeout=2.0)
        sock_b.settimeout(0.25)
        try:
            time.sleep(0.05)
            ax25_payload = b"\x82\xa0\xa4\xa6@@`\x9c\xa8n\xa6@@\x61\x03\xf0!4507.00N/12312.00W-open-hf-2800 KISS" + bytes([FEND, FESC])
            sock_a.sendall(kiss_encode(ax25_payload))

            rx_buf = bytearray()
            got = []
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline and not got:
                try:
                    chunk = sock_b.recv(4096)
                    if chunk:
                        rx_buf.extend(chunk)
                        got.extend(kiss_decode_stream(rx_buf))
                except socket.timeout:
                    continue
            assert len(got) == 1, f"Expected 1 KISS frame on receiver, got {got!r}"
            assert got[0][2] == ax25_payload
        finally:
            sock_a.close()
            sock_b.close()
    finally:
        eng_a.stop()
        eng_b.stop()
        kiss_a.stop()
        kiss_b.stop()


if __name__ == "__main__":
    test_override_busy_broadcasts_link_status()
    print("[PASS] Override BUSY broadcasts LINK_STATUS")
    test_cat_frequency_change_pushes_link_status_while_idle()
    print("[PASS] CAT frequency changes push LINK_STATUS while idle")
    test_tx_audio_telemetry_is_paced_and_reports_rms_and_peak()
    print("[PASS] TX audio telemetry is paced in real time and reports RMS + peak")
    test_wide_gear_datagram_clamps_carrier_to_1500_hz()
    print("[PASS] Wide gears clamp carrier_hz to 1500 Hz while narrow gears keep slots (#16)")
    test_kenwood_cat_fa_parser_and_cli_flags()
    print("[PASS] Kenwood/Flex CAT FA; parser and split-PTT CLI flags (#17)")
    test_tnc_mycall_alias_pending_and_ping_pong()
    print("[PASS] TCP 8300 TNC MYCALL alias, PENDING, CONNECTED, and PING/PONG (#22)")
    test_kiss_framing_and_over_the_air_roundtrip()
    print("[PASS] KISS-over-TCP framing & 2-station over-the-air roundtrip (#23)")
    print("\nALL GUI TELEMETRY & CAT REGRESSION TESTS PASSED!")
