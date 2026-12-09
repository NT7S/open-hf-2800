"""Held transmissions must expire, be cancelable, clear on stop, and respect operator TX Hold."""

from __future__ import annotations

import sys
import time
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "bench", _ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.frames import StreamID  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub  # noqa: E402


class _Logger:
    def __init__(self) -> None:
        self.events: list[tuple[str, dict]] = []

    def log_event(self, kind: str, **fields) -> None:
        self.events.append((kind, fields))


def _engine(**kw):
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=4)
    eng = OpenHFLinkEngine("N0CALL", hub.register("N0CALL"), initial_gear="G4", **kw)
    log = _Logger()
    eng.logger = log
    return eng, log


def _queue(eng, text=b"hello"):
    return eng.send_datagram("CQ", text, stream_id=int(StreamID.CHAT))


def _states(log, seq):
    return [f["state"] for k, f in log.events if k == "tx_item" and f["seq"] == seq]


def test_busy_held_item_expires_after_timeout() -> None:
    eng, log = _engine(busy_hold_timeout_sec=30.0)
    seq = _queue(eng)
    eng._service_tx_queue(100.0, busy_held=True)
    assert eng.tx_queue_status()["tx_pending"][0]["state"] == "waiting"
    eng._service_tx_queue(129.0, busy_held=True)
    assert len(eng._pending_dgrams_tx) == 1
    eng._service_tx_queue(130.5, busy_held=False)  # BUSY cleared after the timeout: must not be sent
    assert eng._pending_dgrams_tx == []
    assert "expired" in _states(log, seq)


def test_zero_timeout_is_opt_in_never_expires() -> None:
    eng, _ = _engine(busy_hold_timeout_sec=0.0)
    _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng._service_tx_queue(10_000.0, busy_held=True)
    assert len(eng._pending_dgrams_tx) == 1


def test_cancel_one_and_cancel_all() -> None:
    eng, log = _engine()
    a = _queue(eng, b"a")
    b = _queue(eng, b"b")
    assert eng.cancel_pending_tx(a) == 1
    assert [d.frame.seq for d in eng._pending_dgrams_tx] == [b]
    assert eng.cancel_pending_tx(None) == 1
    assert eng._pending_dgrams_tx == []
    assert _states(log, a)[-1] == "canceled" and _states(log, b)[-1] == "canceled"


def test_stop_clears_queue() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng.stop()
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"


