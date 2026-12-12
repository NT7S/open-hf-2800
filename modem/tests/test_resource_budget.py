"""Cross-platform CPU and RAM resource-budget regression tests for ohf-daemon and ohf-gui.

Guards against regressions such as:
- #31: Wayland event-loop busy-spinning a CPU core (100-150% CPU) while waiting for redraws
- Unthrottled telemetry repaint wakes or unthrottled software-renderer (llvmpipe / WARP) loops
- Idle GUI spinning when no modem is connected
- Runaway memory growth in the daemon or GUI waterfall/UI loop

Uses only the Python standard library (/proc on Linux, Win32 ctypes on Windows, ps on macOS)
so it runs identically in Linux CI, Windows release smoke tests, and local developer shells.
"""

from __future__ import annotations

import argparse
import ctypes
from dataclasses import dataclass
import json
import math
import os
from pathlib import Path
import queue
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

REPO_ROOT = Path(__file__).resolve().parents[2]

OHFT_MAGIC = b"OHFT"
OHFT_VERSION = 1
_OHFT_HDR = struct.Struct("<4sBBHII")
MSG_FFT_ROW = 0x01
MSG_AUDIO_METER = 0x04
MSG_CLIENT_HELLO = 0x10
SUB_ALL = 0x0F


@dataclass
class ResourceMeasurement:
    avg_cpu_pct: float
    peak_cpu_pct: float
    start_rss_mib: float
    peak_rss_mib: float
    end_rss_mib: float
    rss_growth_mib: float
    wall_sec: float
    samples: int


# ---------------------------------------------------------------------------
# Cross-platform process CPU time (seconds) + resident memory (MiB)
# ---------------------------------------------------------------------------

if sys.platform == "win32":
    _PROCESS_QUERY_LIMITED_INFORMATION = 0x1000

    class _FILETIME(ctypes.Structure):
        _fields_ = [("dwLowDateTime", ctypes.c_uint32), ("dwHighDateTime", ctypes.c_uint32)]

    class _PROCESS_MEMORY_COUNTERS_EX(ctypes.Structure):
        _fields_ = [
            ("cb", ctypes.c_uint32),
            ("PageFaultCount", ctypes.c_uint32),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
            ("PrivateUsage", ctypes.c_size_t),
        ]

    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _kernel32.OpenProcess.argtypes = [ctypes.c_uint32, ctypes.c_int, ctypes.c_uint32]
    _kernel32.OpenProcess.restype = ctypes.c_void_p
    _kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    _kernel32.CloseHandle.restype = ctypes.c_int
    _kernel32.GetProcessTimes.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(_FILETIME),
        ctypes.POINTER(_FILETIME),
        ctypes.POINTER(_FILETIME),
        ctypes.POINTER(_FILETIME),
    ]
    _kernel32.GetProcessTimes.restype = ctypes.c_int
    _kernel32.K32GetProcessMemoryInfo.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(_PROCESS_MEMORY_COUNTERS_EX),
        ctypes.c_uint32,
    ]
    _kernel32.K32GetProcessMemoryInfo.restype = ctypes.c_int

    def _filetime_to_sec(ft: _FILETIME) -> float:
        ticks_100ns = (int(ft.dwHighDateTime) << 32) | int(ft.dwLowDateTime)
        return ticks_100ns * 1e-7

    def read_proc_cpu_and_rss(pid: int) -> tuple[float, float]:
        handle = _kernel32.OpenProcess(_PROCESS_QUERY_LIMITED_INFORMATION, 0, int(pid))
        if not handle:
            raise ProcessLookupError(f"OpenProcess failed for pid {pid} (err={ctypes.get_last_error()})")
        try:
            c_ft, e_ft, k_ft, u_ft = _FILETIME(), _FILETIME(), _FILETIME(), _FILETIME()
            if not _kernel32.GetProcessTimes(
                handle,
                ctypes.byref(c_ft),
                ctypes.byref(e_ft),
                ctypes.byref(k_ft),
                ctypes.byref(u_ft),
            ):
                raise OSError(f"GetProcessTimes failed for pid {pid} (err={ctypes.get_last_error()})")
            pmc = _PROCESS_MEMORY_COUNTERS_EX()
            pmc.cb = ctypes.sizeof(pmc)
            if not _kernel32.K32GetProcessMemoryInfo(handle, ctypes.byref(pmc), pmc.cb):
                raise OSError(f"K32GetProcessMemoryInfo failed for pid {pid} (err={ctypes.get_last_error()})")
            cpu_sec = _filetime_to_sec(k_ft) + _filetime_to_sec(u_ft)
            rss_mib = float(pmc.WorkingSetSize) / (1024.0 * 1024.0)
            return cpu_sec, rss_mib
        finally:
            _kernel32.CloseHandle(handle)

