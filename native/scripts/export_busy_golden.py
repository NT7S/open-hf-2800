#!/usr/bin/env python3
"""Export the channel-BUSY detector golden vector for the native Rust port (`ohf-rig` busy.rs).

Writes:
  - native/test_vectors/busy_replay_golden.json

The input signal is defined by a small generator that Python and Rust evaluate bit-identically (xorshift64*
integer PRNG, sine tables stored as f32 bit patterns, and only IEEE `+`/`*` in a fixed order; no libm at run
time). The Python detector (`open_hf_l2.busy_replay.replay`, the frozen reference) is run on it and its per-row
decisions are stored. The Rust test `busy_replay_matches_python_golden` (ohf-modemd integration tests)
regenerates the same samples, runs `ohf-modemd --busy-replay`, and compares row by row.

Rerun only when the Python detector changes on purpose:
    .venv/bin/python native/scripts/export_busy_golden.py
"""

from __future__ import annotations

import json
import math
from pathlib import Path
import struct
import sys

import numpy as np

SCRIPT_DIR = Path(__file__).resolve().parent
NATIVE_DIR = SCRIPT_DIR.parent
REPO_ROOT = NATIVE_DIR.parent
for _p in (REPO_ROOT / "sim", REPO_ROOT / "bench", REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.busy_replay import replay  # noqa: E402

FS = 48_000
DURATION_SEC = 75
SEED = 0x9E3779B97F4A7C15
EVERY_SEC = 0.25
M64 = (1 << 64) - 1
SQRT3 = 1.7320508075688772


def f32_bits(v: float) -> int:
    return struct.unpack("<I", struct.pack("<f", v))[0]


def f32_from_bits(b: int) -> float:
    return struct.unpack("<f", struct.pack("<I", b))[0]


def generate(tab1500: list[float], tab800: list[float]) -> list[float]:
    """Reference generator. The Rust test mirrors this line by line; keep both in step."""
    x_state = SEED
    out: list[float] = []

    def uniform() -> float:
        nonlocal x_state
        x = x_state
        x ^= x >> 12
        x ^= (x << 25) & M64
        x ^= x >> 27
        x_state = x
        return float(((x * 0x2545F4914F6CDD1D) & M64) >> 11) * (1.0 / 9007199254740992.0)

    for n in range(DURATION_SEC * FS):
        u = uniform()
        u = u + uniform()
        u = u + uniform()
        u = u + uniform()
        g = (u - 2.0) * SQRT3  # ~N(0, 1)
        x = 0.0056 * g  # ~-45 dBFS floor
        if 25 * FS <= n < 40 * FS:  # FT8-like 1500 Hz tone, 12 s on / 3 s off
            m = n - 25 * FS
            if m % (15 * FS) < 12 * FS:
                x = x + 0.02 * tab1500[m % 32]
        elif 40 * FS <= n < 50 * FS:  # wideband (SSB-like) bursts, 2 s on / 2 s off
            m = n - 40 * FS
            if (m // (2 * FS)) % 2 == 0:
                x = 0.0224 * g
        elif 50 * FS <= n < 60 * FS:  # static crashes: 4 ms every 0.7 s
            m = n - 50 * FS
            if m % 33_600 < 192:
                x = x + 0.12 * g
        elif 60 * FS <= n:  # keyed CW 800 Hz, 125 ms elements, 2 on / 1 off
            m = n - 60 * FS
            if (m // 6000) % 3 != 2:
                x = x + 0.015 * tab800[m % 60]
        out.append(x)
    return out


def main() -> None:
    tab1500_bits = [f32_bits(math.sin(2.0 * math.pi * k / 32.0)) for k in range(32)]
    tab800_bits = [f32_bits(math.sin(2.0 * math.pi * k / 60.0)) for k in range(60)]
    samples = generate([f32_from_bits(b) for b in tab1500_bits], [f32_from_bits(b) for b in tab800_bits])
    x = np.asarray(samples, dtype=np.float64).astype(np.float32)
    summary, rows = replay(x, FS, every_sec=EVERY_SEC)
    doc = {
        "description": "Python ChannelBusyDetector decisions on a deterministic generated signal "
        "(see native/scripts/export_busy_golden.py for the generator Rust mirrors)",
        "fs_hz": FS,
        "duration_sec": DURATION_SEC,
        "seed": SEED,
        "every_sec": EVERY_SEC,
        "sensitivity": "normal",
        "offset_db": 0.0,
        "tab1500_f32_bits": tab1500_bits,
        "tab800_f32_bits": tab800_bits,
        "samples_f32_sha256": __import__("hashlib").sha256(x.astype("<f4").tobytes()).hexdigest(),
        "summary": summary,
        "rows": rows,
    }
    out_path = NATIVE_DIR / "test_vectors" / "busy_replay_golden.json"
    out_path.write_text(json.dumps(doc, indent=1, default=lambda o: o.item() if hasattr(o, "item") else str(o)) + "\n")
    print(f"wrote {out_path} ({len(rows)} rows; busy {100 * summary['busy_share']:.1f}%, {summary['flips']} flips, "
          f"branches {summary['hot_share_by_branch']})")


if __name__ == "__main__":
    main()
