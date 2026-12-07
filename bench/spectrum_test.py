#!/usr/bin/env python3
"""Test signals and trace analysis for the transmit spectrum check in docs/12-spectrum-measurement.md.

  /usr/bin/python3 bench/spectrum_test.py make                     write the test WAVs to bench/results/
  /usr/bin/python3 bench/spectrum_test.py analyze g4_20w.csv ...   report bandwidth and splatter from analyzer traces
"""

from __future__ import annotations

import argparse
import csv
from pathlib import Path
import sys
import wave

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
FS = 48000
TONE_HZ = 1500.0
SIGNALS = {"g4": ("G4", 7000), "g7": ("G7", 12000), "n3": ("N3", 1000), "g0": ("G0", 200)}


def make(seconds: float) -> None:
    sys.path[:0] = [str(ROOT / d) for d in ("sim", "bench", "modem")]
    from open_hf_l2.phy_bridge import HARQPhyModem

    phy = HARQPhyModem()
    bursts = {}
    for name, (gear, nbytes) in SIGNALS.items():
        payload = bytes(i % 251 for i in range(nbytes))
        bursts[name] = phy.encode_harq_burst(payload, gear_id=gear, callsign="NT7S", seq_num=1).usb_audio
    # The tone has the same peak level as the signals, so its power on a wattmeter is the signals' PEP
    peak = max(float(np.max(np.abs(a))) for a in bursts.values())
    bursts["tone"] = peak * np.sin(2 * np.pi * TONE_HZ * np.arange(FS) / FS)

    out = ROOT / "bench" / "results"
    out.mkdir(exist_ok=True)
    for name, audio in bursts.items():
        pcm = (np.tile(audio, int(np.ceil(seconds * FS / len(audio)))) * 32767).astype("<i2")
        path = out / f"spectrum_{name}.wav"
        with wave.open(str(path), "wb") as wf:
            wf.setnchannels(1)
            wf.setsampwidth(2)
            wf.setframerate(FS)
            wf.writeframes(pcm.tobytes())
        print(f"{path.relative_to(ROOT)}  {len(pcm) / FS:.0f} s")


def read_trace(path: Path) -> tuple[np.ndarray, np.ndarray]:
    """Read (frequency Hz, power mW) rows from an analyzer CSV, skipping header lines."""
    rows = []
    with open(path, newline="", encoding="utf-8", errors="replace") as fh:
        for row in csv.reader(fh):
            try:
                rows.append((float(row[0]), float(row[1])))
            except (ValueError, IndexError):
                continue
    if len(rows) < 100:
        raise SystemExit(f"{path}: found only {len(rows)} frequency/level rows; this CSV layout needs a different reader")
    f, dbm = np.array(sorted(rows)).T
    if f[-1] < 1e6:
        raise SystemExit(f"{path}: the first column doesn't look like a frequency in Hz (largest value {f[-1]:g})")
    return f, 10.0 ** (dbm / 10.0)


def analyze_trace_arrays(f: np.ndarray, p: np.ndarray, limit_hz: float) -> dict[str, float]:
    """Compute 26 dB bandwidth (§ 97.3(a)(8)) and adjacent-channel splatter from (freq_hz, power_mw)."""
    d = f - np.sum(f * p) / np.sum(p)
    half = limit_hz / 2
    if d[0] > -2.9 * half or d[-1] < 2.9 * half:
        raise ValueError(f"trace is too narrow; it must cover {3 * limit_hz:.0f} Hz centred on the signal")
    inside = float(p[np.abs(d) <= half].sum())
    lower, upper = (
        float(10 * np.log10(max(p[m].sum(), 1e-30) / inside))
        for m in ((d >= -3 * half) & (d < -half), (d > half) & (d <= 3 * half))
    )
    # § 97.3(a)(8): the band outside which the power is 26 dB below the power inside it
    out = 10 ** -2.6 / (1 + 10 ** -2.6)
    cdf = np.cumsum(p) / p.sum()
    bw = float(np.interp(1 - out / 2, cdf, d) - np.interp(out / 2, cdf, d))
    return {"bw_26db_hz": bw, "lower_dbc": lower, "upper_dbc": upper, "limit_hz": limit_hz}


def analyze(path: Path, limit_hz: float) -> dict[str, float]:
    f, p = read_trace(path)
    try:
        res = analyze_trace_arrays(f, p, limit_hz)
    except ValueError as exc:
        raise SystemExit(f"{path}: {exc}") from exc
    bw, lower, upper = res["bw_26db_hz"], res["lower_dbc"], res["upper_dbc"]
    print(
        f"{path.name}: 26 dB bandwidth {bw:.0f} Hz of {limit_hz:.0f} {'OK' if bw <= limit_hz else 'TOO WIDE'}"
        f" | splatter below {lower:.1f} dBc, above {upper:.1f} dBc (worst {max(lower, upper):.1f} dBc)"
    )
    return res


def is_narrow_trace_name(name: str) -> bool:
    stem = Path(name).stem.lower()
    tokens = stem.replace("-", "_").split("_")
    return any(t in {"g0", "n1", "n2", "n3"} for t in tokens)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    m = sub.add_parser("make", help="write the test WAVs")
    m.add_argument("--seconds", type=float, default=150.0, help="minimum length of each WAV (default 150)")
    a = sub.add_parser("analyze", help="analyze saved analyzer traces; narrow traces (g0/n1-n3) use 500 Hz limit")
    a.add_argument("--limit-hz", type=float, default=None, help="override bandwidth limit (default 500 for g0/n1-n3, else 2800)")
    a.add_argument("csv", type=Path, nargs="+")
    args = ap.parse_args()
    if args.cmd == "make":
        make(args.seconds)
    else:
        for path in args.csv:
            lim = args.limit_hz if args.limit_hz is not None else (500.0 if is_narrow_trace_name(path.name) else 2800.0)
            analyze(path, lim)


if __name__ == "__main__":
    main()