elif sys.platform.startswith("linux"):
    _CLK_TCK = float(os.sysconf("SC_CLK_TCK"))

    def read_proc_cpu_and_rss(pid: int) -> tuple[float, float]:
        stat_txt = Path(f"/proc/{pid}/stat").read_text(encoding="ascii", errors="replace")
        rparen = stat_txt.rfind(")")
        if rparen < 0:
            raise RuntimeError(f"Malformed /proc/{pid}/stat: {stat_txt!r}")
        fields = stat_txt[rparen + 2 :].split()
        # After '(comm) ', field 0 is state (index 2 in full stat); utime=13, stime=14 -> 11, 12 here.
        utime_ticks = int(fields[11])
        stime_ticks = int(fields[12])
        cpu_sec = (utime_ticks + stime_ticks) / _CLK_TCK

        rss_kib = 0.0
        for line in Path(f"/proc/{pid}/status").read_text(encoding="ascii", errors="replace").splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2:
                    rss_kib = float(parts[1])
                break
        return cpu_sec, rss_kib / 1024.0

else:
    def _parse_ps_cputime(text: str) -> float:
        days = 0.0
        if "-" in text:
            d_s, text = text.split("-", 1)
            days = float(d_s)
        parts = text.split(":")
        if len(parts) == 3:
            return days * 86400.0 + float(parts[0]) * 3600.0 + float(parts[1]) * 60.0 + float(parts[2])
        if len(parts) == 2:
            return days * 86400.0 + float(parts[0]) * 60.0 + float(parts[1])
        return float(text)

    def read_proc_cpu_and_rss(pid: int) -> tuple[float, float]:
        out = subprocess.check_output(
            ["ps", "-o", "cputime=,rss=", "-p", str(pid)],
            text=True,
        ).strip()
        if not out:
            raise ProcessLookupError(f"Process {pid} not found")
        parts = out.split()
        return _parse_ps_cputime(parts[0]), float(parts[1]) / 1024.0


def sample_process_resources(
    proc: subprocess.Popen,
    warmup_sec: float,
    sample_sec: float,
    interval_sec: float = 0.25,
) -> ResourceMeasurement:
    """Wait `warmup_sec`, then sample `proc`'s CPU% and RSS over `sample_sec`."""
    warmup_end = time.monotonic() + warmup_sec
    while time.monotonic() < warmup_end:
        rc = proc.poll()
        if rc is not None:
            raise RuntimeError(f"Process exited during warmup with code {rc}")
        time.sleep(min(0.1, max(0.01, warmup_end - time.monotonic())))

    t0 = time.monotonic()
    cpu0, rss0 = read_proc_cpu_and_rss(proc.pid)
    prev_t, prev_cpu = t0, cpu0
    peak_cpu_pct = 0.0
    peak_rss_mib = rss0
    last_rss_mib = rss0
    samples = 1

    sample_end = t0 + sample_sec
    while True:
        now = time.monotonic()
        if now >= sample_end:
            break
        time.sleep(min(interval_sec, max(0.02, sample_end - now)))
        rc = proc.poll()
        if rc is not None:
            raise RuntimeError(f"Process exited during sampling with code {rc}")
        cur_t = time.monotonic()
        cur_cpu, cur_rss = read_proc_cpu_and_rss(proc.pid)
        dt = max(1e-6, cur_t - prev_t)
        inst_pct = max(0.0, 100.0 * (cur_cpu - prev_cpu) / dt)
        peak_cpu_pct = max(peak_cpu_pct, inst_pct)
        peak_rss_mib = max(peak_rss_mib, cur_rss)
        last_rss_mib = cur_rss
        prev_t, prev_cpu = cur_t, cur_cpu
        samples += 1

    wall = max(1e-6, prev_t - t0)
    avg_cpu_pct = max(0.0, 100.0 * (prev_cpu - cpu0) / wall)
    return ResourceMeasurement(
        avg_cpu_pct=avg_cpu_pct,
        peak_cpu_pct=peak_cpu_pct,
        start_rss_mib=rss0,
        peak_rss_mib=peak_rss_mib,
        end_rss_mib=last_rss_mib,
        rss_growth_mib=max(0.0, last_rss_mib - rss0),
        wall_sec=wall,
        samples=samples,
    )


def terminate_process(proc: subprocess.Popen) -> None:
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


# ---------------------------------------------------------------------------
# Sampler self-test (proves the harness actually catches a pegged core!)
# ---------------------------------------------------------------------------

