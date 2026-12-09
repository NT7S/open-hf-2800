"""Optional managed Hamlib `rigctld` child process for `ohf-daemon --rigctld-managed`.

Starting rigctld by hand is the most common Windows setup trap: double-clicking
`rigctld.exe` silently runs Hamlib's Dummy rig (model 1, 145.000 MHz). With
`--rigctld-managed` the daemon starts rigctld itself with an explicit model, rig
path and listen port, restarts it if it dies, and stops it on shutdown. On
Windows the child is placed in a kill-on-close Job Object, so it also goes away
if the daemon is killed or crashes.
"""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import threading
import time
from typing import Callable


def find_rigctld(explicit: str = "") -> str | None:
    """Explicit path, then the bundled `hamlib/rigctld[.exe]` next to the daemon, then PATH."""
    if explicit.strip():
        p = Path(explicit.strip())
        return str(p) if p.is_file() else None
    exe_name = "rigctld.exe" if os.name == "nt" else "rigctld"
    roots = [Path(sys.executable).resolve().parent]
    if getattr(sys, "frozen", False) is False:
        roots.append(Path(__file__).resolve().parents[2])
    for root in roots:
        cand = root / "hamlib" / exe_name
        if cand.is_file():
            return str(cand)
    return shutil.which("rigctld")


def build_rigctld_args(
    exe: str, model: int, rig_path: str, listen_port: int, serial_speed: int = 0, listen_host: str = "127.0.0.1"
) -> list[str]:
    args = [exe, "-m", str(int(model))]
    if rig_path.strip():
        args += ["-r", rig_path.strip()]
    if serial_speed > 0:
        args += ["-s", str(int(serial_speed))]
    args += ["-t", str(int(listen_port)), "-T", listen_host]
    return args


def port_is_listening(host: str, port: int, timeout: float = 0.3) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def _handle_value(h: object | None) -> int | None:
    """Plain int from an int, a ctypes handle (`wintypes.HANDLE` is a c_void_p) or None.

    `int()` on a c_void_p raises, so handles must go through `.value`.
    """
    if h is None:
        return None
    if isinstance(h, int):
        return h or None
    v = getattr(h, "value", None)
    return int(v) if v else None


def _close_job_handle(job: object | None) -> None:
    if os.name != "nt" or not job:
        return
    try:
        import ctypes
        from ctypes import wintypes

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CloseHandle.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        hv = _handle_value(job)
        if hv:
            k32.CloseHandle(wintypes.HANDLE(hv))
    except Exception:
        pass


