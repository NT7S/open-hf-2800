"""CAT setup helpers: live dial polling, Dummy-rig detection, managed rigctld, stable audio IDs.

No radio is involved. The rigctld tests talk to a tiny in-process fake, and the
managed-rigctld test (skipped when Hamlib is not installed) runs Hamlib's own
Dummy rig on a loopback port.
"""

from __future__ import annotations

from pathlib import Path
import shutil
import socket
import sys
import threading
import time

import pytest

ROOT = Path(__file__).resolve().parents[2]
for p in (ROOT / "sim", ROOT / "bench", ROOT / "modem"):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

from open_hf_l2.cli import stable_audio_ids  # noqa: E402
from open_hf_l2.rig_io import (  # noqa: E402
    HAMLIB_DUMMY_MODELS,
    BasePttDriver,
    CatPoller,
    RigctldPtt,
    parse_rigctld_caps,
)
from open_hf_l2.rigctld_manager import ManagedRigctld, build_rigctld_args, port_is_listening  # noqa: E402


class FakeRigctld:
    """Minimal rigctld: extended `+f`, `+\\dump_caps`, `+F`, plain `T`."""

    def __init__(self, model: int = 2036, freq: int = 7_074_000) -> None:
        self.model = model
        self.freq = freq
        self.connections = 0
        self._srv = socket.socket()
        self._srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._srv.bind(("127.0.0.1", 0))
        self._srv.listen(8)
        self.port = self._srv.getsockname()[1]
        self._conns: list[socket.socket] = []
        self._alive = True
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while self._alive:
            try:
                c, _ = self._srv.accept()
            except OSError:
                return
            self.connections += 1
            self._conns.append(c)
            threading.Thread(target=self._serve, args=(c,), daemon=True).start()

    def _serve(self, c: socket.socket) -> None:
        f = c.makefile("rwb")
        try:
            for raw in f:
                cmd = raw.decode().strip()
                if cmd == "+f":
                    out = f"get_freq:\nFrequency: {self.freq}\nRPRT 0\n"
                elif cmd == "+\\dump_caps":
                    name = "Dummy" if self.model == 1 else "6xxx"
                    mfg = "Hamlib" if self.model == 1 else "FlexRadio"
                    out = f"dump_caps:\nCaps dump for model: {self.model}\nModel name:\t{name}\nMfg name:\t{mfg}\nRPRT 0\n"
                elif cmd.startswith("T "):
                    out = "RPRT 0\n"
                else:
                    out = "RPRT -1\n"
                f.write(out.encode())
                f.flush()
        except OSError:
            pass

    def close(self) -> None:
        self._alive = False
        try:
            self._srv.shutdown(socket.SHUT_RDWR)  # wakes accept() so no new client gets in
        except OSError:
            pass
        self._srv.close()
        for c in self._conns:
            try:
                c.shutdown(socket.SHUT_RDWR)
                c.close()
            except OSError:
                pass


def test_rigctld_poll_reuses_one_connection_and_follows_qsy() -> None:
    rig = FakeRigctld(freq=7_074_000)
    try:
        ptt = RigctldPtt("127.0.0.1", rig.port, timeout=1.0)
        assert ptt.get_dial_freq_hz() == 7_074_000
        rig.freq = 7_088_000
        assert ptt.get_dial_freq_hz() == 7_088_000
        assert rig.connections == 1
        assert ptt.rig_info() == (2036, "FlexRadio 6xxx")
        ptt.close()
    finally:
        rig.close()


def test_rigctld_dummy_rig_is_reported() -> None:
    rig = FakeRigctld(model=1, freq=145_000_000)
    try:
        ptt = RigctldPtt("127.0.0.1", rig.port, timeout=1.0)
        assert ptt.get_dial_freq_hz() == 145_000_000
        model, name = ptt.rig_info()
        assert model in HAMLIB_DUMMY_MODELS and name == "Hamlib Dummy"
        ptt.close()
    finally:
        rig.close()


def test_rigctld_poll_reconnects_and_clears_model_when_gone() -> None:
    rig = FakeRigctld()
    ptt = RigctldPtt("127.0.0.1", rig.port, timeout=0.5)
    assert ptt.get_dial_freq_hz() == 7_074_000
    rig.close()
    assert ptt.get_dial_freq_hz() is None
    assert ptt.rig_info() == (None, None)

    # rigctld comes back (restarted by the operator or the managed supervisor): poll recovers.
    rig2 = FakeRigctld(freq=14_074_000)
    try:
        ptt.port = rig2.port
        assert ptt.get_dial_freq_hz() == 14_074_000
        assert ptt.rig_info()[0] == 2036
    finally:
        ptt.close()
        rig2.close()


