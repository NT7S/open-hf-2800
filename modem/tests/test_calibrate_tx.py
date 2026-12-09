"""Tests for Issue #29: live / momentary TX calibration and live Digital TX Gain."""

from __future__ import annotations

import math
from pathlib import Path
import queue
import sys
import threading
import time
from typing import Any
from unittest.mock import patch
import numpy as np

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "sim", _ROOT / "bench", _ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.api_server import L2ApiClient, L2ApiServer  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine, build_calibration_waveform  # noqa: E402
from open_hf_l2.rig_io import (  # noqa: E402
    AUDIO_FS_HZ,
    BasePttDriver,
    PipeWireCivBackend,
    PttWatchdog,
    SimHFChannelHub,
    SimRigBackend,
    SoundDeviceBackend,
)


class _RecordingPtt(BasePttDriver):
    def __init__(self) -> None:
        self.events: list[bool] = []
        self.keyed = False

    def set_ptt(self, on: bool) -> bool:
        self.keyed = bool(on)
        self.events.append(self.keyed)
        return True


def test_build_calibration_waveform_tone_and_g4_seamless() -> None:
    tone, gear = build_calibration_waveform("tone", callsign="NT7S", narrow_only=False)
    assert gear == "G4"
    assert tone.dtype == np.float32
    assert len(tone) == int(AUDIO_FS_HZ)
    # Seamless wrap: sample[-1] -> sample[0] step matches sample[0] -> sample[1] step.
    step0 = float(tone[1] - tone[0])
    step_wrap = float(tone[0] - tone[-1])
    assert abs(step_wrap - step0) < 1e-4
    assert 0.45 <= float(np.max(np.abs(tone))) <= 0.55

    g4, gear_g4 = build_calibration_waveform("burst_g4", callsign="NT7S", narrow_only=False)
    assert gear_g4 == "G4"
    assert g4.dtype == np.float32
    assert len(g4) > int(0.4 * AUDIO_FS_HZ)
    assert float(np.max(np.abs(g4))) > 0.1

    n1, gear_n1 = build_calibration_waveform("burst_g4", callsign="NT7S", narrow_only=True)
    assert gear_n1 == "N1"
    assert len(n1) > int(0.4 * AUDIO_FS_HZ)
    print("[PASS] Seamless calibration waveform generation (1500 Hz tone, G4, N1)")


def test_sounddevice_transmit_continuous_live_gain_and_abort() -> None:
    """Live tx_gain changes scale OutputStream blocks smoothly without dropping PTT; abort stops promptly."""

    class _FakeCallbackStop(Exception):
        pass

    rendered_blocks: list[np.ndarray] = []

    class _FakeOutStream:
        def __init__(self, *, blocksize: int, callback: Any, finished_callback: Any = None, **_kw: Any) -> None:
            self.blocksize = blocksize
            self.callback = callback
            self.finished_callback = finished_callback
            self._stop = threading.Event()
            self._thread: threading.Thread | None = None

        def start(self) -> None:
            def _run() -> None:
                try:
                    while not self._stop.is_set():
                        buf = np.zeros((self.blocksize, 1), dtype=np.float32)
                        try:
                            self.callback(buf, self.blocksize, None, None)
                        except _FakeCallbackStop:
                            break
                        rendered_blocks.append(buf[:, 0].copy())
                        time.sleep(0.01)
                finally:
                    if self.finished_callback is not None:
                        self.finished_callback()

            self._thread = threading.Thread(target=_run, daemon=True)
            self._thread.start()

        def abort(self) -> None:
            self._stop.set()

        def close(self) -> None:
            self._stop.set()
            if self._thread is not None:
                self._thread.join(timeout=1.0)

    class _FakeSD:
        CallbackStop = _FakeCallbackStop
        OutputStream = _FakeOutStream

        def stop(self) -> None:
            pass

    be = SoundDeviceBackend.__new__(SoundDeviceBackend)
    be._sd = _FakeSD()
    be.input_device = None
    be.output_device = None
    raw_ptt = _RecordingPtt()
    be.ptt = PttWatchdog(raw_ptt, max_tx_sec=10.0)
    be.ptt_lead_ms = 0.0
    be.ptt_tail_ms = 0.0
    be.tx_gain = 0.20
    be._out_stream = None
    be._tx_active = threading.Event()
    be._tx_abort = threading.Event()
    be._tx_lock = threading.Lock()
    be._closed = False
    be._raw_rx_q = queue.Queue()
    be._detector = type("_Det", (), {"reset": lambda self: None})()
    be.on_audio_tap = None

    tone, _ = build_calibration_waveform("tone", callsign="NT7S", narrow_only=False)
    out_res: dict[str, Any] = {}

    def _run_tx() -> None:
        out_res.update(be.transmit_continuous(tone, max_sec=5.0))

    th = threading.Thread(target=_run_tx, daemon=True)
    th.start()
    try:
        # Wait for several blocks at initial low gain (0.20), then raise live gain to 0.80 without dropping PTT.
        deadline = time.monotonic() + 2.0
        while len(rendered_blocks) < 6 and time.monotonic() < deadline:
            time.sleep(0.01)
        assert len(rendered_blocks) >= 6
        low_peak = max(float(np.max(np.abs(b))) for b in rendered_blocks[2:6])

        assert math.isclose(be.set_tx_gain(0.80), 0.80, abs_tol=1e-6)
        mark = len(rendered_blocks)
        deadline = time.monotonic() + 2.0
        while len(rendered_blocks) < mark + 5 and time.monotonic() < deadline:
            time.sleep(0.01)
        high_peak = max(float(np.max(np.abs(b))) for b in rendered_blocks[mark + 1 :])

        # Gain change applied smoothly in-stream (~4x jump) with only ONE key-up so far.
        assert high_peak > low_peak * 2.5
        assert raw_ptt.events == [True]

        be.abort_tx()
        th.join(timeout=2.0)
        assert not th.is_alive()
        assert out_res["keyed"] is True
        assert out_res["aborted"] is True
        assert raw_ptt.keyed is False
        assert raw_ptt.events[-1] is False
    finally:
        be.ptt.close()
    print("[PASS] SoundDeviceBackend continuous TX live gain ramp & instant abort")


