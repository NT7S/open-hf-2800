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
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.rig_io import SimHFChannelHub, SimRigBackend, parse_kenwood_fa_response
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
    print("\nALL GUI TELEMETRY & CAT REGRESSION TESTS PASSED!")