def test_parse_caps_ignores_noise() -> None:
    assert parse_rigctld_caps(["Caps dump for model: 2036", "Model name:\t6xxx", "Mfg name:\tFlexRadio"]) == (
        2036,
        "FlexRadio 6xxx",
    )
    assert parse_rigctld_caps(["junk"]) == (None, None)


class _ScriptedCat(BasePttDriver):
    supports_cat = True

    def __init__(self, values: list[float | None]) -> None:
        self.values = list(values)
        self.calls = 0

    def get_dial_freq_hz(self) -> float | None:
        self.calls += 1
        return self.values.pop(0) if self.values else None


def test_cat_poller_rate_limits_skips_tx_and_backs_off() -> None:
    now = [0.0]
    drv = _ScriptedCat([7.074e6, 7.088e6, None, None, None, 7.1e6])
    poll = CatPoller(drv, interval_sec=1.0, max_backoff_sec=8.0, offline_after=2, clock=lambda: now[0])

    assert poll.refresh(False) == 7.074e6
    assert poll.refresh(False) == 7.074e6 and drv.calls == 1  # within 1 s: cached
    now[0] = 1.0
    assert poll.refresh(True) == 7.074e6 and drv.calls == 1  # keyed: no CAT traffic
    assert poll.refresh(False) == 7.088e6 and drv.calls == 2  # QSY seen within ~1 s
    assert poll.status()["cat_live"] is True

    now[0] = 2.0
    assert poll.refresh(False) == 7.088e6  # one miss: keep last value
    now[0] = 2.5
    assert poll.refresh(False) == 7.088e6 and drv.calls == 3  # backing off (next at 3.0)
    now[0] = 3.0
    assert poll.refresh(False) is None  # two misses: CAT offline, no stale VFO
    assert poll.status()["cat_live"] is False
    now[0] = 4.0
    assert poll.refresh(False) is None and drv.calls == 4  # backoff is now 2 s (next at 5.0)
    now[0] = 5.0
    assert poll.refresh(False) is None and drv.calls == 5  # third miss: backoff 4 s (next at 9.0)
    now[0] = 8.0
    assert poll.refresh(False) is None and drv.calls == 5
    now[0] = 9.0
    assert poll.refresh(False) == 7.1e6  # recovers
    assert poll.status()["cat_live"] is True


def test_cat_status_is_none_without_cat_driver() -> None:
    assert CatPoller(BasePttDriver()).status()["cat_live"] is None


def test_stable_audio_ids_use_name_and_host_api() -> None:
    hostapis = ["MME", "Windows DirectSound", "Windows WASAPI"]
    devs = [
        {"name": "DAX RX 1 (FlexRadio DAX)", "hostapi": 0},
        {"name": "DAX RX 1 (FlexRadio DAX)", "hostapi": 2},
        {"name": "USB Audio CODEC", "hostapi": 0},
        {"name": "USB Audio CODEC", "hostapi": 0},
    ]
    assert stable_audio_ids(devs, hostapis) == [
        "DAX RX 1 (FlexRadio DAX), MME",
        "DAX RX 1 (FlexRadio DAX), Windows WASAPI",
        "2",
        "3",
    ]


def test_build_rigctld_args_for_flex_preset() -> None:
    assert build_rigctld_args("rigctld", 2036, "127.0.0.1:60000", 4532) == [
        "rigctld", "-m", "2036", "-r", "127.0.0.1:60000", "-t", "4532", "-T", "127.0.0.1",
    ]
    assert "-s" in build_rigctld_args("rigctld", 3073, "COM3", 4532, serial_speed=19200)