def test_api_calibrate_tx_live_gain_id_timer_and_disconnect_safety() -> None:
    hub = SimHFChannelHub()
    be = SimRigBackend(hub, "NT7S")
    be.simulated_cat_freq_hz = 14_115_000.0
    eng = OpenHFLinkEngine("NT7S", be, initial_gear="G4", min_gear="G0", max_gear="G4")
    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    eng.start()
    cli = L2ApiClient("127.0.0.1", api.bound_port)
    try:
        # SET_TX_GAIN clamps and ignores non-finite values.
        r_gain = cli.send_cmd({"cmd": "SET_TX_GAIN", "gain": 0.42})
        assert r_gain["ok"] is True and math.isclose(r_gain["gain"], 0.42, abs_tol=1e-3)
        assert math.isclose(be.set_tx_gain(float("nan")), 0.42, abs_tol=1e-6)
        assert math.isclose(be.set_tx_gain(5.0), 1.0, abs_tol=1e-6)
        assert math.isclose(be.set_tx_gain(0.01), 0.05, abs_tol=1e-6)

        # Start continuous tone calibration with explicit initial gain.
        r_start = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "tone", "duration_sec": 10.0, "gain": 0.35})
        assert r_start["ok"] is True
        assert r_start["mode"] == "tone"
        assert math.isclose(r_start["tx_gain"], 0.35, abs_tol=1e-3)

        deadline = time.monotonic() + 2.0
        while not eng.is_calibrating_tx() and time.monotonic() < deadline:
            time.sleep(0.01)
        assert eng.is_calibrating_tx() is True
        assert be.is_tx_active() is True

        # Second concurrent CALIBRATE_TX must be rejected.
        r_dup = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "burst_g4"})
        assert r_dup["ok"] is False

        # Live gain update while transmitting succeeds.
        r_live = cli.send_cmd({"cmd": "SET_TX_GAIN", "gain": 0.75})
        assert r_live["ok"] is True and math.isclose(be.tx_gain, 0.75, abs_tol=1e-6)

        # Stopping via API drops calibration promptly and arms § 97.119 ID timer.
        r_stop = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "stop"})
        assert r_stop["ok"] is True
        deadline = time.monotonic() + 2.0
        while eng.is_calibrating_tx() and time.monotonic() < deadline:
            time.sleep(0.01)
        assert eng.is_calibrating_tx() is False
        assert eng.id_tracker.tx_since_last_id is True

        # Unattended and TX Hold refusals.
        eng.unattended = True
        r_unatt = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "tone"})
        assert r_unatt["ok"] is False and "unattended" in r_unatt["error"].lower()
        eng.unattended = False
        assert cli.send_cmd({"cmd": "SET_TX_HOLD", "enabled": True})["ok"] is True
        r_hold = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "burst_g4"})
        assert r_hold["ok"] is False and "TX Hold" in r_hold["error"]
        assert cli.send_cmd({"cmd": "SET_TX_HOLD", "enabled": False})["ok"] is True

        # Dead-man switch: if the API client disconnects mid-calibration, daemon immediately aborts TX.
        r_start2 = cli.send_cmd({"cmd": "CALIBRATE_TX", "mode": "tone", "duration_sec": 10.0, "gain": 0.30})
        assert r_start2["ok"] is True
        deadline = time.monotonic() + 2.0
        while not eng.is_calibrating_tx() and time.monotonic() < deadline:
            time.sleep(0.01)
        assert eng.is_calibrating_tx() is True

        cli.close()
        deadline = time.monotonic() + 2.0
        while (eng.is_calibrating_tx() or be.is_tx_active()) and time.monotonic() < deadline:
            time.sleep(0.02)
        assert eng.is_calibrating_tx() is False
        assert be.is_tx_active() is False
    finally:
        cli.close()
        eng.stop()
        api.stop()
    print("[PASS] API CALIBRATE_TX, SET_TX_GAIN, § 97.119 ID arming & client-disconnect dead-man switch")


