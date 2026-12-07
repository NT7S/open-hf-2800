#!/usr/bin/env python3
"""Stepped direct-sampling receiver far-out skirt & spurious check using an IC-705 (docs/14 §7.1).

The DSA815's own phase noise (~-78 dBc/Hz) masks transmitter emissions beyond about +/-4 kHz.
An IC-705 in USB-D with AGC OFF has ~50-60 dB lower reciprocal-mixing phase noise, so stepping it
across +/-3 to +/-30 kHz while the IC-7300 transmits into a dummy load measures both:
  1. Far-out broadband/IMD power beyond +/-5 kHz (for the 26 dB bandwidth budget, § 97.3(a)(8))
  2. Emissions beyond +/-10 kHz in the ITU-R SM.1539 spurious domain (§ 97.307(d), -43 dBc limit)

Zero pip dependencies beyond numpy (uses PipeWire `parecord` + CI-V via bench/ic7300_tx.py).
NEVER keys the IC-705; restores its original frequency and ATT on exit.

Typical workflow (IC-7300 -> 20 dB coupler -> dummy load, 60-80 dB pads -> IC-705):
  1. Put IC-705 in USB-D, AGC OFF, Preamp OFF, NR/NB/Notch OFF, filter 2.8-3.0 kHz, fixed RF gain.
  2. Find the IC-705 PipeWire source name:
       /usr/bin/python3 bench/ic705_far_skirt.py list-sources
  3. Verify AGC is truly OFF and calibrate the IC-705 internal 20 dB ATT step:
       /usr/bin/python3 bench/ic705_far_skirt.py cal-att --rx-source <SOURCE> --tx-vol 50%
  4. Run a pure-tone floor check (measures the IC-705's own reciprocal-mixing floor):
       /usr/bin/python3 bench/ic705_far_skirt.py sweep tone_floor tone 50% --rx-source <SOURCE> --att-step-db 20.0
  5. Run the G4 far-out sweep at 100 W PEP (and 45 W PEP):
       /usr/bin/python3 bench/ic705_far_skirt.py sweep g4_100w_20m g4 50% --rx-source <SOURCE> --att-step-db 20.0
  6. Combine with the DSA815 +/-5 kHz trace for the full +/-30 kHz 26 dB bandwidth:
       /usr/bin/python3 bench/ic705_far_skirt.py analyze bench/results/spectrum_lab/g4_100w_20m_skirt.json \\
         --dsa-csv bench/results/spectrum_lab/g4_100w.csv
"""

from __future__ import annotations

import argparse
import csv
from datetime import datetime, timezone
import json
import math
from pathlib import Path
import subprocess
import sys
import time
from typing import Any

import numpy as np

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "bench" / "results" / "spectrum_lab"
FS = 48000

DEFAULT_IC705_CIV = "/dev/serial/by-id/usb-Icom_Inc._IC-705_IC-705_12007485-if00"
DEFAULT_IC705_ADDR = 0xA4
DEFAULT_OFFSETS_HZ = (
    0,
    -3000, 3000,
    -4000, 4000,
    -5000, 5000,
    -7000, 7000,
    -10000, 10000,
    -15000, 15000,
    -20000, 20000,
    -30000, 30000,
)

sys.path.insert(0, str(ROOT / "bench"))
from ic7300_tx import CIVPort, DEFAULT_SERIAL as DEFAULT_IC7300_CIV  # noqa: E402
from dsa815_lab import BAND_DIALS_HZ, signal_wav  # noqa: E402
from spectrum_test import read_trace  # noqa: E402


def list_sources() -> None:
    print("=== PipeWire / PulseAudio Sources (RX inputs) ===")
    subprocess.run(["pactl", "list", "short", "sources"], check=False)
    print("\n=== PipeWire / PulseAudio Sinks (TX outputs) ===")
    subprocess.run(["pactl", "list", "short", "sinks"], check=False)
    print("\n=== Serial Devices (/dev/serial/by-id) ===")
    by_id = Path("/dev/serial/by-id")
    if by_id.exists():
        for p in sorted(by_id.iterdir()):
            print(f"  {p}")
    else:
        print("  (none found)")


