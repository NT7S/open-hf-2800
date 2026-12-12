#!/usr/bin/env python3
"""Unit & integration tests for scripts/capture_field_trial.py."""

from __future__ import annotations

import importlib.util
import json
import socket
import struct
import sys
import tempfile
import threading
import wave
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPT_PATH = REPO_ROOT / "scripts" / "capture_field_trial.py"


def _load_module():
    spec = importlib.util.spec_from_file_location("capture_field_trial", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _write_test_wav(path: Path, rate_hz: int = 12_000, n_frames: int = 12_000) -> None:
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(rate_hz)
        wf.writeframes(struct.pack("<" + "h" * n_frames, *([0] * n_frames)))


def test_swpc_feed_parsing_and_offline_fallback() -> None:
    mod = _load_module()
    f107 = [{"time_tag": "2026-12-10T18:00:00Z", "flux": "162.5"}]
    kp = [["time_tag", "Kp", "a_running"], ["2026-12-10 18:00:00", "3.67", "22"]]
    dst = [["time_tag", "dst"], ["2026-12-10 18:00:00", "-24"]]

    snap = mod.parse_swpc_feeds(f107, kp, dst, now_utc="2026-12-10T18:00:00Z")
    assert snap["sfi"] == 162.5
    assert snap["ssn"] > 100.0
    assert snap["kp"] == 3.67
    assert snap["dst_nt"] == -24.0
    assert snap["source"] == "noaa-swpc-live"

    offline = mod.parse_swpc_feeds(None, None, None, now_utc="2026-12-10T18:00:00Z")
    assert offline["sfi"] == 140.0
    assert offline["kp"] == 2.0
    assert offline["dst_nt"] is None
    assert offline["source"] == "default-offline"
    print("[PASS] test_swpc_feed_parsing_and_offline_fallback")


def test_qso_meta_toml_and_command_builders() -> None:
    mod = _load_module()
    toml_txt = mod.format_qso_meta_toml(
        grid_a="CN85ic",
        grid_b="CN87uq",
        freq_mhz=7.088,
        tx_power_a_w=50.0,
        tx_power_b_w=10.0,
        ant_gain_a_dbi=2.0,
        ant_gain_b_dbi=0.0,
        rx_noise_env="rural",
        utc_hour=18.5,
    )
    assert 'grid_a = "CN85ic"' in toml_txt
    assert 'grid_b = "CN87uq"' in toml_txt
    assert "freq_mhz = 7.088000" in toml_txt
    assert 'rx_noise_env = "rural"' in toml_txt

    assert mod.kiwisdr_browser_url("http://kiwi.example.org:8073/", 7.088) == "http://kiwi.example.org:8073/?f=7088.000usbz10"

    with mock.patch.object(mod.shutil, "which", return_value="/usr/bin/pw-record"):
        cmd = mod.build_record_command(
            source="pipewire",
            device="alsa_input.usb-IC7300",
            wav_path=Path("/tmp/rx.wav"),
            rate_hz=48_000,
            duration_sec=30.0,
            kiwi_host=None,
            kiwirecorder_bin=None,
            freq_mhz=14.105,
            narrow=False,
        )
        assert cmd == [
            "/usr/bin/pw-record",
            "--rate",
            "48000",
            "--channels",
            "1",
            "--format",
            "s16",
            "--target",
            "alsa_input.usb-IC7300",
            "/tmp/rx.wav",
        ]

    cmd_kiwi = mod.build_record_command(
        source="kiwisdr",
        device=None,
        wav_path=Path("/tmp/rx.wav"),
        rate_hz=12_000,
        duration_sec=45.0,
        kiwi_host="kiwi.example.org:8073",
        kiwirecorder_bin="/opt/kiwirecorder.py",
        freq_mhz=7.088,
        narrow=False,
    )
    assert cmd_kiwi[:9] == ["/opt/kiwirecorder.py", "-s", "kiwi.example.org", "-p", "8073", "-f", "7088.000", "-m", "usb"]
    assert "-L" in cmd_kiwi and "100" in cmd_kiwi and "-H" in cmd_kiwi and "2950" in cmd_kiwi
    assert "--ncomp" in cmd_kiwi and "--no_api" not in cmd_kiwi
    print("[PASS] test_qso_meta_toml_and_command_builders")


def test_import_workflow_and_tx_safety_gate() -> None:
    mod = _load_module()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        src_wav = tmp / "kiwi_capture.wav"
        _write_test_wav(src_wav, rate_hz=12_000, n_frames=24_000)

        # Safety gate: --sound-via-api without --confirm-tx MUST be refused (exit 2)
        rc_refused = mod.main([
            "--source", "import", "--wav", str(src_wav),
            "--sound-via-api", "127.0.0.1:7355", "--no-swpc",
            "--out-dir", str(tmp / "out"),
        ])
        assert rc_refused == 2

        # Clean import workflow writes rx_audio.wav, swpc_snapshot.json, qso_meta.toml, capture_manifest.json
        rc = mod.main([
            "--source", "import",
            "--wav", str(src_wav),
            "--out-dir", str(tmp / "out"),
            "--name", "solo_test",
            "--freq-mhz", "7.088",
            "--grid-a", "CN85ic",
            "--grid-b", "DN06",
            "--power-a", "50",
            "--no-swpc",
        ])
        assert rc == 0
        out_dir = tmp / "out" / "solo_test"
        assert (out_dir / "rx_audio.wav").is_file()
        assert (out_dir / "swpc_snapshot.json").is_file()
        assert (out_dir / "qso_meta.toml").is_file()
        manifest = json.loads((out_dir / "capture_manifest.json").read_text(encoding="utf-8"))
        assert manifest["wav"]["sample_rate_hz"] == 12_000
        assert manifest["wav"]["duration_sec"] == 2.0
        assert "ohf-scorecard sound" in manifest["next_commands"]["extract_channel"]
    print("[PASS] test_import_workflow_and_tx_safety_gate")


def test_mock_api_sounding_burst_trigger() -> None:
    mod = _load_module()
    received: list[dict] = []

    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(4)
    port = srv.getsockname()[1]

    def _serve():
        for _ in range(2):
            conn, _ = srv.accept()
            with conn:
                # Mirror ohf-modemd's initial welcome banner before the command reply
                conn.sendall(b'{"event":"welcome","version":"0.5.0"}\n')
                data = conn.recv(4096).decode("utf-8").strip()
                received.append(json.loads(data))
                conn.sendall(b'{"ok":true,"cmd":"DGRAM_TX","seq":42}\n')
        srv.close()

    t = threading.Thread(target=_serve, daemon=True)
    t.start()

    res = mod.trigger_sounding_bursts(
        api_addr=f"127.0.0.1:{port}",
        callsign="NT7S",
        gear="G3",
        count=2,
        interval_sec=0.0,
        lead_silence_sec=0.0,
    )
    t.join(timeout=3.0)
    assert len(res) == 2 and all(r["ok"] for r in res)
    assert len(received) == 2
    assert received[0]["cmd"] == "DGRAM_TX"
    assert received[0]["dst"] == "CQ"
    assert received[0]["gear"] == "G3"
    assert received[0]["ack_req"] is False

    # Early-exit guard: if recorder process is already dead, zero TX commands are sent
    aborted = mod.trigger_sounding_bursts(
        api_addr=f"127.0.0.1:{port}",
        callsign="NT7S",
        gear="G2",
        count=3,
        interval_sec=1.0,
        lead_silence_sec=0.1,
        is_alive=lambda: False,
    )
    assert aborted == []
    print("[PASS] test_mock_api_sounding_burst_trigger")


if __name__ == "__main__":
    test_swpc_feed_parsing_and_offline_fallback()
    test_qso_meta_toml_and_command_builders()
    test_import_workflow_and_tx_safety_gate()
    test_mock_api_sounding_burst_trigger()
    print("\nALL FIELD-TRIAL CAPTURE HELPER TESTS PASSED.")