def test_pipewire_transmit_continuous_streams_and_aborts() -> None:
    written = bytearray()

    class _FakeStdin:
        def __init__(self) -> None:
            self.closed = False

        def write(self, data: bytes) -> int:
            written.extend(data)
            return len(data)

        def flush(self) -> None:
            pass

        def close(self) -> None:
            self.closed = True

    class _FakeProc:
        def __init__(self) -> None:
            self.stdin = _FakeStdin()
            self.killed = False

        def poll(self) -> int | None:
            return -9 if self.killed else None

        def kill(self) -> None:
            self.killed = True

        def wait(self, timeout: float | None = None) -> int:
            return -9 if self.killed else 0

    spawned: list[_FakeProc] = []

    def _fake_popen(*_a: Any, **_kw: Any) -> _FakeProc:
        p = _FakeProc()
        spawned.append(p)
        return p

    be = PipeWireCivBackend.__new__(PipeWireCivBackend)
    be.sink_name = "test-sink"
    be.source_name = "test-src"
    be._play_proc = None
    be._tx_abort = threading.Event()
    be._tx_active = threading.Event()
    be._tx_lock = threading.Lock()
    be._closed = False
    raw_ptt = _RecordingPtt()
    be.ptt = PttWatchdog(raw_ptt, max_tx_sec=10.0)
    be.ptt_lead_ms = 0.0
    be.ptt_tail_ms = 0.0
    be.tx_gain = 0.50
    be._detector = type("_Det", (), {"reset": lambda self: None})()
    be.on_audio_tap = None

    tone, _ = build_calibration_waveform("tone", callsign="NT7S", narrow_only=False)
    res: dict[str, Any] = {}
    with patch("open_hf_l2.rig_io.subprocess.Popen", side_effect=_fake_popen):
        th = threading.Thread(target=lambda: res.update(be.transmit_continuous(tone, max_sec=5.0)), daemon=True)
        th.start()
        try:
            deadline = time.monotonic() + 2.0
            while (not spawned or len(written) < 8192) and time.monotonic() < deadline:
                time.sleep(0.01)
            assert spawned and len(written) >= 8192
            be.abort_tx()
            th.join(timeout=2.0)
            assert not th.is_alive()
            assert res["keyed"] is True and res["aborted"] is True
            assert raw_ptt.keyed is False
        finally:
            be.ptt.close()
    print("[PASS] PipeWireCivBackend continuous TX raw stream & instant abort")


if __name__ == "__main__":
    test_build_calibration_waveform_tone_and_g4_seamless()
    test_sounddevice_transmit_continuous_live_gain_and_abort()
    test_api_calibrate_tx_live_gain_id_timer_and_disconnect_safety()
    test_pipewire_transmit_continuous_streams_and_aborts()
    print("\nALL CALIBRATE_TX & LIVE TX GAIN TESTS PASSED!")