def record_audio_parecord(source: str, seconds: float, fs: int = FS) -> np.ndarray:
    """Capture `seconds` of 48 kHz mono float64 audio (-1..+1) from PipeWire via `parecord`."""
    n_samples = int(round(seconds * fs))
    n_bytes = n_samples * 2
    cmd = [
        "parecord",
        f"--device={source}",
        "--raw",
        "--format=s16le",
        f"--rate={fs}",
        "--channels=1",
    ]
    proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    assert proc.stdout is not None
    chunks: list[bytes] = []
    got = 0
    try:
        while got < n_bytes:
            blk = proc.stdout.read(min(16384, n_bytes - got))
            if not blk:
                break
            chunks.append(blk)
            got += len(blk)
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2.0)
    raw = b"".join(chunks)[:n_bytes]
    if len(raw) < n_bytes // 2:
        err = proc.stderr.read().decode(errors="replace") if proc.stderr else ""
        raise SystemExit(f"parecord captured too few bytes ({len(raw)}/{n_bytes}) from {source}: {err.strip()}")
    return np.frombuffer(raw, dtype="<i2").astype(np.float64) / 32768.0


def welch_psd_one_sided(x: np.ndarray, fs: int = FS, nfft: int = 4096) -> tuple[np.ndarray, np.ndarray]:
    """One-sided Welch PSD in linear power/Hz (normalized so sum(psd * df) == mean(x^2))."""
    x = np.asarray(x, dtype=np.float64)
    x = x - np.mean(x)
    step = nfft // 2
    if len(x) < nfft:
        x = np.pad(x, (0, nfft - len(x)))
    win = np.hanning(nfft)
    win_pow = float(np.sum(win ** 2))
    acc = np.zeros(nfft // 2 + 1, dtype=np.float64)
    n_seg = 0
    for start in range(0, len(x) - nfft + 1, step):
        seg = x[start : start + nfft] * win
        spec = np.fft.rfft(seg)
        p = (np.abs(spec) ** 2) / (fs * win_pow)
        if nfft % 2 == 0:
            p[1:-1] *= 2.0
        else:
            p[1:] *= 2.0
        acc += p
        n_seg += 1
    psd = acc / max(1, n_seg)
    freqs = np.fft.rfftfreq(nfft, d=1.0 / fs)
    return freqs, psd


def measure_audio_window(
    x: np.ndarray,
    *,
    f_lo_hz: float,
    f_hi_hz: float,
    fs: int = FS,
    nfft: int = 4096,
    spur_bucket_hz: float = 100.0,
) -> dict[str, float]:
    """Compute integrated band power, PSD (dBFS/Hz), worst narrow spur power, and peak level."""
    peak = float(np.max(np.abs(x))) if len(x) else 0.0
    freqs, psd = welch_psd_one_sided(x, fs=fs, nfft=nfft)
    df = float(freqs[1] - freqs[0])
    mask = (freqs >= f_lo_hz) & (freqs <= f_hi_hz)
    p_band = float(np.sum(psd[mask]) * df)
    bw = float(np.sum(mask) * df)
    psd_mean = p_band / max(bw, 1.0)

    # Worst narrowband peak (rolling sum over `spur_bucket_hz` to capture discrete spurs cleanly)
    k = max(1, int(round(spur_bucket_hz / df)))
    sub = psd[mask]
    if len(sub) >= k:
        c = np.cumsum(np.insert(sub, 0, 0.0))
        bucket_p = (c[k:] - c[:-k]) * df
        idx_max = int(np.argmax(bucket_p))
        spur_p = float(bucket_p[idx_max])
        spur_audio_hz = float(freqs[mask][idx_max] + 0.5 * k * df)
    else:
        spur_p = p_band
        spur_audio_hz = 0.5 * (f_lo_hz + f_hi_hz)

    eps = 1e-30
    return {
        "peak": peak,
        "bw_hz": bw,
        "band_power_dbfs": 10.0 * math.log10(max(p_band, eps)),
        "psd_dbfs_hz": 10.0 * math.log10(max(psd_mean, eps)),
        "spur_power_dbfs": 10.0 * math.log10(max(spur_p, eps)),
        "spur_audio_hz": spur_audio_hz,
    }


def start_tx(tx_rig: str, sig: str, seconds: float, vol: str, no_tx: bool) -> subprocess.Popen | None:
    if no_tx:
        return None
    OUT.mkdir(parents=True, exist_ok=True)
    wav = signal_wav(sig, seconds)
    cmd = [sys.executable, str(ROOT / "bench" / "ic7300_tx.py"), "--wav", str(wav), "--sink-vol", vol]
    if tx_rig == "705":
        cmd.extend(["--device", DEFAULT_IC705_CIV, "--addr", hex(DEFAULT_IC705_ADDR)])
    return subprocess.Popen(cmd, stdout=subprocess.DEVNULL)


def cmd_cal_att(args: argparse.Namespace) -> None:
    """Measure the IC-705's actual ATT step and RFG gain ladder on a steady tone and verify AGC is OFF."""
    if not args.rx_source:
        sys.exit("pass --rx-source <PipeWire source> (run `ic705_far_skirt.py list-sources` to find it)")
    with CIVPort(args.rx_civ, baud=args.rx_baud, rig_addr=args.rx_addr) as rx_civ:
        orig_freq = rx_civ.read_freq_hz()
        orig_att = rx_civ.read_att_db()
        orig_rfg = rx_civ.read_rfg()
        mode_str, data_on = rx_civ.read_mode()
        if orig_freq is None:
            sys.exit(f"No CI-V response from IC-705 on {args.rx_civ} (addr 0x{args.rx_addr:02X})")
        print(
            f"[IC-705] {orig_freq/1e6:.6f} MHz | Mode: {mode_str}{'-D' if data_on else ''} | "
            f"ATT: {orig_att} dB | RFG: {orig_rfg}"
        )
        try:
            dial_hz = int(round(args.dial_hz)) if args.dial_hz else orig_freq
            rx_civ.set_freq_hz(dial_hz)
            rx_civ.set_rfg(args.rfg)
            tx_proc = start_tx(args.tx_rig, "tone", 10.0, args.tx_vol, args.no_tx)
            try:
                time.sleep(2.0)
                rx_civ.set_att_db(20)
                time.sleep(0.35)
                x20 = record_audio_parecord(args.rx_source, 2.0)
                m20 = measure_audio_window(x20, f_lo_hz=1200.0, f_hi_hz=1800.0)

                rx_civ.set_att_db(0)
                time.sleep(0.35)
                x0 = record_audio_parecord(args.rx_source, 2.0)
                m0 = measure_audio_window(x0, f_lo_hz=1200.0, f_hi_hz=1800.0)
            finally:
                if tx_proc is not None:
                    tx_proc.wait()
        finally:
            rx_civ.set_freq_hz(orig_freq)
            if orig_att is not None:
                rx_civ.set_att_db(orig_att)
            if orig_rfg is not None:
                rx_civ.set_rfg(orig_rfg)

    step_db = m0["band_power_dbfs"] - m20["band_power_dbfs"]
    print(f"  RFG={args.rfg}, ATT=20 dB: tone={m20['band_power_dbfs']:+6.2f} dBFS  peak={m20['peak']:.3f}")
    print(f"  RFG={args.rfg}, ATT= 0 dB: tone={m0['band_power_dbfs']:+6.2f} dBFS  peak={m0['peak']:.3f}")
    print(f"  Measured ATT step: {step_db:.2f} dB")
    if m0["peak"] >= 0.90:
        print("  [WARN] Audio CLIPPED at ATT=0 dB! Lower --rfg or --tx-vol and re-run cal-att.")
    elif step_db < 15.0:
        print("  [WARN] Step is much smaller than 20 dB — IC-705 AGC is probably ON! Set AGC OFF before sweeping.")
    else:
        print(f"  [OK] AGC appears OFF. Measured ATT step = {step_db:.2f} dB.")


def cmd_sweep(args: argparse.Namespace) -> None:
    if not args.rx_source:
        sys.exit("pass --rx-source <PipeWire source> (run `ic705_far_skirt.py list-sources` to find it)")
    OUT.mkdir(parents=True, exist_ok=True)
    offsets = [int(round(float(s))) for s in args.offsets.split(",") if s.strip()]
    if 0 not in offsets:
        offsets = [0] + offsets

    # Verify TX rig frequency if connected
    tx_dial_hz: int | None = None
    if not args.no_tx and args.tx_rig == "7300":
        try:
            with CIVPort(DEFAULT_IC7300_CIV, rig_addr=0x94) as tx_civ:
                tx_dial_hz = tx_civ.read_freq_hz()
        except OSError:
            pass

    with CIVPort(args.rx_civ, baud=args.rx_baud, rig_addr=args.rx_addr) as rx_civ:
        orig_freq = rx_civ.read_freq_hz()
        orig_att = rx_civ.read_att_db()
        orig_rfg = rx_civ.read_rfg()
        mode_str, data_on = rx_civ.read_mode()
        if orig_freq is None:
            sys.exit(f"No CI-V response from IC-705 on {args.rx_civ} (addr 0x{args.rx_addr:02X})")
        dial_hz = int(round(args.dial_hz)) if args.dial_hz else (tx_dial_hz or orig_freq)
        if tx_dial_hz is not None and abs(tx_dial_hz - dial_hz) > 500:
            sys.exit(
                f"IC-7300 dial is {tx_dial_hz/1e6:.6f} MHz, but sweep dial is {dial_hz/1e6:.6f} MHz! "
                "Tune IC-7300 or pass --dial-hz to match."
            )
        print(
            f"[IC-705] Dial={dial_hz/1e6:.6f} MHz (signal center {(dial_hz+1500)/1e6:.6f} MHz) | "
            f"Mode={mode_str}{'-D' if data_on else ''} | Offsets={len(offsets)} pts",
            flush=True,
        )

        # Tiered RFG/ATT groups:
        #   near: on-channel + inner offsets at low RFG (unclipped on 100 W carrier)
        #   far : outer offsets at high RFG (maximum sensitivity, receiver noise cleanly above USB codec floor)
        # An explicit gain offset `rfg_far_gain_db` (+ optional ATT step) maps every group back to the
        # near reference scale. If `rfg_near == rfg_far`, only ATT switching is used.
        near_rfg = args.rfg_near
        mid_rfg = args.rfg_mid
        far_rfg = args.rfg_far
        near_att = args.att_near
        far_att = args.att_far
        groups: list[tuple[str, int, int, float, list[int]]] = []
        if mid_rfg is not None:
            near = [o for o in offsets if abs(o) < args.att_switch_hz]
            mid = [o for o in offsets if args.att_switch_hz <= abs(o) < args.far_switch_hz]
            far = [o for o in offsets if abs(o) >= args.far_switch_hz]
            if near:
                groups.append(("near", near_att, near_rfg, 0.0, near))
            if mid:
                groups.append(("mid", near_att, mid_rfg, -args.rfg_mid_step_db, mid))
            if far:
                att_gain = (near_att - far_att) * (args.att_step_db / 20.0) if near_att != far_att else 0.0
                gain_above_near = args.rfg_step_db + att_gain - args.far_ext_pad_delta_db
                groups.append(("far", far_att, far_rfg, -gain_above_near, far))
        else:
            near = [o for o in offsets if abs(o) < args.att_switch_hz]
            far = [o for o in offsets if abs(o) >= args.att_switch_hz]
            if near:
                groups.append(("near", near_att, near_rfg, 0.0, near))
            if far:
                att_gain = (near_att - far_att) * (args.att_step_db / 20.0) if near_att != far_att else 0.0
                gain_above_near = args.rfg_step_db + att_gain - args.far_ext_pad_delta_db
                groups.append(("far", far_att, far_rfg, -gain_above_near, far))

        results: list[dict[str, Any]] = []
        f_lo = 1500.0 - 0.5 * args.bw_hz
        f_hi = 1500.0 + 0.5 * args.bw_hz

        try:
            for gname, att_db, rfg_val, comp_db, grp_offsets in groups:
                if gname == "far" and args.pause_for_pad:
                    input(
                        f"\n[PAUSE] Ready for far-out group ({len(grp_offsets)} offsets, ATT={att_db} dB, RFG={rfg_val}). "
                        "Adjust external pads if desired, then press Enter to continue..."
                    )
                rx_civ.set_att_db(att_db)
                rx_civ.set_rfg(rfg_val)
                time.sleep(0.25)

                # 1. TX-OFF noise floor baseline at each offset in this group
                print(
                    f"[{gname}] Measuring TX-OFF receiver floor ({len(grp_offsets)} offsets, "
                    f"ATT={att_db} dB, RFG={rfg_val})...",
                    flush=True,
                )
                floors: dict[int, dict[str, float]] = {}
                for off in grp_offsets:
                    rx_civ.set_freq_hz(dial_hz + off)
                    time.sleep(args.settle_sec)
                    xf = record_audio_parecord(args.rx_source, args.floor_sec)
                    lo, hi = (150.0, 2850.0) if off == 0 else (f_lo, f_hi)
                    floors[off] = measure_audio_window(xf, f_lo_hz=lo, f_hi_hz=hi)

                # 2. Single continuous TX run stepping through this group's offsets
                lead = 2.5
                # Include ~1.2 s/pt for CI-V + parecord startup/teardown so TX never ends before the final offset
                per_pt = args.settle_sec + args.meas_sec + 1.2
                tx_sec = lead + len(grp_offsets) * per_pt + 4.0
                print(
                    f"[{gname}] Transmitting {args.signal} at {args.tx_vol} for {tx_sec:.0f} s "
                    f"({len(grp_offsets)} offsets, ATT={att_db} dB, RFG={rfg_val})...",
                    flush=True,
                )
                tx_proc = start_tx(args.tx_rig, args.signal, tx_sec, args.tx_vol, args.no_tx)
                try:
                    time.sleep(lead)
                    for off in grp_offsets:
                        if tx_proc is not None and tx_proc.poll() is not None:
                            raise RuntimeError(f"TX ended early before offset {off:+d} Hz!")
                        rx_civ.set_freq_hz(dial_hz + off)
                        time.sleep(args.settle_sec)
                        xm = record_audio_parecord(args.rx_source, args.meas_sec)
                        if tx_proc is not None and tx_proc.poll() is not None:
                            raise RuntimeError(f"TX ended during capture at offset {off:+d} Hz!")
                        lo, hi = (150.0, 2850.0) if off == 0 else (f_lo, f_hi)
                        meas = measure_audio_window(xm, f_lo_hz=lo, f_hi_hz=hi)
                        flr = floors[off]
                        row = {
                            "offset_hz": off,
                            "group": gname,
                            "rx_att_db": att_db,
                            "rx_rfg": rfg_val,
                            "comp_db": comp_db,
                            "bw_hz": meas["bw_hz"],
                            "peak": meas["peak"],
                            "clipped": meas["peak"] >= 0.90,
                            "band_power_dbfs": meas["band_power_dbfs"],
                            "psd_dbfs_hz": meas["psd_dbfs_hz"],
                            "spur_power_dbfs": meas["spur_power_dbfs"],
                            "spur_audio_hz": meas["spur_audio_hz"],
                            "floor_band_dbfs": flr["band_power_dbfs"],
                            "floor_psd_dbfs_hz": flr["psd_dbfs_hz"],
                            "snr_above_floor_db": meas["band_power_dbfs"] - flr["band_power_dbfs"],
                        }
                        results.append(row)
                        clip_flag = " [CLIP!]" if row["clipped"] else ""
                        print(
                            f"  {off:+7d} Hz | band={meas['band_power_dbfs']:+6.1f} dBFS "
                            f"(+{row['snr_above_floor_db']:4.1f} dB over floor) | "
                            f"peak={meas['peak']:.3f}{clip_flag}",
                            flush=True,
                        )
                finally:
                    if tx_proc is not None and tx_proc.wait() != 0:
                        sys.exit("TX radio refused to transmit; sweep aborted without saving")
        finally:
            rx_civ.set_freq_hz(orig_freq)
            if orig_att is not None:
                rx_civ.set_att_db(orig_att)
            if orig_rfg is not None:
                rx_civ.set_rfg(orig_rfg)

    # Normalize relative to on-channel (offset == 0) total signal power
    ref_rows = [r for r in results if r["offset_hz"] == 0]
    if not ref_rows:
        sys.exit("Missing 0 Hz reference offset")
    ref = ref_rows[0]
    ref_total_dbfs = ref["band_power_dbfs"] + ref["comp_db"]

    for r in results:
        r["psd_dbc_hz"] = (r["psd_dbfs_hz"] + r["comp_db"]) - ref_total_dbfs
        r["chan_2800_dbc"] = r["psd_dbc_hz"] + 10.0 * math.log10(2800.0)
        r["spur_dbc"] = (r["spur_power_dbfs"] + r["comp_db"]) - ref_total_dbfs
        r["floor_dbc_hz"] = (r["floor_psd_dbfs_hz"] + r["comp_db"]) - ref_total_dbfs
        # Floor-subtracted estimate when > 1.5 dB above RX floor (otherwise upper bound = measured)
        if r["snr_above_floor_db"] > 1.5:
            p_net = max(10.0 ** (r["psd_dbc_hz"] / 10.0) - 10.0 ** (r["floor_dbc_hz"] / 10.0), 1e-30)
            r["net_psd_dbc_hz"] = 10.0 * math.log10(p_net)
            r["floor_limited"] = False
        else:
            r["net_psd_dbc_hz"] = r["psd_dbc_hz"]
            r["floor_limited"] = True

    results.sort(key=lambda r: r["offset_hz"])
    payload = {
        "utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "name": args.name,
        "signal": args.signal,
        "tx_rig": args.tx_rig,
        "tx_vol": args.tx_vol,
        "dial_hz": dial_hz,
        "signal_center_hz": dial_hz + 1500.0,
        "rx_source": args.rx_source,
        "bw_hz": args.bw_hz,
        "att_step_db": args.att_step_db,
        "ref_total_dbfs": ref_total_dbfs,
        "points": results,
    }
    json_path = OUT / f"{args.name}_skirt.json"
    csv_path = OUT / f"{args.name}_skirt.csv"
    json_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    with open(csv_path, "w", newline="", encoding="utf-8") as fh:
        w = csv.writer(fh)
        w.writerow(
            [
                "offset_hz",
                "psd_dbc_hz",
                "net_psd_dbc_hz",
                "chan_2800_dbc",
                "spur_dbc",
                "floor_dbc_hz",
                "snr_above_floor_db",
                "floor_limited",
                "clipped",
            ]
        )
        for r in results:
            w.writerow(
                [
                    r["offset_hz"],
                    f"{r['psd_dbc_hz']:.2f}",
                    f"{r['net_psd_dbc_hz']:.2f}",
                    f"{r['chan_2800_dbc']:.2f}",
                    f"{r['spur_dbc']:.2f}",
                    f"{r['floor_dbc_hz']:.2f}",
                    f"{r['snr_above_floor_db']:.2f}",
                    int(r["floor_limited"]),
                    int(r["clipped"]),
                ]
            )
    print(f"\nSaved {json_path.relative_to(ROOT)} and {csv_path.relative_to(ROOT)}")
    summarize_skirt(payload, dsa_csv=args.dsa_csv)


def summarize_skirt(payload: dict[str, Any], dsa_csv: Path | None = None) -> None:
    pts = sorted(payload["points"], key=lambda r: r["offset_hz"])
    print(f"\n=== Far-Out Skirt Summary: {payload['name']} ({payload['signal']} @ {payload['signal_center_hz']/1e6:.6f} MHz) ===")
    print(f"{'Offset':>9s} | {'PSD (dBc/Hz)':>12s} | {'2.8kEq (dBc)':>12s} | {'Spur (dBc)':>10s} | {'Floor (dBc/Hz)':>14s} | Notes")
    print("-" * 82)
    for r in pts:
        if r["offset_hz"] == 0:
            continue
        notes = []
        if r.get("clipped"):
            notes.append("CLIPPED")
        if r.get("floor_limited"):
            notes.append("<= RX floor")
        elif r["snr_above_floor_db"] < 6.0:
            notes.append(f"+{r['snr_above_floor_db']:.1f} dB/floor")
        if abs(r["offset_hz"]) >= 10000:
            notes.append("SPURIOUS DOMAIN")
        print(
            f"{r['offset_hz']:+8d}  | {r['net_psd_dbc_hz']:+11.1f}  | {r['chan_2800_dbc']:+11.1f}  | "
            f"{r['spur_dbc']:+9.1f}  | {r['floor_dbc_hz']:+13.1f}  | {', '.join(notes)}"
        )

    # Check § 97.307(d) spurious domain (|offset| >= 10 kHz)
    spur_pts = [r for r in pts if abs(r["offset_hz"]) >= 10000]
    if spur_pts:
        worst_spur = max(spur_pts, key=lambda r: r["spur_dbc"])
        verdict = "PASS (<= -43 dBc)" if worst_spur["spur_dbc"] <= -43.0 else "OVER -43 dBc!"
        print(
            f"\n§ 97.307(d) spurious domain (|offset| >= 10 kHz): worst discrete peak = "
            f"{worst_spur['spur_dbc']:.1f} dBc at {worst_spur['offset_hz']:+d} Hz -> {verdict}"
        )

    # Integrate far-out power for |offset| >= 5 kHz (trapezoidal on linear PSD/Hz)
    def integrate_side(side_pts: list[dict[str, Any]], f_min: float = 5000.0) -> tuple[float, float]:
        sub = sorted([p for p in side_pts if abs(p["offset_hz"]) >= f_min], key=lambda p: abs(p["offset_hz"]))
        if len(sub) < 2:
            return 0.0, 0.0
        xs = np.array([abs(p["offset_hz"]) for p in sub], dtype=np.float64)
        ys_net = np.array([10.0 ** (p["net_psd_dbc_hz"] / 10.0) for p in sub], dtype=np.float64)
        ys_ub = np.array([10.0 ** (p["psd_dbc_hz"] / 10.0) for p in sub], dtype=np.float64)
        return float(np.trapezoid(ys_net, xs)), float(np.trapezoid(ys_ub, xs))

    lo_net, lo_ub = integrate_side([r for r in pts if r["offset_hz"] < 0])
    hi_net, hi_ub = integrate_side([r for r in pts if r["offset_hz"] > 0])
    far_net_pct = 100.0 * (lo_net + hi_net)
    far_ub_pct = 100.0 * (lo_ub + hi_ub)
    budget_pct = 100.0 * (10.0 ** -2.6 / (1.0 + 10.0 ** -2.6))
    print(
        f"Power beyond +/-5 kHz: net ~{far_net_pct:.4f}% (upper bound incl. RX floor: {far_ub_pct:.4f}%) "
        f"vs. total 26 dB budget of {budget_pct:.4f}%"
    )

    if dsa_csv is not None:
        f, p = read_trace(dsa_csv)
        d = f - np.sum(f * p) / np.sum(p)
        p_dsa_tot = float(p.sum())
        # Add measured far-out upper-bound wings to the DSA815 CDF to compute the combined 26 dB BW
        p_lo_wing = lo_ub * p_dsa_tot
        p_hi_wing = hi_ub * p_dsa_tot
        p_total = p_dsa_tot + p_lo_wing + p_hi_wing
        out = 10.0 ** -2.6 / (1.0 + 10.0 ** -2.6)
        cdf_dsa = np.cumsum(p) / p_dsa_tot
        bw_dsa = float(np.interp(1.0 - out / 2.0, cdf_dsa, d) - np.interp(out / 2.0, cdf_dsa, d))
        cdf_comb = (p_lo_wing + np.cumsum(p)) / p_total
        bw_comb = float(np.interp(1.0 - out / 2.0, cdf_comb, d) - np.interp(out / 2.0, cdf_comb, d))
        print(
            f"Combined with {dsa_csv.name}: DSA815 +/-5 kHz BW = {bw_dsa:.0f} Hz -> "
            f"full-span upper-bound BW = {bw_comb:.0f} Hz (delta +{bw_comb - bw_dsa:.0f} Hz)"
        )


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--rx-civ", default=DEFAULT_IC705_CIV, help="IC-705 CI-V serial device")
    ap.add_argument("--rx-baud", type=int, default=19200)
    ap.add_argument("--rx-addr", type=lambda s: int(s, 0), default=DEFAULT_IC705_ADDR)
    ap.add_argument("--rx-source", default="", help="PipeWire audio source for IC-705 USB audio")
    ap.add_argument("--tx-rig", choices=["7300", "705"], default="7300")
    ap.add_argument("--band", choices=sorted(BAND_DIALS_HZ), default=None, help="preset dial band")
    ap.add_argument("--dial-hz", type=float, default=None, help="USB-D dial frequency in Hz")
    ap.add_argument("--no-tx", action="store_true", help="do not key TX rig (manual TX or dry run)")
    sub = ap.add_subparsers(dest="cmd", required=True)

    sub.add_parser("list-sources", help="list PipeWire audio sources/sinks and CI-V devices")

    ca = sub.add_parser("cal-att", help="verify AGC OFF and calibrate IC-705 20 dB ATT step on a tone")
    ca.add_argument("--tx-vol", default="20%", help="TX PipeWire sink volume for calibration tone")
    ca.add_argument("--rfg", type=int, default=65, help="IC-705 RF gain (0..255) during cal-att (default 65)")

    sw = sub.add_parser("sweep", help="step IC-705 across offsets while TX rig transmits")
    sw.add_argument("name", help="run name (saved to bench/results/spectrum_lab/<name>_skirt.json)")
    sw.add_argument("signal", choices=["tone", "g4", "g7", "n3", "g0"])
    sw.add_argument("tx_vol", help="TX PipeWire sink volume (e.g. 50%%)")
    sw.add_argument(
        "--offsets",
        default=",".join(str(x) for x in DEFAULT_OFFSETS_HZ),
        help="comma-separated offsets in Hz from dial (default 0, +/-3..+/-30 kHz)",
    )
    sw.add_argument("--bw-hz", type=float, default=1000.0, help="integration window centered at 1500 Hz (default 1000 Hz)")
    sw.add_argument("--meas-sec", type=float, default=2.2, help="capture duration per offset during TX (s)")
    sw.add_argument("--floor-sec", type=float, default=1.2, help="capture duration per offset with TX OFF (s)")
    sw.add_argument("--settle-sec", type=float, default=0.35, help="settle time after CI-V QSY (s)")
    sw.add_argument("--att-switch-hz", type=float, default=5000.0, help="switch from near to far RX gain at |offset| >= this")
    sw.add_argument("--att-near", type=int, default=20, help="IC-705 ATT (dB) for near group (default 20)")
    sw.add_argument("--att-far", type=int, default=20, help="IC-705 ATT (dB) for far group (default 20)")
    sw.add_argument("--att-step-db", type=float, default=20.0, help="calibrated IC-705 20 dB ATT step from `cal-att`")
    sw.add_argument("--rfg-near", type=int, default=70, help="IC-705 RF gain (0..255) for near group (default 70)")
    sw.add_argument("--rfg-mid", type=int, default=None, help="optional mid-offset RF gain (e.g. 180 for +/-3..7 kHz)")
    sw.add_argument("--rfg-mid-step-db", type=float, default=0.0, help="calibrated gain (dB) of --rfg-mid over --rfg-near")
    sw.add_argument("--far-switch-hz", type=float, default=8000.0, help="switch from mid to far group at |offset| >= this")
    sw.add_argument("--rfg-far", type=int, default=255, help="IC-705 RF gain (0..255) for far group (default 255)")
    sw.add_argument("--rfg-step-db", type=float, default=0.0, help="calibrated gain (dB) of --rfg-far over --rfg-near")
    sw.add_argument("--pause-for-pad", action="store_true", help="pause before far-out group to swap external pads")
    sw.add_argument(
        "--far-ext-pad-delta-db",
        type=float,
        default=0.0,
        help="if you REMOVED external pads before the far group, pass negative dB (e.g. -20.0)",
    )
    sw.add_argument("--dsa-csv", type=Path, default=None, help="optional DSA815 +/-5 kHz CSV for combined 26 dB BW")

    an = sub.add_parser("analyze", help="re-analyze saved *_skirt.json and optionally combine with DSA815 CSV")
    an.add_argument("json_path", type=Path)
    an.add_argument("--dsa-csv", type=Path, default=None)

    args = ap.parse_args()
    if args.dial_hz is None and args.band is not None:
        args.dial_hz = BAND_DIALS_HZ[args.band]

    if args.cmd == "list-sources":
        list_sources()
    elif args.cmd == "cal-att":
        cmd_cal_att(args)
    elif args.cmd == "sweep":
        cmd_sweep(args)
    elif args.cmd == "analyze":
        data = json.loads(args.json_path.read_text(encoding="utf-8"))
        summarize_skirt(data, dsa_csv=args.dsa_csv)


if __name__ == "__main__":
    main()