def _free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.mark.skipif(shutil.which("rigctld") is None, reason="Hamlib rigctld not installed")
def test_managed_rigctld_dummy_starts_reports_dummy_and_stops() -> None:
    port = _free_port()
    logs: list[str] = []
    mgr = ManagedRigctld(shutil.which("rigctld") or "rigctld", model=1, rig_path="", listen_port=port, log=logs.append)
    try:
        assert mgr.start(wait_sec=10.0)
        ptt = RigctldPtt("127.0.0.1", port, timeout=1.0)
        assert ptt.get_dial_freq_hz() == 145_000_000
        assert ptt.rig_info()[0] in HAMLIB_DUMMY_MODELS
        ptt.close()

        # A second manager on the same port reuses the running rigctld instead of fighting it.
        other = ManagedRigctld("rigctld", model=2036, rig_path="127.0.0.1:60000", listen_port=port, log=logs.append)
        assert other.start() and other.external
        other.stop()
        assert port_is_listening("127.0.0.1", port)
    finally:
        mgr.stop()
    deadline = time.monotonic() + 5
    while port_is_listening("127.0.0.1", port) and time.monotonic() < deadline:
        time.sleep(0.1)
    assert not port_is_listening("127.0.0.1", port)


def test_set_ignore_busy_round_trip_is_visible() -> None:
    """SET_IGNORE_BUSY is traced every time and pushes a fresh LINK_STATUS so the GUI checkbox matches the modem."""
    from open_hf_l2.api_server import L2ApiClient, L2ApiServer
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=3)
    eng = OpenHFLinkEngine("N0CALL", hub.register("N0CALL"), initial_gear="G4")
    traces: list[str] = []
    eng.on_trace = traces.append
    api = L2ApiServer(eng, host="127.0.0.1", port=0)
    api.start()
    try:
        cli = L2ApiClient("127.0.0.1", api.bound_port)
        for enabled in (True, True, False):
            resp = cli.set_ignore_busy(enabled)
            assert resp["ok"] and resp["ignore_busy"] is enabled
            deadline = time.monotonic() + 3.0
            seen = None
            while time.monotonic() < deadline:
                ev = cli.next_event(timeout=0.5)
                if ev and ev.get("event") == "LINK_STATUS" and ev.get("ignore_busy") is enabled:
                    seen = ev
                    break
            assert seen is not None, f"no LINK_STATUS echo for ignore_busy={enabled}"
        busy_lines = [t for t in traces if t.startswith("[BUSY] Operator override")]
        assert busy_lines == [
            "[BUSY] Operator override ON: listen before transmitting!",
            "[BUSY] Operator override ON: listen before transmitting! (already set)",
            "[BUSY] Operator override OFF",
        ]
    finally:
        api.stop()


