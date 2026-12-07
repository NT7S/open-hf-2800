#!/usr/bin/env python3
"""Drive a Rigol DSA815 over LAN while an Icom radio transmits test signals into a dummy load.

Used for the measurements in docs/13-spectrum-results.md. The analyzer must sit behind 60 dB of coupler and
pads (100 W reaches it as -10 dBm). Run with /usr/bin/python3 (needs numpy) from the repo root:

  dsa815_lab.py level 15%                       4 s tone, report its power (tone power = the signals' peak power)
  dsa815_lab.py set-power 45 --start 30%        find the audio level for a 45 W tone
  dsa815_lab.py measure g4_10w g4 37%           analyzer sweep(s) during a G4 transmission, saved and analyzed
  dsa815_lab.py measure tt_45w twotone 37%      same with two tones (700 + 2300 Hz), reports IMD
  dsa815_lab.py harmonics 37%                   narrow sweeps at harmonics 2..5 during a 12 s tone
  dsa815_lab.py imd tt_45w ...                  re-analyze saved two-tone traces
  dsa815_lab.py --no-tx measure idle g4 0%      sweep without keying the radio

Add --rig 705 for an IC-705 (default IC-7300). Traces go to bench/results/spectrum_lab/ (ignored by git).
"""

from __future__ import annotations

import argparse
import math
from pathlib import Path
import socket
import subprocess
import sys
import time
import wave

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "bench" / "results" / "spectrum_lab"
SIGNAL_DIR = ROOT / "bench" / "results"
FS = 48000
PEAK = 0.841  # peak level of the modem's own test bursts, so tone power = their PEP
RIGS = {
    "7300": [],
    "705": ["--device", "/dev/serial/by-id/usb-Icom_Inc._IC-705_IC-705_12007485-if00", "--addr", "0xA4"],
}
# Suggested band dial frequencies (USB-D) -> analyzer center = dial + 1500 Hz
BAND_DIALS_HZ = {
    "160m": 1_840_000.0,
    "80m": 3_581_000.0,
    "40m": 7_088_000.0,
    "30m": 10_133_000.0,
    "20m": 14_074_000.0,
    "15m": 21_085_000.0,
    "10m": 28_110_000.0,
}


class Analyzer:
    """Minimal SCPI over the DSA815's raw socket (port 5555). Avoid *OPC? after :INIT: it hangs the parser."""

    def __init__(self, host: str) -> None:
        self.sock = socket.create_connection((host, 5555), timeout=10)

    def send(self, *cmds: str) -> None:
        for c in cmds:
            self.sock.sendall(c.encode() + b"\n")

    def query(self, cmd: str, timeout: float = 10.0) -> str:
        self.sock.settimeout(timeout)
        self.send(cmd)
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = self.sock.recv(65536)
            if not chunk:
                break
            buf += chunk
        return buf.decode(errors="replace").strip()

    def setup(self, *, center: float, span: float, rbw: float, vbw: float, det: str, att: int, rlev: float) -> float:
        self.send(":INIT:CONT OFF", ":TRAC1:MODE WRIT", f":FREQ:CENT {center}", f":FREQ:SPAN {span}", f":BAND:RES {rbw}",
                  f":BAND:VID {vbw}", f":DET {det}", f":POW:ATT {att}", ":POW:GAIN OFF", f":DISP:WIN:TRAC:Y:RLEV {rlev}",
                  ":SWE:TIME:AUTO ON", ":FORM:TRAC:DATA ASC")
        time.sleep(0.5)
        err = self.query(":SYST:ERR?")
        if not err.startswith("0"):
            sys.exit(f"analyzer error: {err}")
        return float(self.query(":SWE:TIME?"))

    def trace(self) -> np.ndarray:
        raw = self.query(":TRAC:DATA? TRACE1", timeout=20)
        if raw.startswith("#"):
            raw = raw[2 + int(raw[1]):]
        return np.array([float(v) for v in raw.split(",") if v.strip()])

    def single_sweep(self, sweep_s: float) -> np.ndarray:
        self.send(":INIT")
        time.sleep(sweep_s * 1.15 + 1.5)
        return self.trace()


def write_wav(path: Path, x: np.ndarray) -> Path:
    ramp = int(0.02 * FS)
    x = x.copy()
    x[:ramp] *= np.linspace(0, 1, ramp)
    x[-ramp:] *= np.linspace(1, 0, ramp)
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(FS)
        wf.writeframes(np.round(x * 32767).astype("<i2").tobytes())
    return path


def signal_wav(name: str, seconds: float) -> Path:
    t = np.arange(int(seconds * FS)) / FS
    path = OUT / f"_tx_{name}.wav"
    if name == "tone":
        return write_wav(path, PEAK * np.sin(2 * np.pi * 1500 * t))
    if name == "twotone":
        return write_wav(path, PEAK / 2 * (np.sin(2 * np.pi * 700 * t) + np.sin(2 * np.pi * 2300 * t)))
    src = SIGNAL_DIR / f"spectrum_{name}.wav"
    if not src.exists():
        sys.exit(f"{src} is missing: run /usr/bin/python3 bench/spectrum_test.py make")
    with wave.open(str(src)) as wf:
        x = np.frombuffer(wf.readframes(int(seconds * FS)), "<i2") / 32768
    return write_wav(path, x)