def test_sampler_self_check() -> None:
    print("=== Resource sampler self-check (idle vs pegged-core) ===", flush=True)
    idle_proc = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(10)"])
    try:
        idle = sample_process_resources(idle_proc, warmup_sec=0.3, sample_sec=1.0, interval_sec=0.2)
    finally:
        terminate_process(idle_proc)

    busy_proc = subprocess.Popen([sys.executable, "-c", "x = 0\nwhile True:\n x += 1"])
    try:
        busy = sample_process_resources(busy_proc, warmup_sec=0.3, sample_sec=1.0, interval_sec=0.2)
    finally:
        terminate_process(busy_proc)

    print(
        f"Sampler check OK: idle={idle.avg_cpu_pct:.1f}% CPU ({idle.peak_rss_mib:.1f} MiB) | "
        f"busy={busy.avg_cpu_pct:.1f}% CPU ({busy.peak_rss_mib:.1f} MiB)",
        flush=True,
    )
    if idle.avg_cpu_pct > 15.0:
        raise AssertionError(f"Idle Python sleep measured too high: {idle.avg_cpu_pct:.1f}% CPU")
    if busy.avg_cpu_pct < 50.0:
        raise AssertionError(f"Pegged busy-loop measured too low (sampler broken?): {busy.avg_cpu_pct:.1f}% CPU")


# ---------------------------------------------------------------------------
# Daemon resource-budget test (real ohf-daemon + live 60 Hz OHFT subscriber)
# ---------------------------------------------------------------------------

class _LinePump:
    def __init__(self, stream) -> None:
        self._q: queue.Queue[str | None] = queue.Queue()
        self._eof = False
        threading.Thread(target=self._run, args=(stream,), daemon=True).start()

    def _run(self, stream) -> None:
        try:
            for line in stream:
                self._q.put(line)
        finally:
            self._q.put(None)

    def lines_until(self, deadline: float):
        while not self._eof:
            rem = deadline - time.monotonic()
            if rem <= 0:
                return
            try:
                line = self._q.get(timeout=min(rem, 0.25))
            except queue.Empty:
                continue
            if line is None:
                self._eof = True
                return
            yield line


def _pack_ohft(msg_type: int, seq: int, payload: bytes, flags: int = 0) -> bytes:
    return _OHFT_HDR.pack(OHFT_MAGIC, OHFT_VERSION, msg_type, flags, seq & 0xFFFFFFFF, len(payload)) + payload


def _recv_exact(sock: socket.socket, n: int) -> bytes | None:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            return None
        buf.extend(chunk)
    return bytes(buf)