def test_override_off_and_frequency_change_drop_held_items() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng.ignore_busy = True
    eng._service_tx_queue(10.0, busy_held=True)
    eng.ignore_busy = False  # operator turned the override off
    eng._service_tx_queue(11.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"

    eng, log = _engine()
    seq = _queue(eng)
    eng.backend._manual_freq_hz = 7_074_000.0
    eng._service_tx_queue(10.0, busy_held=True)
    eng.backend._manual_freq_hz = 7_088_000.0  # QSY
    eng._service_tx_queue(11.0, busy_held=True)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "canceled"


def test_tx_hold_keeps_items_pending_until_expiry() -> None:
    eng, log = _engine(busy_hold_timeout_sec=30.0)
    seq = _queue(eng)
    assert eng.set_tx_hold(True) is True
    eng._service_tx_queue(0.0, busy_held=False)
    st = eng.tx_queue_status()
    assert st["tx_hold"] is True and st["tx_pending"][0]["reason"] == "TX Hold"
    eng._service_tx_queue(31.0, busy_held=False)
    assert eng._pending_dgrams_tx == []
    assert _states(log, seq)[-1] == "expired"
    assert ("tx_hold", {"enabled": True}) in log.events


def test_tx_hold_aborts_burst_in_progress_and_drops_ptt() -> None:
    eng, log = _engine()
    calls: list[str] = []
    eng.backend.abort_tx = lambda: calls.append("abort")
    eng.backend.is_tx_active = lambda: True
    eng.set_tx_hold(True)
    assert calls == ["abort"]
    eng.set_tx_hold(False)
    assert calls == ["abort"]
    assert [f["enabled"] for k, f in log.events if k == "tx_hold"] == [True, False]


def test_tx_hold_gates_scheduler_before_control_drain() -> None:
    import inspect

    src = inspect.getsource(OpenHFLinkEngine._run_tick)
    assert src.index("if self.tx_hold:") < src.index("3. Drain immediate control frames")


def test_sounddevice_backend_abort_stops_playback_and_unkeys_immediately() -> None:
    import queue as _q
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    events: list[tuple[str, float]] = []
    clock = time.monotonic

    class SD:
        def __init__(self):
            self.stopped = threading.Event()

        def play(self, *_a, **_k):
            events.append(("play", clock()))
            # Block like a long burst until sd.stop() is called.
            self.stopped.wait(5.0)
            events.append(("play_end", clock()))

        def stop(self):
            events.append(("sd.stop", clock()))
            self.stopped.set()

    class PTT:
        def set_ptt(self, on):
            events.append(("ptt_on" if on else "ptt_off", clock()))
            return True

    class Det:
        def reset(self):
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 500.0
    b._raw_rx_q = _q.Queue()
    iq = np.zeros(4800, dtype=np.complex64)
    th = threading.Thread(target=b.transmit, args=(iq, np.zeros(4800, dtype=np.float32)))
    th.start()
    time.sleep(0.2)
    t_abort = clock()
    b.abort_tx()
    th.join(3.0)
    names = [e for e, _ in events]
    assert names.index("ptt_on") < names.index("play") < names.index("sd.stop") < names.index("ptt_off")
    t_off = [t for e, t in events if e == "ptt_off"][0]
    # PTT drops right after the abort, not after the 500 ms tail delay.
    assert t_off - t_abort < 0.3, t_off - t_abort


def test_restart_starts_with_empty_queue_and_hold_off() -> None:
    eng, _ = _engine()
    _queue(eng)
    eng.set_tx_hold(True)
    eng.stop()
    fresh, _ = _engine()
    st = fresh.tx_queue_status()
    assert st["tx_pending"] == [] and st["tx_hold"] is False


def test_per_item_states_logged_in_order() -> None:
    eng, log = _engine()
    seq = _queue(eng)
    eng._service_tx_queue(0.0, busy_held=True)
    eng.cancel_pending_tx(seq)
    assert _states(log, seq) == ["queued", "waiting", "canceled"]


def test_sounddevice_ptt_exception_always_clears_tx_active() -> None:
    import queue as _q
    import threading

    import numpy as np
    import pytest

    from open_hf_l2 import rig_io

    class DeadRigctldPtt:
        def set_ptt(self, _on: bool) -> bool:
            raise ConnectionRefusedError("rigctld offline")

    resets = 0

    class Det:
        def reset(self) -> None:
            nonlocal resets
            resets += 1

    class SD:
        def play(self, *_a, **_k) -> None:
            raise AssertionError("must not play audio when PTT key-up raised")

        def stop(self) -> None:
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = DeadRigctldPtt()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 0.0
    b.ptt_tail_ms = 0.0
    b._raw_rx_q = _q.Queue()
    b._raw_rx_q.put(np.zeros(16))

    with pytest.raises(ConnectionRefusedError):
        b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert not b.is_tx_active(), "_tx_active stayed stuck True after PTT error"
    assert b._raw_rx_q.empty()
    assert resets >= 2

    with pytest.raises(ConnectionRefusedError):
        b.test_ptt(200)
    assert not b.is_tx_active(), "_tx_active stayed stuck True after test_ptt error"


def test_sounddevice_inhibit_and_pre_ptt_abort_never_pulse_ptt() -> None:
    import queue as _q
    import threading

    import numpy as np

    from open_hf_l2 import rig_io

    ptt_calls: list[bool] = []

    class PTT:
        def set_ptt(self, on: bool) -> bool:
            ptt_calls.append(bool(on))
            return True

    class Det:
        def reset(self) -> None:
            pass

    class SD:
        def play(self, *_a, **_k) -> None:
            raise AssertionError("must not play when inhibited/aborted")

        def stop(self) -> None:
            pass

    b = rig_io.SoundDeviceBackend.__new__(rig_io.SoundDeviceBackend)
    b._sd = SD()
    b.ptt = PTT()
    b._tx_abort = threading.Event()
    b._tx_active = threading.Event()
    b._detector = Det()
    b.on_audio_tap = None
    b.tx_gain = 1.0
    b.output_device = None
    b.ptt_lead_ms = 500.0
    b.ptt_tail_ms = 500.0
    b._raw_rx_q = _q.Queue()

    # Case 1: TX Hold inhibit engaged before transmit() starts (even before _tx_abort.clear()).
    b.set_tx_inhibit(True)
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert ptt_calls == []
    assert b.was_tx_aborted() is True
    assert b.test_ptt(200) is False
    assert ptt_calls == []

    # Case 2: abort_tx() races between _tx_active.set() and set_ptt(True) (during audio prep).
    b.set_tx_inhibit(False)
    b.on_audio_tap = lambda _samples, is_tx: b.abort_tx() if is_tx else None
    b.transmit(np.zeros(480, dtype=np.complex64), np.zeros(480, dtype=np.float32))
    assert True not in ptt_calls, f"PTT keyed after abort_tx: {ptt_calls}"
    assert b.was_tx_aborted() is True
    assert not b.is_tx_active()


def test_ptt_watchdog_and_rigctld_unkey_on_close_and_retry_unkey() -> None:
    import socket
    import threading

    from open_hf_l2.rig_io import BasePttDriver, PttWatchdog, RigctldPtt

    # 1. PttWatchdog.close() forces PTT OFF if currently keyed, no-op if idle.
    log: list[bool] = []

    class RecPtt(BasePttDriver):
        def set_ptt(self, on: bool) -> bool:
            log.append(bool(on))
            return True

    wd_idle = PttWatchdog(RecPtt(), max_tx_sec=10.0)
    wd_idle.close()
    assert log == []

    wd_keyed = PttWatchdog(RecPtt(), max_tx_sec=10.0)
    wd_keyed.set_ptt(True)
    wd_keyed.close()
    assert log == [True, False]

    # 2. RigctldPtt retries T 0 on transient error and sends T 0 on close() if still keyed.
    cmds: list[bytes] = []
    fail_first_off = True
    srv = socket.socket()
    srv.bind(("127.0.0.1", 0))
    srv.listen(8)
    port = srv.getsockname()[1]
    stop_srv = threading.Event()

    def run_srv() -> None:
        nonlocal fail_first_off
        srv.settimeout(0.1)
        while not stop_srv.is_set():
            try:
                c, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            with c:
                data = c.recv(64)
                cmds.append(data)
                if data.startswith(b"T 0") and fail_first_off:
                    fail_first_off = False
                    c.sendall(b"RPRT -5\n")
                else:
                    c.sendall(b"RPRT 0\n")

    th = threading.Thread(target=run_srv, daemon=True)
    th.start()
    try:
        ptt = RigctldPtt("127.0.0.1", port, timeout=0.5)
        assert ptt.set_ptt(True) is True
        assert ptt.set_ptt(False) is True  # first T 0 returns RPRT -5, retry returns RPRT 0
        assert cmds.count(b"T 0\n") == 2

        cmds.clear()
        assert ptt.set_ptt(True) is True
        ptt.close()  # still keyed -> close() must send T 0
        assert b"T 0\n" in cmds
    finally:
        stop_srv.set()
        srv.close()
        th.join(1.0)

