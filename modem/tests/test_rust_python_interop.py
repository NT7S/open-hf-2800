#!/usr/bin/env python3
"""Live cross-stack interop test: compiled Rust `ohf-modemd` <-> Python `ohf-daemon` over UDP 48 kHz audio."""

from __future__ import annotations

import argparse
import base64
from collections import deque
import json
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import threading
import time

REPO_ROOT = Path(__file__).resolve().parents[2]
for p in (REPO_ROOT / "modem", REPO_ROOT / "bench", REPO_ROOT / "sim"):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

from open_hf_l2.api_server import L2ApiClient  # noqa: E402
from open_hf_l2.file_transfer import FILE_STREAM_ID, pack_file_stream_payload  # noqa: E402


def free_udp_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def wait_ready(proc: subprocess.Popen, label: str, timeout: float = 20.0) -> dict:
    assert proc.stdout is not None
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(f"{label} exited before OHF_READY (rc={proc.poll()})")
        s = line.strip()
        if s.startswith("OHF_READY "):
            return json.loads(s[len("OHF_READY ") :])
    raise TimeoutError(f"{label} timed out waiting for OHF_READY")


def drain_output(proc: subprocess.Popen, label: str) -> deque:
    """Keep reading a daemon's merged stdout/stderr after OHF_READY.

    Without a reader the pipe fills once the daemon has logged ~64 KiB, and the daemon then blocks on its
    next write. The last lines are kept so a failure can show what each daemon was doing.
    """
    tail: deque = deque(maxlen=200)

    def pump() -> None:
        assert proc.stdout is not None
        for line in proc.stdout:
            tail.append(line.rstrip("\n"))

    threading.Thread(target=pump, name=f"drain-{label}", daemon=True).start()
    return tail


def wait_event(client: L2ApiClient, pred, timeout: float = 15.0) -> dict:
    deadline = time.monotonic() + timeout
    seen = []
    while time.monotonic() < deadline:
        try:
            ev = client.events.get(timeout=0.2)
        except Exception:
            continue
        if pred(ev):
            return ev
        seen.append(ev.get("event"))
    raise TimeoutError(f"timed out waiting for event (saw {seen})")