def transmit(args: argparse.Namespace, wav: Path, vol: str, wait: bool = True) -> subprocess.Popen | None:
    if args.no_tx:
        return None
    cmd = ["python3", str(ROOT / "bench" / "ic7300_tx.py"), *RIGS[args.rig], "--wav", str(wav), "--sink-vol", vol]
    p = subprocess.Popen(cmd, stdout=subprocess.DEVNULL)
    if wait and p.wait() != 0:
        sys.exit("radio refused to transmit (check its screen and power supply)")
    return p


def to_watts(dbm: float, loss_db: float) -> float:
    return 10 ** ((dbm + loss_db) / 10) / 1000


def level(args: argparse.Namespace, vol: str) -> float:
    sa = Analyzer(args.host)
    sa.setup(center=args.center, span=10e3, rbw=1000, vbw=1000, det="POS", att=10, rlev=0)
    sa.send(":TRAC1:MODE MAXH", ":INIT:CONT ON")
    transmit(args, signal_wav("tone", 4), vol)
    time.sleep(0.5)
    sa.send(":INIT:CONT OFF")
    time.sleep(0.5)
    y = sa.trace()
    sa.send(":TRAC1:MODE WRIT")
    watts = to_watts(y.max(), args.loss_db)
    print(f"tone at {vol}: {y.max():.1f} dBm = {watts:.2f} W")
    return watts


def set_power(args: argparse.Namespace) -> None:
    vol = float(args.start.rstrip("%"))
    for _ in range(5):
        watts = level(args, f"{vol:.1f}%")
        if watts < 0.2:
            sys.exit("no output measured; stopping")
        err_db = 10 * math.log10(args.watts / watts)
        if abs(err_db) < 0.35:
            break
        # PipeWire's percentage is cubic, and these codecs give about 0.6 dB of power per nominal dB
        vol = min(vol * 10 ** (err_db / (0.6 * 3 * 20)), 100.0)
    print(f"use {vol:.1f}%")


def imd(path: Path, loss_db: float = 60.0) -> str:
    f, y = np.loadtxt(path, delimiter=",").T
    d = f - (f[0] + f[-1]) / 2 + 1500  # audio frequency, given a 1500 Hz analyzer centre offset

    def at(audio_hz: float) -> float:
        return y[np.abs(d - audio_hz) <= 60].max()

    tone = max(at(700), at(2300))
    return (f"{path.stem}: peak {4 * to_watts(tone, loss_db):.0f} W | IMD3 {at(-900) - tone:.1f} / {at(3900) - tone:.1f}"
            f" | IMD5 {at(-2500) - tone:.1f} / {at(5500) - tone:.1f} dB below one tone")


def verify_rig_center(args: argparse.Namespace) -> None:
    """Confirm the radio's CI-V dial frequency + 1500 Hz matches --center before transmitting."""
    if args.no_tx:
        return
    sys.path.insert(0, str(ROOT / "bench"))
    from ic7300_tx import CIVPort, DEFAULT_SERIAL

    dev = DEFAULT_SERIAL
    addr = 0x94
    if args.rig == "705":
        dev = "/dev/serial/by-id/usb-Icom_Inc._IC-705_IC-705_12007485-if00"
        addr = 0xA4
    try:
        with CIVPort(dev, rig_addr=addr) as civ:
            dial_hz = civ.read_freq_hz()
    except OSError:
        return
    if dial_hz is None:
        return
    expected_center = dial_hz + 1500.0
    if abs(expected_center - args.center) > 2000.0:
        sys.exit(
            f"rig dial is {dial_hz / 1e6:.6f} MHz (signal center {expected_center / 1e6:.6f} MHz), "
            f"but --center is {args.center / 1e6:.6f} MHz! Tune the rig or pass --center {expected_center:.0f}."
        )