def check_daemon_resource_budget(
    daemon_cmd: list[str],
    cwd: Path,
    warmup_sec: float,
    sample_sec: float,
    max_cpu_pct: float,
    max_rss_mib: float,
    max_rss_growth_mib: float,
) -> ResourceMeasurement:
    print(f"=== ohf-daemon steady-state resource budget ({' '.join(daemon_cmd)}) ===", flush=True)
    proc = subprocess.Popen(
        daemon_cmd
        + [
            "--supervised",
            "--callsign",
            "N0CALL",
            "--backend",
            "udp",
            "--waterfall-fps",
            "60",
            "--api-port",
            "0",
            "--telemetry-port",
            "0",
            "--tnc-ctrl-port",
            "0",
            "--rx-dir",
            "",
        ],
        cwd=cwd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    assert proc.stdin is not None and proc.stdout is not None and proc.stderr is not None

    stop_ev = threading.Event()
    frames_rx = 0
    sub_err: list[str] = []

    def _ohft_drain(tel_port: int) -> None:
        nonlocal frames_rx
        try:
            with socket.create_connection(("127.0.0.1", tel_port), timeout=5.0) as s:
                s.settimeout(0.5)
                hello = _pack_ohft(MSG_CLIENT_HELLO, 1, struct.pack("<HH", 60, SUB_ALL))
                s.sendall(hello)
                while not stop_ev.is_set():
                    try:
                        hdr = _recv_exact(s, _OHFT_HDR.size)
                    except socket.timeout:
                        continue
                    if hdr is None:
                        break
                    magic, ver, _mtype, _flags, _seq, plen = _OHFT_HDR.unpack(hdr)
                    if magic != OHFT_MAGIC or ver != OHFT_VERSION or plen > 65536:
                        sub_err.append(f"Bad OHFT header: {magic!r} v{ver} len={plen}")
                        break
                    if plen > 0 and _recv_exact(s, plen) is None:
                        break
                    frames_rx += 1
        except OSError as exc:
            if not stop_ev.is_set():
                sub_err.append(f"OHFT client error: {exc}")

    try:
        ready = None
        pump = _LinePump(proc.stdout)
        for line in pump.lines_until(time.monotonic() + 25.0):
            if line.startswith("OHF_READY "):
                ready = json.loads(line.split(" ", 1)[1])
                break
        if not ready:
            stderr_txt = proc.stderr.read()
            raise RuntimeError(f"ohf-daemon did not emit OHF_READY (stderr={stderr_txt!r})")

        tel_port = int(ready["telemetry_port"])
        sub_thread = threading.Thread(target=_ohft_drain, args=(tel_port,), daemon=True)
        sub_thread.start()

        # Keep API connection open and issue a STATUS check like ohf-gui does.
        with socket.create_connection(("127.0.0.1", int(ready["api_port"])), timeout=5.0) as api_sock:
            api_sock.sendall(b'{"cmd":"STATUS"}\n')
            api_sock.settimeout(5.0)
            api_sock.recv(4096)
            meas = sample_process_resources(proc, warmup_sec=warmup_sec, sample_sec=sample_sec)

        stop_ev.set()
        sub_thread.join(timeout=2.0)
    finally:
        stop_ev.set()
        try:
            proc.stdin.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            terminate_process(proc)

    print(
        f"ohf-daemon resource result: avg_cpu={meas.avg_cpu_pct:.1f}% (peak={meas.peak_cpu_pct:.1f}%, "
        f"limit={max_cpu_pct:.0f}%), rss={meas.end_rss_mib:.1f} MiB (peak={meas.peak_rss_mib:.1f}, "
        f"growth={meas.rss_growth_mib:.1f}, limit={max_rss_mib:.0f} MiB), ohft_frames_rx={frames_rx}",
        flush=True,
    )
    if sub_err:
        raise RuntimeError("; ".join(sub_err))
    if frames_rx < 15:
        raise AssertionError(f"Expected live OHFT telemetry frames from ohf-daemon, only received {frames_rx}")
    if meas.avg_cpu_pct > max_cpu_pct:
        raise AssertionError(
            f"ohf-daemon CPU regression: {meas.avg_cpu_pct:.1f}% > {max_cpu_pct:.1f}% limit"
        )
    if meas.peak_rss_mib > max_rss_mib:
        raise AssertionError(
            f"ohf-daemon RAM regression: {meas.peak_rss_mib:.1f} MiB > {max_rss_mib:.1f} MiB limit"
        )
    if meas.rss_growth_mib > max_rss_growth_mib:
        raise AssertionError(
            f"ohf-daemon RSS growth regression: +{meas.rss_growth_mib:.1f} MiB > {max_rss_growth_mib:.1f} MiB"
        )
    return meas


# ---------------------------------------------------------------------------
# Mock 60 Hz OHFT + JSON-lines daemon for deterministic ohf-gui stress testing
# ---------------------------------------------------------------------------

class MockTelemetryDaemon:
    """Serves :api_port JSON-lines and :telemetry_port 60 Hz OHFT waterfall frames."""

    def __init__(self, fps: int = 60) -> None:
        self.fps = max(10, int(fps))
        self._stop = threading.Event()
        self.api_connected = threading.Event()
        self.ohft_connected = threading.Event()
        self.frames_sent = 0

        self._api_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._api_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._api_srv.bind(("127.0.0.1", 0))
        self._api_srv.listen(4)
        self._api_srv.settimeout(0.25)
        self.api_port = int(self._api_srv.getsockname()[1])

        self._tel_srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._tel_srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._tel_srv.bind(("127.0.0.1", 0))
        self._tel_srv.listen(4)
        self._tel_srv.settimeout(0.25)
        self.telemetry_port = int(self._tel_srv.getsockname()[1])

        self._threads = [
            threading.Thread(target=self._api_loop, daemon=True),
            threading.Thread(target=self._tel_loop, daemon=True),
        ]
        for t in self._threads:
            t.start()

    def _api_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._api_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            self.api_connected.set()
            threading.Thread(target=self._handle_api_client, args=(conn,), daemon=True).start()

    def _handle_api_client(self, conn: socket.socket) -> None:
        with conn:
            conn.settimeout(0.25)
            buf = b""
            while not self._stop.is_set():
                try:
                    chunk = conn.recv(4096)
                except socket.timeout:
                    continue
                except OSError:
                    break
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    raw, buf = buf.split(b"\n", 1)
                    if not raw.strip():
                        continue
                    try:
                        req = json.loads(raw.decode("utf-8", errors="replace"))
                    except json.JSONDecodeError:
                        continue
                    cmd = str(req.get("cmd", ""))
                    if cmd == "LIST_AUDIO":
                        resp = {"ok": True, "cmd": cmd, "inputs": [], "outputs": []}
                    else:
                        resp = {"ok": True, "cmd": cmd}
                    try:
                        conn.sendall((json.dumps(resp) + "\n").encode("utf-8"))
                    except OSError:
                        return

    def _tel_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._tel_srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            threading.Thread(target=self._handle_tel_client, args=(conn,), daemon=True).start()

    def _handle_tel_client(self, conn: socket.socket) -> None:
        with conn:
            try:
                conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            conn.settimeout(1.0)
            # Consume optional ClientHello
            try:
                hdr = _recv_exact(conn, _OHFT_HDR.size)
                if hdr is not None:
                    magic, ver, _mt, _fl, _sq, plen = _OHFT_HDR.unpack(hdr)
                    if magic == OHFT_MAGIC and ver == OHFT_VERSION and 0 < plen <= 1024:
                        _recv_exact(conn, plen)
            except OSError:
                pass
            self.ohft_connected.set()

            n_bins = 308
            dt = 1.0 / float(self.fps)
            seq = 1
            next_t = time.monotonic()
            while not self._stop.is_set():
                # Animated waterfall bins (realistic noise floor + drifting carrier)
                phase = (seq % 120) / 120.0
                peak_bin = int(80 + 140 * (0.5 + 0.5 * math.sin(2.0 * math.pi * phase)))
                bins = bytearray([44] * n_bins)  # -98 dBFS floor
                for b in range(max(0, peak_bin - 3), min(n_bins, peak_bin + 4)):
                    bins[b] = 180 - abs(b - peak_bin) * 20
                ts_us = int(time.time() * 1_000_000)
                fft_payload = (
                    struct.pack(
                        "<QIHHHBBfff",
                        ts_us,
                        48000,
                        4096,
                        0,
                        n_bins,
                        0,
                        0,
                        -54.0,
                        -38.0,
                        -120.0,
                    )
                    + bytes(bins)
                )
                pkt = _pack_ohft(MSG_FFT_ROW, seq, fft_payload)
                seq += 1
                # Interleave AudioMeter frames to exercise TelemetryWakePacer coalescing
                if seq % 2 == 0:
                    meter_payload = struct.pack("<QffffB3x", ts_us, -54.0, -38.0, -120.0, -120.0, 0)
                    pkt += _pack_ohft(MSG_AUDIO_METER, seq, meter_payload)
                    seq += 1
                try:
                    conn.sendall(pkt)
                except OSError:
                    break
                self.frames_sent += 1
                next_t += dt
                sleep_s = next_t - time.monotonic()
                if sleep_s > 0.001:
                    time.sleep(sleep_s)
                else:
                    next_t = time.monotonic()

    def close(self) -> None:
        self._stop.set()
        for srv in (self._api_srv, self._tel_srv):
            try:
                srv.close()
            except OSError:
                pass


# ---------------------------------------------------------------------------
# GUI resource-budget tests (idle + connected 60 Hz live waterfall)
# ---------------------------------------------------------------------------

def _gui_config_file_for(profile: str, temp_root: Path) -> tuple[Path, dict[str, str]]:
    """Return `(config_toml_path, extra_env)` isolated from the user's personal config."""
    env = os.environ.copy()
    if sys.platform.startswith("linux"):
        cfg_root = temp_root / "xdg_config"
        data_root = temp_root / "xdg_data"
        env["XDG_CONFIG_HOME"] = str(cfg_root)
        env["XDG_DATA_HOME"] = str(data_root)
        cfg_dir = cfg_root / "open-hf-2800"
    elif sys.platform == "win32":
        appdata = Path(os.environ["APPDATA"])
        cfg_dir = appdata / "open-hf-2800" / "open-hf-2800" / "config"
    else:
        cfg_dir = Path.home() / "Library" / "Application Support" / "org.open-hf-2800.open-hf-2800"
    cfg_dir.mkdir(parents=True, exist_ok=True)
    return cfg_dir / f"client_{profile}.toml", env


def _toml_str(p: Path) -> str:
    return json.dumps(str(p))


def _write_gui_profile_toml(
    path: Path,
    temp_root: Path,
    *,
    first_run_complete: bool,
    remote_api_port: int | None = None,
    remote_telemetry_port: int | None = None,
    waterfall_fps: int = 60,
) -> None:
    data_dir = temp_root / "data"
    data_dir.mkdir(parents=True, exist_ok=True)
    lines = [
        f"first_run_complete = {'true' if first_run_complete else 'false'}",
        'daemon_mode = "remote"',
        'remote_host = "127.0.0.1"',
        f"remote_api_port = {remote_api_port or 7350}",
        f"remote_telemetry_port = {remote_telemetry_port or 7351}",
        'callsign = "N0CALL"',
        f"waterfall_fps = {int(waterfall_fps)}",
        "auto_check_updates = false",
        "winlink_enabled = false",
        "kiss_enabled = false",
        f"rx_dir = {_toml_str(data_dir / 'inbox')}",
        f"log_dir = {_toml_str(data_dir / 'logs')}",
        f"adif_log_path = {_toml_str(data_dir / 'qso.adi')}",
        f"qsl_templates_dir = {_toml_str(data_dir / 'qsl_templates')}",
        f"qsl_sent_dir = {_toml_str(data_dir / 'qsl_sent')}",
    ]
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def _drain_stderr_lines(
    stream,
    out_lines: list[str],
    adapter_ready: threading.Event | None = None,
    adapter_holder: list[str] | None = None,
    fps_samples: list[float] | None = None,
) -> None:
    try:
        for line in stream:
            clean = line.rstrip("\r\n")
            out_lines.append(clean)
            if "[ohf-gui] graphics adapter:" in clean:
                if adapter_holder is not None:
                    adapter_holder.append(clean)
                if adapter_ready is not None:
                    adapter_ready.set()
            elif "[ohf-gui] render_stats:" in clean and fps_samples is not None:
                for tok in clean.split():
                    if tok.startswith("fps="):
                        try:
                            fps_samples.append(float(tok.split("=", 1)[1]))
                        except ValueError:
                            pass
    except OSError:
        pass


def check_gui_resource_budgets(
    gui_exe: Path,
    warmup_sec: float,
    sample_sec: float,
    max_idle_cpu_pct: float,
    max_live_cpu_pct: float,
    max_live_sw_cpu_pct: float,
    max_rss_mib: float,
    max_rss_growth_mib: float,
) -> tuple[ResourceMeasurement, ResourceMeasurement]:
    if not gui_exe.is_file():
        raise FileNotFoundError(f"ohf-gui binary not found: {gui_exe}")

    temp_root = Path(tempfile.mkdtemp(prefix="ohf-gui-res-"))
    created_cfg_files: list[Path] = []
    try:
        # 1. Idle ohf-gui (disconnected, sitting on Setup screen)
        idle_profile = f"ci_idle_{os.getpid()}"
        idle_cfg, idle_env = _gui_config_file_for(idle_profile, temp_root)
        _write_gui_profile_toml(idle_cfg, temp_root / "idle", first_run_complete=False)
        created_cfg_files.append(idle_cfg)

        print(f"=== ohf-gui idle resource budget ({gui_exe.name}) ===", flush=True)
        idle_stderr: list[str] = []
        idle_adapter_ev = threading.Event()
        idle_adapter_lines: list[str] = []
        idle_proc = subprocess.Popen(
            [str(gui_exe), "--profile", idle_profile],
            cwd=gui_exe.parent,
            env=idle_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        assert idle_proc.stderr is not None
        t_err = threading.Thread(
            target=_drain_stderr_lines,
            args=(idle_proc.stderr, idle_stderr, idle_adapter_ev, idle_adapter_lines),
            daemon=True,
        )
        t_err.start()
        try:
            # Wait for wgpu adapter initialization before starting steady-state warmup
            # (software renderers like llvmpipe/WARP JIT-compile shaders during startup).
            init_deadline = time.monotonic() + 15.0
            while time.monotonic() < init_deadline and not idle_adapter_ev.is_set():
                if idle_proc.poll() is not None:
                    raise RuntimeError(
                        f"ohf-gui exited early with code {idle_proc.returncode} (stderr={idle_stderr})"
                    )
                time.sleep(0.05)
            idle_meas = sample_process_resources(idle_proc, warmup_sec=warmup_sec, sample_sec=sample_sec)
        finally:
            terminate_process(idle_proc)
            t_err.join(timeout=2.0)

        for line in idle_stderr:
            if "[ohf-gui]" in line:
                print(f"  {line}", flush=True)
        print(
            f"ohf-gui IDLE result: avg_cpu={idle_meas.avg_cpu_pct:.1f}% (peak={idle_meas.peak_cpu_pct:.1f}%, "
            f"limit={max_idle_cpu_pct:.0f}%), rss={idle_meas.end_rss_mib:.1f} MiB "
            f"(peak={idle_meas.peak_rss_mib:.1f}, growth={idle_meas.rss_growth_mib:.1f}, limit={max_rss_mib:.0f} MiB)",
            flush=True,
        )
        if idle_meas.avg_cpu_pct > max_idle_cpu_pct:
            raise AssertionError(
                f"ohf-gui IDLE CPU regression: {idle_meas.avg_cpu_pct:.1f}% > {max_idle_cpu_pct:.1f}% limit"
            )
        if idle_meas.peak_rss_mib > max_rss_mib:
            raise AssertionError(
                f"ohf-gui IDLE RAM regression: {idle_meas.peak_rss_mib:.1f} MiB > {max_rss_mib:.1f} MiB limit"
            )
        if idle_meas.rss_growth_mib > max_rss_growth_mib:
            raise AssertionError(
                f"ohf-gui IDLE RSS growth regression: +{idle_meas.rss_growth_mib:.1f} MiB > {max_rss_growth_mib:.1f} MiB"
            )

        # 2. Connected ohf-gui receiving live 60 Hz OHFT waterfall + AudioMeter telemetry
        mock = MockTelemetryDaemon(fps=60)
        live_profile = f"ci_live_{os.getpid()}"
        live_cfg, live_env = _gui_config_file_for(live_profile, temp_root)
        _write_gui_profile_toml(
            live_cfg,
            temp_root / "live",
            first_run_complete=True,
            remote_api_port=mock.api_port,
            remote_telemetry_port=mock.telemetry_port,
            waterfall_fps=60,
        )
        created_cfg_files.append(live_cfg)

        print(
            f"=== ohf-gui live 60 Hz waterfall resource budget ({gui_exe.name}, "
            f"api=:{mock.api_port}, ohft=:{mock.telemetry_port}) ===",
            flush=True,
        )
        live_env["OHF_GUI_LOG_STATS"] = "1"
        live_stderr: list[str] = []
        live_adapter_ev = threading.Event()
        live_adapter_lines: list[str] = []
        live_fps_samples: list[float] = []
        live_proc = subprocess.Popen(
            [str(gui_exe), "--profile", live_profile],
            cwd=gui_exe.parent,
            env=live_env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        assert live_proc.stderr is not None
        t_err2 = threading.Thread(
            target=_drain_stderr_lines,
            args=(live_proc.stderr, live_stderr, live_adapter_ev, live_adapter_lines, live_fps_samples),
            daemon=True,
        )
        t_err2.start()
        try:
            conn_deadline = time.monotonic() + 15.0
            while time.monotonic() < conn_deadline:
                if live_proc.poll() is not None:
                    raise RuntimeError(
                        f"ohf-gui exited early with code {live_proc.returncode} (stderr={live_stderr})"
                    )
                if mock.api_connected.is_set() and mock.ohft_connected.is_set() and live_adapter_ev.is_set():
                    break
                time.sleep(0.05)
            if not (mock.api_connected.is_set() and mock.ohft_connected.is_set()):
                raise RuntimeError(
                    f"ohf-gui did not connect to mock daemon within 15s "
                    f"(api={mock.api_connected.is_set()}, ohft={mock.ohft_connected.is_set()}, stderr={live_stderr})"
                )
            frames_before = mock.frames_sent
            fps_idx_before = len(live_fps_samples)
            live_meas = sample_process_resources(live_proc, warmup_sec=warmup_sec, sample_sec=sample_sec)
            frames_during = mock.frames_sent - frames_before
            steady_fps = live_fps_samples[fps_idx_before:]
        finally:
            terminate_process(live_proc)
            mock.close()
            t_err2.join(timeout=2.0)

        for line in live_stderr:
            if "[ohf-gui] graphics adapter:" in line:
                print(f"  {line}", flush=True)
        is_software_gpu = any("software CPU" in line for line in live_adapter_lines)
        is_windows_warp = any("Microsoft Basic Render Driver" in line for line in live_adapter_lines)
        effective_live_limit = max_live_sw_cpu_pct if is_software_gpu else max_live_cpu_pct
        renderer_tag = (
            "windows-WARP"
            if is_windows_warp
            else ("software-CPU" if is_software_gpu else "hardware-GPU")
        )
        avg_render_fps = (sum(steady_fps) / len(steady_fps)) if steady_fps else 0.0
        # Allow headroom for egui multi-pass layout calls and 0.9x pacer margin while still
        # catching any runaway repaint loop (e.g. 60-500+ fps on software or unbounded on GPU).
        max_render_fps = 30.0 if is_software_gpu else 100.0
        print(
            f"ohf-gui LIVE-60Hz ({renderer_tag}) result: avg_cpu={live_meas.avg_cpu_pct:.1f}% "
            f"(peak={live_meas.peak_cpu_pct:.1f}%, limit={'n/a-WARP-spinpool' if is_windows_warp else f'{effective_live_limit:.0f}%'}), "
            f"render_fps={avg_render_fps:.1f} (limit={max_render_fps:.0f}), "
            f"rss={live_meas.end_rss_mib:.1f} MiB (peak={live_meas.peak_rss_mib:.1f}, "
            f"growth={live_meas.rss_growth_mib:.1f}, limit={max_rss_mib:.0f} MiB), "
            f"ohft_frames_streamed={frames_during}",
            flush=True,
        )
        if frames_during < 100:
            raise AssertionError(
                f"Expected >= 100 live OHFT waterfall frames during sample window, got {frames_during}"
            )
        if not steady_fps or avg_render_fps < 1.0:
            raise AssertionError(
                f"Expected live GUI frames to render during sample window, got render_fps={avg_render_fps:.1f} "
                f"(samples={steady_fps})"
            )
        if avg_render_fps > max_render_fps:
            raise AssertionError(
                f"ohf-gui LIVE ({renderer_tag}) runaway repaint rate: "
                f"{avg_render_fps:.1f} fps > {max_render_fps:.1f} fps limit"
            )
        # Note: Windows' d3d10warp.dll (Microsoft Basic Render Driver) keeps internal DX12
        # worker threads busy-spinning between periodic submits even at 5-10 FPS (while idle
        # drops to 0.0% CPU, verified above). On WARP, render_fps pacing + idle CPU + RAM/leak
        # checks catch regressions without false-failing on Microsoft's WARP thread-pool spin.
        if not is_windows_warp and live_meas.avg_cpu_pct > effective_live_limit:
            raise AssertionError(
                f"ohf-gui LIVE ({renderer_tag}) CPU regression: "
                f"{live_meas.avg_cpu_pct:.1f}% > {effective_live_limit:.1f}% limit"
            )
        if live_meas.peak_rss_mib > max_rss_mib:
            raise AssertionError(
                f"ohf-gui LIVE RAM regression: {live_meas.peak_rss_mib:.1f} MiB > {max_rss_mib:.1f} MiB limit"
            )
        if live_meas.rss_growth_mib > max_rss_growth_mib:
            raise AssertionError(
                f"ohf-gui LIVE RSS growth regression: +{live_meas.rss_growth_mib:.1f} MiB > {max_rss_growth_mib:.1f} MiB"
            )
        return idle_meas, live_meas
    finally:
        for cfg_f in created_cfg_files:
            try:
                cfg_f.unlink(missing_ok=True)
            except OSError:
                pass
        shutil.rmtree(temp_root, ignore_errors=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="CPU and RAM resource-budget regression checks")
    parser.add_argument(
        "--mode",
        choices=["daemon", "gui", "all"],
        default="daemon",
        help="Which component(s) to benchmark",
    )
    parser.add_argument("--daemon-exe", default="", help="Path to standalone ohf-daemon binary (optional)")
    parser.add_argument("--gui-exe", default="", help="Path to ohf-gui binary (required for gui/all)")
    parser.add_argument("--warmup-sec", type=float, default=4.0)
    parser.add_argument("--sample-sec", type=float, default=5.0)
    parser.add_argument("--max-daemon-cpu", type=float, default=60.0)
    parser.add_argument("--max-daemon-rss-mib", type=float, default=512.0)
    parser.add_argument("--max-gui-idle-cpu", type=float, default=20.0)
    parser.add_argument("--max-gui-live-cpu", type=float, default=50.0)
    parser.add_argument("--max-gui-live-sw-cpu", type=float, default=120.0)
    parser.add_argument("--max-gui-rss-mib", type=float, default=600.0)
    parser.add_argument("--max-rss-growth-mib", type=float, default=80.0)
    args = parser.parse_args(argv)

    test_sampler_self_check()

    if args.mode in ("daemon", "all"):
        if args.daemon_exe:
            daemon_path = Path(args.daemon_exe).resolve()
            daemon_cmd = [str(daemon_path)]
            daemon_cwd = daemon_path.parent
        else:
            daemon_cmd = [sys.executable, str(REPO_ROOT / "modem" / "ohf_daemon.py")]
            daemon_cwd = REPO_ROOT
        check_daemon_resource_budget(
            daemon_cmd=daemon_cmd,
            cwd=daemon_cwd,
            warmup_sec=args.warmup_sec,
            sample_sec=args.sample_sec,
            max_cpu_pct=args.max_daemon_cpu,
            max_rss_mib=args.max_daemon_rss_mib,
            max_rss_growth_mib=args.max_rss_growth_mib,
        )

    if args.mode in ("gui", "all"):
        if not args.gui_exe:
            raise ValueError("--gui-exe is required when --mode is 'gui' or 'all'")
        check_gui_resource_budgets(
            gui_exe=Path(args.gui_exe).resolve(),
            warmup_sec=args.warmup_sec,
            sample_sec=args.sample_sec,
            max_idle_cpu_pct=args.max_gui_idle_cpu,
            max_live_cpu_pct=args.max_gui_live_cpu,
            max_live_sw_cpu_pct=args.max_gui_live_sw_cpu,
            max_rss_mib=args.max_gui_rss_mib,
            max_rss_growth_mib=args.max_rss_growth_mib,
        )

    print("ALL RESOURCE-BUDGET CHECKS PASSED.", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