def test_managed_rigctld_pipe_close_external_takeover_and_cli_cleanup(monkeypatch: pytest.MonkeyPatch, tmp_path) -> None:
    import sys
    import threading

    from open_hf_l2 import cli, rigctld_manager

    # 1. Child exits immediately; while supervisor is in backoff, an external listener binds the port ->
    #    ManagedRigctld adopts external=True instead of crash-looping, and closes proc.stdout cleanly.
    fake_exe = tmp_path / "fake_rigctld.py"
    fake_exe.write_text("import sys\nprint('hello from fake rigctld', flush=True)\nsys.exit(1)\n", encoding="utf-8")

    port = _free_port()
    logs: list[str] = []
    mgr = ManagedRigctld(sys.executable, model=1, rig_path="", listen_port=port, log=logs.append)
    mgr.args = [sys.executable, str(fake_exe)]

    ext_srv = socket.socket()
    ext_srv.bind(("127.0.0.1", port))
    # Not listening yet when start() checks, so _spawn() runs and exits with code 1.
    monkeypatch.setattr(rigctld_manager, "port_is_listening", lambda _h, _p, timeout=0.3: False)
    assert mgr.start(wait_sec=0.5) is False
    first_proc = mgr._proc
    assert first_proc is not None
    first_proc.wait(timeout=2.0)
    deadline = time.monotonic() + 2.0
    while first_proc.stdout is not None and not first_proc.stdout.closed and time.monotonic() < deadline:
        time.sleep(0.02)
    assert first_proc.stdout is not None and first_proc.stdout.closed

    # Now external service takes the port before backoff elapses.
    ext_srv.listen(2)
    monkeypatch.setattr(rigctld_manager, "port_is_listening", lambda _h, _p, timeout=0.3: True)
    try:
        deadline = time.monotonic() + 3.5
        while not mgr.external and time.monotonic() < deadline:
            time.sleep(0.05)
        assert mgr.external is True
        assert any("served externally" in line for line in logs)
    finally:
        mgr.stop()
        ext_srv.close()

    # 2. cli_daemon stops ManagedRigctld even if backend initialization raises or --calibrate-tx exits early.
    stopped: list[str] = []

    class FakeManaged:
        def __init__(self, *a, **kw) -> None:
            pass

        def start(self, *_a, **_kw) -> bool:
            return True

        def stop(self) -> None:
            stopped.append("stop")

    monkeypatch.setattr(rigctld_manager, "ManagedRigctld", FakeManaged)
    monkeypatch.setattr(rigctld_manager, "find_rigctld", lambda _e="": str(fake_exe))

    def boom_sd(*_a, **_kw):
        raise RuntimeError("audio device unavailable")

    monkeypatch.setattr(cli, "SoundDeviceBackend", boom_sd)
    with pytest.raises(RuntimeError, match="audio device unavailable"):
        cli.cli_daemon(
            [
                "--callsign",
                "N0CALL",
                "--ptt",
                "rigctld",
                "--rigctld-managed",
                "--rigctld-model",
                "2036",
            ]
        )
    assert stopped == ["stop"]

    stopped.clear()
    rc = cli.cli_daemon(
        [
            "--callsign",
            "N0CALL",
            "--backend",
            "udp",
            "--ptt",
            "rigctld",
            "--rigctld-managed",
            "--rigctld-model",
            "2036",
            "--calibrate-tx",
            "--unattended",
        ]
    )
    assert rc == 2
    assert stopped == ["stop"]


    # 3. A start-up failure after the backend exists (API port already in use) still stops rigctld.
    stopped.clear()
    busy = socket.socket()
    busy.bind(("127.0.0.1", 0))
    busy.listen(1)
    try:
        with pytest.raises(OSError):
            cli.cli_daemon(
                [
                    "--callsign",
                    "N0CALL",
                    "--backend",
                    "udp",
                    "--udp-bind",
                    f"127.0.0.1:{_free_port()}",
                    "--api-port",
                    str(busy.getsockname()[1]),
                    "--telemetry-port",
                    "0",
                    "--tnc-ctrl-port",
                    "0",
                    "--ptt",
                    "rigctld",
                    "--rigctld-managed",
                    "--rigctld-model",
                    "2036",
                ]
            )
    finally:
        busy.close()
    assert stopped == ["stop"]


def test_job_handle_value_accepts_ctypes_handles() -> None:
    import ctypes

    from open_hf_l2.rigctld_manager import _handle_value

    assert _handle_value(None) is None
    assert _handle_value(0) is None
    assert _handle_value(1234) == 1234
    assert _handle_value(ctypes.c_void_p(5678)) == 5678
    assert _handle_value(ctypes.c_void_p(None)) is None


def test_supervise_backoff_keeps_growing_when_respawn_raises(monkeypatch: pytest.MonkeyPatch) -> None:
    from open_hf_l2 import rigctld_manager

    class DeadProc:
        returncode = 1

        def poll(self) -> int:
            return 1

    clock = [1000.0]
    waits: list[float] = []
    mgr = ManagedRigctld("rigctld", model=1, rig_path="", listen_port=_free_port(), log=lambda _l: None)
    mgr._proc = DeadProc()  # type: ignore[assignment]

    def fake_wait(sec: float) -> bool:
        waits.append(sec)
        clock[0] += sec + 40.0  # well past the 30 s "ran fine" window each time
        return len(waits) >= 5

    def failing_spawn() -> None:
        raise OSError("rigctld.exe missing")

    monkeypatch.setattr(rigctld_manager.time, "monotonic", lambda: clock[0])
    monkeypatch.setattr(rigctld_manager, "port_is_listening", lambda *_a, **_k: False)
    monkeypatch.setattr(mgr._stopping, "wait", fake_wait)
    monkeypatch.setattr(mgr, "_spawn", failing_spawn)
    mgr._supervise()
    # Every failed respawn happens long after the last successful spawn; backoff must still grow.
    assert waits[:4] == [2.0, 4.0, 8.0, 16.0], waits


# --- shared serial handle: close() and RTS/DTR PTT must not race a CAT poll --------------------