def measure(args: argparse.Namespace) -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    verify_rig_center(args)
    is_narrow = args.signal in ("n3", "g0")
    span = args.span if args.span is not None else (2e3 if is_narrow else 10e3)
    rbw = args.rbw if args.rbw is not None else (10.0 if is_narrow else 30.0)
    vbw = args.vbw if args.vbw is not None else (100.0 if is_narrow else 300.0)
    sa = Analyzer(args.host)
    sweep_s = sa.setup(center=args.center, span=span, rbw=rbw, vbw=vbw, det="RMS", att=args.att, rlev=args.rlev)
    lead = 3.0
    on_air = lead + args.sweeps * (sweep_s * 1.15 + 2.0) + 3.0
    print(f"{args.name}: {args.signal} at {args.vol}, center {args.center/1e6:.6f} MHz, {on_air:.0f} s on air, {args.sweeps} x {sweep_s:.1f} s sweeps", flush=True)
    p = transmit(args, signal_wav(args.signal, on_air), args.vol, wait=False)
    try:
        time.sleep(lead + 0.3)
        sweeps = [sa.single_sweep(sweep_s) for _ in range(args.sweeps)]
        # average in power, not in dB
        y = 10 * np.log10(np.mean([10 ** (t / 10) for t in sweeps], axis=0))
    finally:
        if p is not None and p.wait() != 0:
            sys.exit("radio refused to transmit (check its screen and power supply); trace not saved")
    f = args.center + np.linspace(-span / 2, span / 2, len(y))
    csv_path = OUT / f"{args.name}.csv"
    np.savetxt(csv_path, np.c_[f, y], delimiter=",", fmt="%.2f")
    total_dbm = 10 * np.log10((10 ** (y / 10)).sum() * (span / (len(y) - 1)) / (1.065 * rbw))
    print(f"average power {total_dbm:.1f} dBm = {to_watts(total_dbm, args.loss_db):.1f} W")
    if args.signal == "twotone":
        print(imd(csv_path, args.loss_db))
    else:
        subprocess.run([sys.executable, str(ROOT / "bench" / "spectrum_test.py"), "analyze", str(csv_path)])


def harmonics(args: argparse.Namespace) -> None:
    verify_rig_center(args)
    sa = Analyzer(args.host)
    sweep_s = sa.setup(center=args.center, span=20e3, rbw=1e3, vbw=1e3, det="POS", att=args.att, rlev=0)
    centers = [n * args.center for n in range(1, 6)]

    def grab(fc: float) -> np.ndarray:
        sa.send(f":FREQ:CENT {fc}")
        time.sleep(0.3)
        return sa.single_sweep(sweep_s)

    idle = [grab(c) for c in centers[1:]]
    p = transmit(args, signal_wav("tone", 12), args.vol, wait=False)
    try:
        time.sleep(1.5)
        on = [grab(c) for c in centers]
    finally:
        if p is not None and p.wait() != 0:
            sys.exit("radio refused to transmit (check its screen and power supply)")
    fund = on[0].max()
    print(f"fundamental {fund:.1f} dBm = {to_watts(fund, args.loss_db):.0f} W")
    for n, (y, yi) in enumerate(zip(on[1:], idle), 2):
        print(f"  harmonic {n} ({centers[n - 1] / 1e6:.2f} MHz): {y.max() - fund:6.1f} dBc"
              f"  (analyzer floor there {yi.max() - fund:6.1f} dBc)")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rig", choices=sorted(RIGS), default="7300")
    ap.add_argument("--host", default="192.168.10.2", help="analyzer IP address")
    ap.add_argument("--loss-db", type=float, default=60.0, help="coupler + pad loss")
    ap.add_argument("--band", choices=sorted(BAND_DIALS_HZ), default=None, help="preset band (sets --center to dial + 1500 Hz)")
    ap.add_argument("--center", type=float, default=None, help="analyzer center = dial + 1500 Hz (default 14.0755e6)")
    ap.add_argument("--no-tx", action="store_true", help="never key the radio")
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("level").add_argument("vol")
    sp = sub.add_parser("set-power")
    sp.add_argument("watts", type=float)
    sp.add_argument("--start", default="20%")
    m = sub.add_parser("measure")
    m.add_argument("name")
    m.add_argument("signal", choices=["tone", "twotone", "g4", "g7", "n3", "g0"])
    m.add_argument("vol")
    m.add_argument("--span", type=float, default=None, help="default 10 kHz wide, 2 kHz narrow (n3/g0)")
    m.add_argument("--rbw", type=float, default=None, help="default 30 Hz wide, 10 Hz narrow (n3/g0)")
    m.add_argument("--vbw", type=float, default=None, help="default 300 Hz wide, 100 Hz narrow (n3/g0)")
    m.add_argument("--att", type=int, default=10)
    m.add_argument("--rlev", type=float, default=0)
    m.add_argument("--sweeps", type=int, default=1, help="sweeps to average (in power)")
    h = sub.add_parser("harmonics")
    h.add_argument("vol")
    h.add_argument("--att", type=int, default=10)
    i = sub.add_parser("imd")
    i.add_argument("names", nargs="+")
    args = ap.parse_args()
    if args.center is None:
        args.center = (BAND_DIALS_HZ[args.band] + 1500.0) if args.band else 14.0755e6
    if args.cmd == "level":
        verify_rig_center(args)
        level(args, args.vol)
    elif args.cmd == "set-power":
        verify_rig_center(args)
        set_power(args)
    elif args.cmd == "measure":
        measure(args)
    elif args.cmd == "harmonics":
        harmonics(args)
    else:
        for n in args.names:
            print(imd(OUT / f"{n}.csv", args.loss_db))


if __name__ == "__main__":
    main()