def _kill_with_parent(proc: subprocess.Popen, existing_job: object | None = None) -> object | None:
    """Windows: put `proc` in a kill-on-close Job Object owned by this process."""
    if os.name != "nt":
        return None
    try:
        import ctypes
        from ctypes import wintypes

        class BASIC(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class IO(ctypes.Structure):
            _fields_ = [(n, ctypes.c_uint64) for n in ("r", "w", "o", "rb", "wb", "ob")]

        class EXTENDED(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", BASIC),
                ("IoInfo", IO),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.CreateJobObjectW.restype = wintypes.HANDLE
        k32.CreateJobObjectW.argtypes = [ctypes.c_void_p, wintypes.LPCWSTR]
        k32.SetInformationJobObject.restype = wintypes.BOOL
        k32.SetInformationJobObject.argtypes = [wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD]
        k32.AssignProcessToJobObject.restype = wintypes.BOOL
        k32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
        k32.CloseHandle.restype = wintypes.BOOL
        k32.CloseHandle.argtypes = [wintypes.HANDLE]
        created = False
        existing = _handle_value(existing_job)
        if existing:
            job = wintypes.HANDLE(existing)
        else:
            job = k32.CreateJobObjectW(None, None)
            if not _handle_value(job):
                return None
            created = True
            info = EXTENDED()
            info.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            if not k32.SetInformationJobObject(job, 9, ctypes.byref(info), ctypes.sizeof(info)):
                k32.CloseHandle(job)
                return None
        if not k32.AssignProcessToJobObject(job, wintypes.HANDLE(int(proc._handle))):  # type: ignore[attr-defined]
            if created:
                k32.CloseHandle(job)
                return None
        return _handle_value(job)
    except Exception:
        return existing_job


class ManagedRigctld:
    """Start, supervise and stop one rigctld listening on `listen_host:listen_port`."""

    def __init__(
        self,
        exe: str,
        model: int,
        rig_path: str,
        listen_port: int,
        serial_speed: int = 0,
        listen_host: str = "127.0.0.1",
        log: Callable[[str], None] = lambda line: print(line, flush=True),
    ) -> None:
        self.args = build_rigctld_args(exe, model, rig_path, listen_port, serial_speed, listen_host)
        self.listen_host = listen_host
        self.listen_port = int(listen_port)
        self._log = log
        self._proc: subprocess.Popen | None = None
        self._job: object | None = None
        self._stopping = threading.Event()
        self._lock = threading.Lock()
        self.external = False

    def _spawn(self) -> None:
        kwargs: dict = {}
        if os.name == "nt":
            kwargs["creationflags"] = 0x0800_0000  # CREATE_NO_WINDOW
        proc = subprocess.Popen(
            self.args,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            **kwargs,
        )
        self._job = _kill_with_parent(proc, self._job)
        self._proc = proc
        threading.Thread(target=self._pump, args=(proc,), name="ohf-rigctld-log", daemon=True).start()

    def _pump(self, proc: subprocess.Popen) -> None:
        out = proc.stdout
        if out is None:
            return
        try:
            for line in out:
                line = line.rstrip()
                if line:
                    self._log(f"[rigctld] {line}")
        finally:
            try:
                out.close()
            except Exception:
                pass

    def start(self, wait_sec: float = 2.0) -> bool:
        """Start rigctld; True once it accepts connections. Reuses one that is already listening.

        Waits at most `wait_sec` (short, so the daemon reaches OHF_READY well inside ohf-gui's
        12 s ready timeout even when SmartSDR/the radio isn't up yet). If rigctld isn't listening
        by then, start-up continues: the supervisor keeps it running and CAT polling connects
        whenever it starts answering.
        """
        if port_is_listening(self.listen_host, self.listen_port):
            self.external = True
            self._log(
                f"[rigctld] Port {self.listen_port} is already in use; using the rigctld that is already running "
                "instead of starting one."
            )
            return True
        self._log("[rigctld] Starting: " + " ".join(self.args))
        with self._lock:
            if self._stopping.is_set():
                return False
            self._spawn()
        ok = self._wait_listening(wait_sec)
        if not self._stopping.is_set():
            threading.Thread(target=self._supervise, name="ohf-rigctld-supervisor", daemon=True).start()
        return ok

    def _wait_listening(self, wait_sec: float) -> bool:
        deadline = time.monotonic() + wait_sec
        while time.monotonic() < deadline and not self._stopping.is_set():
            if port_is_listening(self.listen_host, self.listen_port):
                self._log(f"[rigctld] Listening on {self.listen_host}:{self.listen_port}")
                return True
            proc = self._proc
            if proc is not None and proc.poll() is not None:
                self._log(f"[rigctld] Exited during start-up with code {proc.returncode}")
                return False
            time.sleep(0.1)
        return False

    def _supervise(self) -> None:
        backoff = 2.0
        # Monotonic time the current child was spawned; None after a failed spawn, so a spawn that
        # keeps raising OSError is never mistaken for "it ran fine for 30 s" and backs off properly.
        started: float | None = time.monotonic()
        while not self._stopping.is_set():
            proc = self._proc
            if proc is None:
                return
            if proc.poll() is None:
                self._stopping.wait(0.5)
                continue
            if started is not None and time.monotonic() - started > 30.0:
                backoff = 2.0  # it ran fine for a while; this is a fresh failure, not a crash loop
            started = None
            if self._stopping.is_set():
                return
            self._log(f"[rigctld] Exited with code {proc.returncode}; restarting in {backoff:.0f} s")
            if self._stopping.wait(backoff):
                return
            backoff = min(30.0, backoff * 2)
            with self._lock:
                if self._stopping.is_set():
                    return
                if port_is_listening(self.listen_host, self.listen_port):
                    self.external = True
                    self._log(
                        f"[rigctld] Port {self.listen_port} is now served externally; stopping managed restarts."
                    )
                    return
                try:
                    self._spawn()
                    started = time.monotonic()
                except OSError as exc:
                    self._log(f"[rigctld] Restart failed: {exc}")

    def stop(self) -> None:
        self._stopping.set()
        with self._lock:
            proc = self._proc
            job = self._job
            self._job = None
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=3)
                self._log("[rigctld] Stopped")
            _close_job_handle(job)