def _fake_serial_module(monkeypatch: pytest.MonkeyPatch):
    import types

    ports: dict[str, object] = {}

    class FakeSerial:
        def __init__(self) -> None:
            self.port = ""
            self.baudrate = 0
            self.timeout = 0.0
            self.rts = False
            self.dtr = False
            self.closed = False
            self.line_writes: list[tuple[str, bool]] = []

        def open(self) -> None:
            ports[self.port] = self

        def reset_input_buffer(self) -> None:
            pass

        def write(self, data: bytes) -> int:
            return len(data)

        def flush(self) -> None:
            pass

        def read(self, n: int = 1) -> bytes:
            return b""

        def close(self) -> None:
            self.closed = True

        def __setattr__(self, name: str, value: object) -> None:
            if name in ("rts", "dtr"):
                self.__dict__.setdefault("line_writes", []).append((name, bool(value)))
            object.__setattr__(self, name, value)

    mod = types.ModuleType("serial")
    mod.Serial = FakeSerial  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "serial", mod)
    return ports


def _runs_while_locked(lock: threading.Lock, fn) -> tuple[bool, bool]:
    """Hold `lock`, run `fn` in a thread; return (finished_while_locked, finished_after_release)."""
    done = threading.Event()
    lock.acquire()
    t = threading.Thread(target=lambda: (fn(), done.set()), daemon=True)
    t.start()
    finished_while_locked = done.wait(0.3)
    lock.release()
    finished_after = done.wait(3.0)
    t.join(1.0)
    return finished_while_locked, finished_after


def test_kenwood_close_waits_for_inflight_cat_poll(monkeypatch: pytest.MonkeyPatch) -> None:
    from open_hf_l2.rig_io import KenwoodCatPtt

    ports = _fake_serial_module(monkeypatch)
    # Separate PTT port: set_ptt(False) does not take the CAT lock, so only close() itself is under test.
    k = KenwoodCatPtt(port="COM10", ptt_mode="rts", ptt_port="COM11")
    cat_ser = ports["COM10"]
    during, after = _runs_while_locked(k._io_lock, k.close)
    assert not during, "close() closed the shared CAT handle while a poll held the I/O lock"
    assert after and cat_ser.closed and k._ser is None  # type: ignore[attr-defined]
    assert k.get_dial_freq_hz() is None  # a poll after close fails cleanly instead of raising


def test_kenwood_rts_on_shared_port_takes_io_lock(monkeypatch: pytest.MonkeyPatch) -> None:
    from open_hf_l2.rig_io import KenwoodCatPtt

    ports = _fake_serial_module(monkeypatch)
    k = KenwoodCatPtt(port="COM10", ptt_mode="rts")  # PTT line on the same port as CAT
    during, after = _runs_while_locked(k._io_lock, lambda: k.set_ptt(True))
    assert not during, "RTS write on the CAT port must wait for an in-flight poll"
    assert after and ("rts", True) in ports["COM10"].line_writes  # type: ignore[attr-defined]
    k.close()
    assert k.set_ptt(True) is False  # closed: refuses instead of raising


def test_kenwood_rts_on_separate_port_does_not_wait_for_poll(monkeypatch: pytest.MonkeyPatch) -> None:
    from open_hf_l2.rig_io import KenwoodCatPtt

    ports = _fake_serial_module(monkeypatch)
    k = KenwoodCatPtt(port="COM10", ptt_mode="rts", ptt_port="COM11")
    during, after = _runs_while_locked(k._io_lock, lambda: k.set_ptt(True))
    assert during, "PTT on its own COM port must never wait for a slow CAT poll"
    assert ("rts", True) in ports["COM11"].line_writes  # type: ignore[attr-defined]
    k.close()


@pytest.mark.skipif(not hasattr(__import__("os"), "openpty"), reason="needs a pty")
def test_civ_close_waits_for_inflight_poll(monkeypatch: pytest.MonkeyPatch) -> None:
    import os

    from open_hf_l2 import rig_io

    if not rig_io._HAS_TERMIOS:
        pytest.skip("termios CI-V path only")
    master, slave = os.openpty()
    try:
        c = rig_io.CivPtt(port=os.ttyname(slave), baud=19200)
        monkeypatch.setattr(c, "set_ptt", lambda on: True)  # isolate the handle close from PTT-off retries
        fd = c._fd
        during, after = _runs_while_locked(c._io_lock, c.close)
        assert not during, "close() closed the CI-V fd while a poll held the I/O lock"
        assert after and c._fd is None and fd is not None
    finally:
        os.close(master)
        os.close(slave)