def default_modemd_exe() -> Path:
    suffix = ".exe" if sys.platform == "win32" else ""
    return REPO_ROOT / "native" / "target" / "release" / f"ohf-modemd{suffix}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Live UDP audio interop test between Rust ohf-modemd and Python ohf-daemon")
    parser.add_argument("--modemd-exe", default="", help="Path to compiled ohf-modemd binary")
    args = parser.parse_args(argv)

    modemd_bin = Path(args.modemd_exe).resolve() if args.modemd_exe else default_modemd_exe()
    if not modemd_bin.is_file():
        raise FileNotFoundError(f"ohf-modemd binary not found: {modemd_bin}")

    udp_rust = free_udp_port()
    udp_py = free_udp_port()

    with tempfile.TemporaryDirectory(prefix="ohf_interop_") as tmp_s:
        tmp = Path(tmp_s)
        inbox_rust = tmp / "inbox_rust"
        inbox_py = tmp / "inbox_py"
        inbox_rust.mkdir()
        inbox_py.mkdir()

        sample_a = tmp / "from_rust.bin"
        sample_a.write_bytes(b"Rust ohf-modemd -> Python ohf-daemon Stream #2 file transfer! " * 25)
        sample_b = tmp / "from_python.bin"
        sample_b.write_bytes(b"Python ohf-daemon -> Rust ohf-modemd Stream #2 file transfer! " * 25)

        rust_proc = subprocess.Popen(
            [
                str(modemd_bin),
                "--supervised",
                "--callsign",
                "NT7S",
                "--backend",
                "udp",
                "--udp-bind",
                f"127.0.0.1:{udp_rust}",
                "--udp-peer",
                f"127.0.0.1:{udp_py}",
                "--api-port",
                "0",
                "--telemetry-port",
                "0",
                "--tnc-ctrl-port",
                "0",
                "--rx-dir",
                str(inbox_rust),
                "--no-cw-id",
                "--initial-gear",
                "G2",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )
        py_proc = subprocess.Popen(
            [
                sys.executable,
                str(REPO_ROOT / "modem" / "ohf_daemon.py"),
                "--supervised",
                "--callsign",
                "W1AW",
                "--backend",
                "udp",
                "--udp-bind",
                f"127.0.0.1:{udp_py}",
                "--udp-peer",
                f"127.0.0.1:{udp_rust}",
                "--api-port",
                "0",
                "--telemetry-port",
                "0",
                "--tnc-ctrl-port",
                "0",
                "--rx-dir",
                str(inbox_py),
                "--no-cw-id",
                "--initial-gear",
                "G2",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
        )

        tails: dict[str, deque] = {}
        try:
            r_ready = wait_ready(rust_proc, "ohf-modemd")
            p_ready = wait_ready(py_proc, "ohf-daemon")
            tails["ohf-modemd"] = drain_output(rust_proc, "ohf-modemd")
            tails["ohf-daemon"] = drain_output(py_proc, "ohf-daemon")
            print(f"[PASS] Both daemons emitted OHF_READY: rust_api=:{r_ready['api_port']} py_api=:{p_ready['api_port']}")

            c_rust = L2ApiClient("127.0.0.1", r_ready["api_port"])
            c_py = L2ApiClient("127.0.0.1", p_ready["api_port"])

            # 1. Bidirectional DGRAMs
            c_rust.send_dgram("W1AW", b"RUST->PY DGRAM", gear="G2", stream_id=1)
            ev = wait_event(c_py, lambda e: e.get("event") == "DGRAM_RX")
            assert base64.b64decode(ev["data_b64"]) == b"RUST->PY DGRAM"
            assert ev["src"] == "NT7S"

            c_py.send_dgram("NT7S", b"PY->RUST DGRAM", gear="G2", stream_id=1)
            ev = wait_event(c_rust, lambda e: e.get("event") == "DGRAM_RX")
            assert base64.b64decode(ev["data_b64"]) == b"PY->RUST DGRAM"
            assert ev["src"] == "W1AW"
            print("[PASS] Bidirectional UDP DGRAMs (Rust <-> Python)")

            # 2. Connected session (Rust initiates -> Python accepts)
            c_rust.connect_peer("W1AW", gear="G2")
            wait_event(c_rust, lambda e: e.get("event") == "STATE" and e.get("state") == "CONNECTED")
            wait_event(c_py, lambda e: e.get("event") == "STATE" and e.get("state") == "CONNECTED")
            print("[PASS] Connected session established (NT7S Rust <-> W1AW Python)")

            # 3. Stream #2 File Transfer: Rust -> Python
            p_a, _ = pack_file_stream_payload(sample_a)
            c_rust.open_stream(FILE_STREAM_ID, "file", compressible=True, urgent=False)
            c_rust.send_stream_data(FILE_STREAM_ID, p_a, fin=True)
            done_py = wait_event(c_py, lambda e: e.get("event") == "FILE_RX" and e.get("phase") == "complete", timeout=25.0)
            assert done_py["sha_ok"] is True
            assert Path(done_py["path"]).read_bytes() == sample_a.read_bytes()
            print(f"[PASS] Stream #2 file Rust -> Python verified SHA-256 ({len(sample_a.read_bytes())} B)")

            # 4. Stream #2 File Transfer: Python -> Rust
            p_b, _ = pack_file_stream_payload(sample_b)
            c_py.open_stream(FILE_STREAM_ID, "file", compressible=True, urgent=False)
            c_py.send_stream_data(FILE_STREAM_ID, p_b, fin=True)
            done_rust = wait_event(c_rust, lambda e: e.get("event") == "FILE_RX" and e.get("phase") == "complete", timeout=25.0)
            assert done_rust["sha_ok"] is True
            assert Path(done_rust["path"]).read_bytes() == sample_b.read_bytes()
            print(f"[PASS] Stream #2 file Python -> Rust verified SHA-256 ({len(sample_b.read_bytes())} B)")

            # 5. Clean disconnect
            c_rust.disconnect_peer()
            wait_event(c_rust, lambda e: e.get("event") == "STATE" and e.get("state") == "IDLE")
            wait_event(c_py, lambda e: e.get("event") == "STATE" and e.get("state") == "IDLE")
            print("[PASS] Clean DISCONNECT both sides")

            c_rust.close()
            c_py.close()
            print("ALL RUST <-> PYTHON CROSS-STACK UDP INTEROP CHECKS PASSED!")
            return 0
        except BaseException:
            for label, tail in tails.items():
                print(f"--- last {len(tail)} output lines from {label} ---", file=sys.stderr)
                for line in list(tail):
                    print(f"  {line}", file=sys.stderr)
            raise
        finally:
            for proc in (rust_proc, py_proc):
                try:
                    if proc.stdin:
                        proc.stdin.close()
                    proc.wait(timeout=5)
                except Exception:
                    proc.kill()
                    proc.wait()


if __name__ == "__main__":
    raise SystemExit(main())
