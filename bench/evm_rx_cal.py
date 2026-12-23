#!/usr/bin/env python3
"""Burst-EVM receiver calibration tool for narrow gears (docs/14 §7.4) and additional radio models (§7.2).

Captures 48 kHz mono USB audio from a receiving radio (e.g., IC-705 via PipeWire `parecord`),
decodes each burst with the modem's own `HARQPhyModem`, and prints per-burst + aggregate EVM/SNR
alongside optional DSA815 splatter & 26 dB bandwidth (`splatter - EVM` offset calibration).

Usage:
  # Automated IC-7300 TX -> IC-705 RX calibration for N3 (paired with a DSA815 trace):
  /usr/bin/python3 bench/evm_rx_cal.py run n3_100w_20m N3 \\
      --rx-source <IC705_SOURCE> --tx-rig 7300 --tx-vol 50% --bursts 5 \\
      --dsa-csv bench/results/spectrum_lab/n3_100w.csv

  # Manual TX from any other radio model (Yaesu/Kenwood/Elecraft/SDR) into IC-705 RX:
  /usr/bin/python3 bench/evm_rx_cal.py run ft710_g4_50w G4 \\
      --rx-source <IC705_SOURCE> --rx-only --seconds 15

  # Re-decode a saved 48 kHz RX WAV file:
  /usr/bin/python3 bench/evm_rx_cal.py decode bench/results/spectrum_lab/n3_100w_20m_rx.wav N3 \\
      --dsa-csv bench/results/spectrum_lab/n3_100w.csv
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import subprocess
import sys
import time
import wave

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "bench" / "results" / "spectrum_lab"
FS = 48000

for _d in ("sim", "bench", "modem"):
    _p = str(ROOT / _d)
    if _p not in sys.path:
        sys.path.insert(0, _p)

from open_hf_bench.audio_io import USB_CARRIER_HZ  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402
from open_hf_l2.rig_io import StreamingBurstDetector  # noqa: E402
from ic705_far_skirt import DEFAULT_IC705_ADDR, DEFAULT_IC705_CIV, record_audio_parecord  # noqa: E402
from spectrum_test import analyze_trace_arrays, is_narrow_trace_name, read_trace  # noqa: E402


NARROW_GEARS = frozenset({"G0", "N0", "N1", "N1H", "N2", "N2H", "N3", "N4", "N5"})
BURST_BYTES = {
    "G0": 40,
    "N0": 60,
    "N1": 80,
    "N1H": 120,
    "N2": 140,
    "N2H": 200,
    "N3": 200,
    "N4": 260,
    "N5": 360,
    "G1": 120,
    "G2": 240,
    "G3": 400,
    "G4": 640,
    "G5": 800,
    "G6": 920,
    "G7": 1000,
}


def write_wav_mono(path: Path, x: np.ndarray, fs: int = FS) -> None:
    pcm = np.clip(np.round(np.asarray(x, dtype=np.float64) * 32767.0), -32768, 32767).astype("<i2")
    with wave.open(str(path), "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(fs)
        wf.writeframes(pcm.tobytes())


def read_wav_mono(path: Path) -> tuple[np.ndarray, int]:
    with wave.open(str(path), "rb") as wf:
        fs = wf.getframerate()
        nch = wf.getnchannels()
        sw = wf.getsampwidth()
        raw = wf.readframes(wf.getnframes())
    if sw != 2:
        raise SystemExit(f"Expected 16-bit PCM WAV, got {sw*8}-bit: {path}")
    arr = np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0
    if nch > 1:
        arr = arr.reshape(-1, nch)[:, 0]
    return arr, fs


def build_burst_train(gear: str, n_bursts: int, gap_sec: float = 0.7, callsign: str = "NT7S") -> np.ndarray:
    """Build a 48 kHz mono train of `n_bursts` distinct bursts of `gear` with quiet gaps between them."""
    phy = HARQPhyModem()
    nbytes = BURST_BYTES.get(gear, 200)
    lead = np.zeros(int(0.5 * FS), dtype=np.float64)
    gap = np.zeros(int(gap_sec * FS), dtype=np.float64)
    parts = [lead]
    for i in range(n_bursts):
        payload = bytes(((i * 37 + j) % 251) for j in range(nbytes))
        tx = phy.encode_harq_burst(payload, gear_id=gear, callsign=callsign, seq_num=(i + 1) & 0xFFFF, rv=0)
        parts.append(tx.usb_audio)
        parts.append(gap)
    return np.concatenate(parts)


def decode_bursts_from_audio(
    audio: np.ndarray,
    *,
    gear: str,
    fs: int = FS,
    carrier_hz: float = USB_CARRIER_HZ,
) -> list[dict[str, object]]:
    """Run the real sliding-window BurstDetector + HARQPhyModem on captured USB audio."""
    is_narrow = gear in NARROW_GEARS
    phy = HARQPhyModem()
    det = StreamingBurstDetector(
        fs_audio=fs,
        carrier_hz=carrier_hz,
        enable_wide=not is_narrow,
        enable_narrow=is_narrow,
        enable_busy_detector=False,
    )
    step = int(0.05 * fs)
    pkts = []
    # Pad trailing silence so the final burst always flushes
    padded = np.concatenate([audio, np.zeros(int(1.0 * fs), dtype=np.float64)])
    for off in range(0, len(padded), step):
        pkts.extend(det.push(padded[off : off + step]))

    decoded: list[dict[str, object]] = []
    for idx, pkt in enumerate(pkts, 1):
        rx = phy.decode_harq_usb_audio(
            pkt.samples,
            fs_audio=pkt.fs_hz,
            carrier_hz=pkt.carrier_hz,
            mode="narrow" if is_narrow else "wide",
        )
        decoded.append(
            {
                "burst": idx,
                "gear": rx.header.gear_id if rx.header is not None else "?",
                "seq": rx.header.seq_num if rx.header is not None else None,
                "header_ok": bool(rx.header_ok),
                "payload_ok": bool(rx.payload_ok),
                "est_snr_db": round(float(rx.est_snr_db), 2),
                "evm_db": round(float(rx.evm_db), 2),
                "cfo_hz": round(float(rx.total_cfo_hz), 2),
                "hum_hz": round(float(rx.hum_freq_hz), 1) if getattr(rx, "hum_cancelled", False) else 0.0,
            }
        )
    return decoded


def print_summary(
    name: str,
    gear: str,
    rows: list[dict[str, object]],
    *,
    rx_peak: float,
    dsa_csv: Path | None = None,
) -> dict[str, object]:
    print(f"\n=== EVM RX Calibration: {name} ({gear}) | RX audio peak={rx_peak:.3f} ===")
    if rx_peak >= 0.90:
        print("  [WARN] RX audio CLIPPED (>=0.90)! Lower RX AF/USB level or add attenuation.")
    elif rx_peak < 0.02:
        print("  [WARN] RX audio very quiet (<0.02)! Increase RX AF/USB level or remove excess pad.")
    for r in rows:
        hum = f" hum={r['hum_hz']:.0f}Hz" if r["hum_hz"] else ""
        print(
            f"  #{r['burst']:02d} gear={r['gear']:>2s} hdr={'OK' if r['header_ok'] else 'NO'} "
            f"crc={'PASS' if r['payload_ok'] else 'FAIL'} | "
            f"SNR={r['est_snr_db']:+6.2f} dB | EVM={r['evm_db']:+6.2f} dB | CFO={r['cfo_hz']:+6.1f} Hz{hum}"
        )

    good = [r for r in rows if r["payload_ok"] and r["gear"] == gear]
    summary: dict[str, object] = {
        "name": name,
        "gear": gear,
        "rx_peak": round(rx_peak, 4),
        "detected": len(rows),
        "passed": len(good),
        "bursts": rows,
    }
    if not good:
        print("  No valid bursts decoded.")
        return summary

    evms = np.array([float(r["evm_db"]) for r in good], dtype=np.float64)
    snrs = np.array([float(r["est_snr_db"]) for r in good], dtype=np.float64)
    med_evm = float(np.median(evms))
    summary.update(
        {
            "evm_median_db": round(med_evm, 2),
            "evm_mean_db": round(float(np.mean(evms)), 2),
            "evm_min_db": round(float(np.min(evms)), 2),
            "evm_max_db": round(float(np.max(evms)), 2),
            "evm_std_db": round(float(np.std(evms)), 2),
            "snr_median_db": round(float(np.median(snrs)), 2),
        }
    )
    print(
        f"  Summary ({len(good)}/{len(rows)} OK): "
        f"EVM median={med_evm:+.2f} dB (range {evms.min():+.2f}..{evms.max():+.2f}, std={evms.std():.2f}) | "
        f"SNR median={np.median(snrs):+.2f} dB"
    )

    if dsa_csv is not None:
        f, p = read_trace(dsa_csv)
        lim = 500.0 if (gear in NARROW_GEARS or is_narrow_trace_name(dsa_csv.name)) else 2800.0
        st = analyze_trace_arrays(f, p, lim)
        worst_splatter = max(st["lower_dbc"], st["upper_dbc"])
        gap = worst_splatter - med_evm
        summary["dsa_csv"] = str(dsa_csv)
        summary["bw_26db_hz"] = round(st["bw_26db_hz"], 1)
        summary["splatter_worst_dbc"] = round(worst_splatter, 2)
        summary["splatter_minus_evm_db"] = round(gap, 2)
        print(
            f"  DSA815 ({dsa_csv.name}): 26 dB BW = {st['bw_26db_hz']:.0f} Hz (limit {lim:.0f}) | "
            f"worst splatter = {worst_splatter:.1f} dBc | Splatter - EVM = {gap:+.2f} dB"
        )
    return summary


def cmd_run(args: argparse.Namespace) -> None:
    if not args.rx_source:
        sys.exit("pass --rx-source <PipeWire source> (run `ic705_far_skirt.py list-sources` to find it)")
    OUT.mkdir(parents=True, exist_ok=True)
    gear = args.gear.upper()

    if args.rx_only:
        print(f"[RX-ONLY] Capturing {args.seconds:.1f} s from {args.rx_source} for {gear} bursts...", flush=True)
        audio = record_audio_parecord(args.rx_source, args.seconds)
    else:
        train = build_burst_train(gear, args.bursts, gap_sec=args.gap_sec, callsign=args.callsign)
        tx_wav = OUT / f"_tx_evm_{gear.lower()}.wav"
        write_wav_mono(tx_wav, train)
        dur = len(train) / FS
        cap_sec = dur + 2.5
        print(
            f"[AUTO] Transmitting {args.bursts} x {gear} bursts ({dur:.1f} s) on rig {args.tx_rig} "
            f"at {args.tx_vol}, capturing {cap_sec:.1f} s on {args.rx_source}...",
            flush=True,
        )
        cmd = [sys.executable, str(ROOT / "bench" / "ic7300_tx.py"), "--wav", str(tx_wav), "--sink-vol", args.tx_vol]
        if args.tx_rig == "705":
            cmd.extend(["--device", DEFAULT_IC705_CIV, "--addr", hex(DEFAULT_IC705_ADDR)])
        tx_proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL)
        try:
            audio = record_audio_parecord(args.rx_source, cap_sec)
        finally:
            if tx_proc.wait() != 0:
                sys.exit("TX radio refused to transmit")

    wav_path = OUT / f"{args.name}_rx.wav"
    write_wav_mono(wav_path, audio)
    rows = decode_bursts_from_audio(audio, gear=gear)
    summary = print_summary(
        args.name,
        gear,
        rows,
        rx_peak=float(np.max(np.abs(audio))) if len(audio) else 0.0,
        dsa_csv=args.dsa_csv,
    )
    summary["utc"] = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    summary["wav"] = str(wav_path.relative_to(ROOT))
    json_path = OUT / f"{args.name}_evm.json"
    json_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    print(f"  Saved {wav_path.relative_to(ROOT)} and {json_path.relative_to(ROOT)}")


def cmd_decode(args: argparse.Namespace) -> None:
    gear = args.gear.upper()
    audio, fs = read_wav_mono(args.wav)
    rows = decode_bursts_from_audio(audio, gear=gear, fs=fs)
    print_summary(
        args.wav.stem,
        gear,
        rows,
        rx_peak=float(np.max(np.abs(audio))) if len(audio) else 0.0,
        dsa_csv=args.dsa_csv,
    )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    r = sub.add_parser("run", help="record RX audio (and optionally transmit bursts) to measure EVM")
    r.add_argument("name", help="run label (saved in bench/results/spectrum_lab/)")
    r.add_argument("gear", choices=sorted(BURST_BYTES))
    r.add_argument("--rx-source", default="", help="PipeWire RX audio source")
    r.add_argument("--tx-rig", choices=["7300", "705"], default="7300")
    r.add_argument("--tx-vol", default="50%", help="TX PipeWire sink volume")
    r.add_argument("--bursts", type=int, default=5, help="number of bursts to transmit (default 5)")
    r.add_argument("--gap-sec", type=float, default=0.7, help="quiet gap between bursts (default 0.7 s)")
    r.add_argument("--callsign", default="NT7S")
    r.add_argument("--rx-only", action="store_true", help="do not key TX rig; capture for --seconds while transmitting manually")
    r.add_argument("--seconds", type=float, default=15.0, help="capture length in --rx-only mode")
    r.add_argument("--dsa-csv", type=Path, default=None, help="optional DSA815 CSV to compute Splatter - EVM")

    d = sub.add_parser("decode", help="decode a saved 48 kHz RX WAV file and report EVM")
    d.add_argument("wav", type=Path)
    d.add_argument("gear", choices=sorted(BURST_BYTES))
    d.add_argument("--dsa-csv", type=Path, default=None)

    args = ap.parse_args()
    if args.cmd == "run":
        cmd_run(args)
    else:
        cmd_decode(args)


if __name__ == "__main__":
    main()
