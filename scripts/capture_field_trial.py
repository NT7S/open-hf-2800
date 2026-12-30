#!/usr/bin/env python3
"""One-sided & paired HF field-trial capture helper for open-hf-2800 (`ohf-scorecard`).

Records a 16-bit mono PCM WAV of on-air USB-DATA audio (from a local PipeWire/ALSA rig audio
device, a remote KiwiSDR via `kiwirecorder.py`, or an already-downloaded KiwiSDR/WebSDR/IC-705
WAV), fetches a live NOAA SWPC space-weather snapshot (`SFI`, `SSN`, `Kp`, `Dst`), and writes a
ready-to-use `qso_meta.toml` + manifest for `ohf-scorecard sound` / `ohf-scorecard score`.

Zero external Python dependencies (uses Python 3 standard library only).

Examples:
  # List PipeWire audio sources on Linux (Omarchy/PipeWire) to find your rig USB codec:
  python3 scripts/capture_field_trial.py --list-sources

  # Record 90 s of RX audio alongside ohf-modemd on PipeWire (Ctrl-C stops cleanly early):
  python3 scripts/capture_field_trial.py --source pipewire --device alsa_input.usb-... \\
      --freq-mhz 14.105 --grid-a CN85ic --grid-b CN87uq --duration 90

  # Solo skywave channel sounding via a remote KiwiSDR while ohf-modemd transmits 3 CQ bursts:
  python3 scripts/capture_field_trial.py --source kiwisdr --kiwi-host mykiwi.example.com:8073 \\
      --freq-mhz 7.088 --grid-a CN85ic --grid-b DN06 --power-a 50 --duration 45 \\
      --sound-via-api 127.0.0.1:7355 --callsign NT7S --confirm-tx

  # Wrap a WAV downloaded from a WebSDR / KiwiSDR browser tab or IC-705 SD card:
  python3 scripts/capture_field_trial.py --source import --wav ~/Downloads/kiwi_7088.wav \\
      --freq-mhz 7.088 --grid-a CN85ic --grid-b DN06
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import json
import math
import os
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
import wave
from pathlib import Path
from typing import Any

SWPC_URLS: dict[str, str] = {
    "f107": "https://services.swpc.noaa.gov/json/f107_cm_flux.json",
    "kp": "https://services.swpc.noaa.gov/products/noaa-planetary-k-index.json",
    "dst": "https://services.swpc.noaa.gov/products/kyoto-dst.json",
}

DEFAULT_RATE_HZ = 48_000
VALID_NOISE_ENVS = ("quiet_rural", "rural", "residential", "city")


def ssn_from_sfi(sfi: float) -> float:
    """Convert 10.7 cm solar flux (sfu) to approximate equivalent SSN (ITU-R P.371)."""
    f = max(float(sfi), 63.75)
    disc = max(93918.4 - 1117.3 * (63.75 - f), 0.0)
    return max(math.sqrt(disc) - 306.46, 0.0)


def _as_float(val: Any) -> float | None:
    if isinstance(val, (int, float)) and not isinstance(val, bool) and math.isfinite(val):
        return float(val)
    if isinstance(val, str):
        try:
            v = float(val.strip())
            return v if math.isfinite(v) else None
        except ValueError:
            return None
    return None


def parse_swpc_feeds(
    f107_json: Any | None,
    kp_json: Any | None,
    dst_json: Any | None,
    now_utc: str | None = None,
) -> dict[str, Any]:
    """Merge raw NOAA SWPC JSON feeds into ohf-scorecard's normalized SpaceWeatherSnapshot schema."""
    sfi: float | None = None
    kp: float | None = None
    dst_nt: float | None = None
    ts_utc = now_utc or dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")

    if isinstance(f107_json, list) and f107_json:
        for row in reversed(f107_json):
            if isinstance(row, dict):
                v = _as_float(row.get("flux"))
                if v is not None and v > 50.0:
                    sfi = v
                    break

    if isinstance(kp_json, list) and len(kp_json) >= 2:
        hdr = kp_json[0]
        if isinstance(hdr, list):
            cols = [str(c).strip().lower() for c in hdr]
            kp_idx = cols.index("kp") if "kp" in cols else -1
            if kp_idx >= 0:
                for row in reversed(kp_json[1:]):
                    if isinstance(row, list) and kp_idx < len(row):
                        v = _as_float(row[kp_idx])
                        if v is not None:
                            kp = v
                            break
        elif isinstance(kp_json[-1], dict):
            for row in reversed(kp_json):
                if isinstance(row, dict):
                    v = _as_float(row.get("kp_index") or row.get("estimated_kp"))
                    if v is not None:
                        kp = v
                        break

    if isinstance(dst_json, list) and len(dst_json) >= 2:
        hdr = dst_json[0]
        if isinstance(hdr, list):
            cols = [str(c).strip().lower() for c in hdr]
            dst_idx = cols.index("dst") if "dst" in cols else -1
            if dst_idx >= 0:
                for row in reversed(dst_json[1:]):
                    if isinstance(row, list) and dst_idx < len(row):
                        v = _as_float(row[dst_idx])
                        if v is not None:
                            dst_nt = v
                            break

    sfi_val = round(sfi, 1) if sfi is not None else 140.0
    kp_val = round(kp, 2) if kp is not None else 2.0
    snap: dict[str, Any] = {
        "sfi": sfi_val,
        "ssn": round(ssn_from_sfi(sfi_val), 1),
        "kp": kp_val,
        "dst_nt": round(dst_nt, 1) if dst_nt is not None else None,
        "ts_utc": ts_utc,
        "source": "noaa-swpc-live" if (sfi is not None or kp is not None) else "default-offline",
    }
    return snap


def fetch_swpc_snapshot(timeout_sec: float = 6.0) -> tuple[dict[str, Any], list[str]]:
    """Fetch live NOAA SWPC feeds over HTTPS; gracefully degrades when offline."""
    payloads: dict[str, Any] = {}
    warnings: list[str] = []
    for key, url in SWPC_URLS.items():
        req = urllib.request.Request(url, headers={"User-Agent": "open-hf-2800-capture/0.5"})
        try:
            with urllib.request.urlopen(req, timeout=timeout_sec) as resp:
                payloads[key] = json.loads(resp.read().decode("utf-8"))
        except (urllib.error.URLError, TimeoutError, ValueError, OSError) as exc:
            warnings.append(f"SWPC {key} unavailable ({exc})")
            payloads[key] = None
    return parse_swpc_feeds(payloads.get("f107"), payloads.get("kp"), payloads.get("dst")), warnings


def format_qso_meta_toml(
    *,
    grid_a: str,
    grid_b: str,
    freq_mhz: float,
    tx_power_a_w: float,
    tx_power_b_w: float,
    ant_gain_a_dbi: float,
    ant_gain_b_dbi: float,
    rx_noise_env: str,
    utc_hour: float,
    ptt_turnaround_sec: float = 0.30,
    payload_bytes: int | None = None,
) -> str:
    """Render a QsoMetadata TOML file matching ohf-bench::scorecard::QsoMetadata."""
    lines = [
        "# Auto-generated by scripts/capture_field_trial.py for ohf-scorecard",
        f'grid_a = "{grid_a.strip()}"',
        f'grid_b = "{grid_b.strip()}"',
        f"freq_mhz = {freq_mhz:.6f}",
        f"tx_power_a_w = {tx_power_a_w:.2f}",
        f"tx_power_b_w = {tx_power_b_w:.2f}",
        f"ant_gain_a_dbi = {ant_gain_a_dbi:.2f}",
        f"ant_gain_b_dbi = {ant_gain_b_dbi:.2f}",
        f'rx_noise_env = "{rx_noise_env}"',
        f"utc_hour = {utc_hour:.2f}",
        f"ptt_turnaround_sec = {ptt_turnaround_sec:.3f}",
    ]
    if payload_bytes is not None and payload_bytes > 0:
        lines.append(f"payload_bytes = {int(payload_bytes)}")
    return "\n".join(lines) + "\n"


def inspect_wav_file(path: Path) -> dict[str, Any]:
    """Validate that `path` is a readable 16-bit PCM WAV compatible with `ohf-scorecard sound`."""
    with wave.open(str(path), "rb") as wf:
        channels = wf.getnchannels()
        sampwidth = wf.getsampwidth()
        rate = wf.getframerate()
        nframes = wf.getnframes()
        comptype = wf.getcomptype()
    if comptype != "NONE" or sampwidth != 2:
        raise ValueError(
            f"{path}: expected uncompressed 16-bit PCM WAV (got comptype={comptype}, sampwidth={sampwidth})"
        )
    if rate <= 0 or nframes <= 0:
        raise ValueError(f"{path}: empty WAV recording (rate={rate}, frames={nframes})")
    return {
        "channels": channels,
        "sample_width_bytes": sampwidth,
        "sample_rate_hz": rate,
        "frames": nframes,
        "duration_sec": round(nframes / float(rate), 3),
        "size_bytes": path.stat().st_size,
    }


def list_pipewire_and_alsa_sources() -> None:
    """Print available local audio input sources to help pick `--device`."""
    found_any = False
    if shutil.which("pactl"):
        print("=== PipeWire / PulseAudio Sources (`--source pipewire --device <name>`) ===")
        res = subprocess.run(["pactl", "list", "short", "sources"], text=True, capture_output=True)
        if res.returncode == 0 and res.stdout.strip():
            print(res.stdout.strip())
            found_any = True
    if shutil.which("arecord"):
        print("\n=== ALSA Capture Devices (`--source alsa --device <hw:X,Y>`) ===")
        res = subprocess.run(["arecord", "-l"], text=True, capture_output=True)
        if res.returncode == 0 and res.stdout.strip():
            print(res.stdout.strip())
            found_any = True
    if not found_any:
        print("No PipeWire (`pactl`) or ALSA (`arecord`) tools found on PATH.")


def kiwisdr_browser_url(kiwi_host: str, freq_mhz: float) -> str:
    """Build a direct KiwiSDR browser URL tuned to USB 100..2950 Hz for manual WAV download."""
    host = kiwi_host.strip().removeprefix("http://").removeprefix("https://").rstrip("/")
    freq_khz = freq_mhz * 1000.0
    return f"http://{host}/?f={freq_khz:.3f}usbz10"


def build_record_command(
    *,
    source: str,
    device: str | None,
    wav_path: Path,
    rate_hz: int,
    duration_sec: float | None,
    kiwi_host: str | None,
    kiwirecorder_bin: str | None,
    freq_mhz: float,
    narrow: bool,
) -> list[str]:
    """Construct the exact external audio-capture subprocess command."""
    if source == "pipewire":
        exe = shutil.which("pw-record")
        if not exe:
            raise RuntimeError("`pw-record` not found on PATH (install pipewire or use --source alsa)")
        cmd = [exe, "--rate", str(rate_hz), "--channels", "1", "--format", "s16"]
        if device:
            cmd.extend(["--target", device])
        cmd.append(str(wav_path))
        return cmd

    if source == "alsa":
        exe = shutil.which("arecord")
        if not exe:
            raise RuntimeError("`arecord` not found on PATH (install alsa-utils or use --source pipewire)")
        cmd = [exe, "-f", "S16_LE", "-c", "1", "-r", str(rate_hz), "-t", "wav"]
        if device:
            cmd.extend(["-D", device])
        if duration_sec is not None and duration_sec > 0:
            cmd.extend(["-d", str(max(1, int(math.ceil(duration_sec))))])
        cmd.append(str(wav_path))
        return cmd

    if source == "kiwisdr":
        if not kiwi_host:
            raise RuntimeError("--kiwi-host <host:port> is required for --source kiwisdr")
        exe = kiwirecorder_bin or shutil.which("kiwirecorder.py") or shutil.which("kiwirecorder")
        if not exe:
            url = kiwisdr_browser_url(kiwi_host, freq_mhz)
            raise RuntimeError(
                "`kiwirecorder.py` not found on PATH.\n"
                f"Option 1: Open {url} in your browser, widen passband to 100..2950 Hz (USB), "
                "click WAV record, then run:\n"
                f"  python3 scripts/capture_field_trial.py --source import --wav <downloaded.wav> "
                f"--freq-mhz {freq_mhz:.3f}\n"
                "Option 2: Install kiwiclient (`https://github.com/jks-prv/kiwiclient`) and pass "
                "--kiwirecorder /path/to/kiwirecorder.py"
            )
        host_clean = kiwi_host.strip().removeprefix("http://").removeprefix("https://").rstrip("/")
        if ":" in host_clean:
            host, port = host_clean.rsplit(":", 1)
        else:
            host, port = host_clean, "8073"
        lo_hz, hi_hz = (1200, 1800) if narrow else (100, 2950)
        cmd = [
            exe,
            "-s",
            host,
            "-p",
            port,
            "-f",
            f"{freq_mhz * 1000.0:.3f}",
            "-m",
            "usb",
            "-L",
            str(lo_hz),
            "-H",
            str(hi_hz),
            "--filename",
            str(wav_path.with_suffix("")),
            "--ncomp",
        ]
        if duration_sec is not None and duration_sec > 0:
            cmd.extend(["--tlimit", str(max(5, int(math.ceil(duration_sec))))])
        return cmd

    raise RuntimeError(f"Unsupported capture source: {source}")


def send_api_json_cmd(host: str, port: int, payload: dict[str, Any], timeout_sec: float = 4.0) -> dict[str, Any]:
    """Send one newline-delimited JSON command to a local `ohf-modemd` / `ohf-daemon` API server."""
    line = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
    with socket.create_connection((host, port), timeout=timeout_sec) as sock:
        sock.settimeout(timeout_sec)
        sock.sendall(line)
        buf = bytearray()
        deadline = time.monotonic() + timeout_sec
        while time.monotonic() < deadline:
            chunk = sock.recv(4096)
            if not chunk:
                break
            buf.extend(chunk)
            while b"\n" in buf:
                nl = buf.index(b"\n")
                raw_line = bytes(buf[:nl]).decode("utf-8", errors="replace").strip()
                del buf[: nl + 1]
                if not raw_line:
                    continue
                obj = json.loads(raw_line)
                if "ok" in obj and ("event" not in obj or obj.get("event") == "LINK_STATUS"):
                    return obj
    raise RuntimeError(f"No command reply from API {host}:{port}")


def trigger_sounding_bursts(
    *,
    api_addr: str,
    callsign: str,
    gear: str,
    count: int,
    interval_sec: float,
    lead_silence_sec: float = 3.0,
    is_alive=None,
) -> list[dict[str, Any]]:
    """Transmit `count` unaddressed CQ sounding bursts via local `ohf-modemd` JSON API."""
    if ":" not in api_addr:
        raise ValueError(f"--sound-via-api must be host:port (got {api_addr!r})")
    host, port_s = api_addr.rsplit(":", 1)
    port = int(port_s)
    results: list[dict[str, Any]] = []
    if lead_silence_sec > 0:
        end_wait = time.monotonic() + lead_silence_sec
        while time.monotonic() < end_wait:
            if is_alive is not None and not is_alive():
                print("  [tx] recorder exited before TX; aborting sounding bursts.")
                return results
            time.sleep(0.15)
    for idx in range(count):
        if is_alive is not None and not is_alive():
            print("  [tx] recorder exited; stopping remaining sounding bursts.")
            break
        msg = (
            f"OPEN-HF-2800 CHANNEL SOUNDING BURST {idx + 1}/{count} DE {callsign.upper()} "
            f"UTC {dt.datetime.now(dt.timezone.utc).strftime('%H:%M:%SZ')} "
            + ("0123456789ABCDEF " * 8)
        ).encode("ascii")
        cmd = {
            "cmd": "DGRAM_TX",
            "dst": "CQ",
            "gear": gear.upper(),
            "stream_id": 0,
            "ack_req": False,
            "data_b64": base64.b64encode(msg).decode("ascii"),
        }
        resp = send_api_json_cmd(host, port, cmd)
        results.append(resp)
        ok = resp.get("ok", False)
        detail = f"seq={resp['seq']}" if ok and "seq" in resp else resp.get("error", "queued")
        print(f"  [tx {idx + 1}/{count}] DGRAM_TX gear={gear.upper()} -> ok={ok} ({detail})")
        if idx + 1 < count and interval_sec > 0:
            end_iv = time.monotonic() + interval_sec
            while time.monotonic() < end_iv:
                if is_alive is not None and not is_alive():
                    break
                time.sleep(0.15)
    return results


def _run_recording_subprocess(cmd: list[str], duration_sec: float | None, on_started=None) -> None:
    """Run recorder process until `duration_sec` elapses or Ctrl-C, cleanly finalizing WAV headers."""
    proc = subprocess.Popen(cmd)
    t0 = time.monotonic()
    interrupted = False

    def _handle_sigint(_sig, _frame):
        nonlocal interrupted
        interrupted = True

    old_handler = signal.signal(signal.SIGINT, _handle_sigint)
    try:
        if on_started is not None:
            on_started(proc)
        while proc.poll() is None:
            if interrupted:
                break
            if duration_sec is not None and duration_sec > 0 and (time.monotonic() - t0) >= duration_sec:
                break
            time.sleep(0.15)
        if proc.poll() is None:
            proc.send_signal(signal.SIGINT)
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                proc.terminate()
                proc.wait(timeout=3.0)
    finally:
        signal.signal(signal.SIGINT, old_handler)


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Record one-sided/paired HF field-trial WAV + NOAA SWPC + QSO metadata for ohf-scorecard.",
    )
    p.add_argument("--list-sources", action="store_true", help="List available PipeWire/ALSA audio inputs and exit.")
    p.add_argument(
        "--source",
        choices=("pipewire", "alsa", "kiwisdr", "import"),
        default="pipewire",
        help="Audio capture source (default: pipewire).",
    )
    p.add_argument("--device", default=None, help="PipeWire target name or ALSA device (e.g. hw:2,0).")
    p.add_argument("--wav", default=None, help="Existing WAV path when using --source import.")
    p.add_argument("--kiwi-host", default=None, help="KiwiSDR host:port when using --source kiwisdr.")
    p.add_argument("--kiwirecorder", default=None, help="Explicit path to kiwirecorder.py.")
    p.add_argument("--rate", type=int, default=DEFAULT_RATE_HZ, help="Sample rate in Hz (default: 48000).")
    p.add_argument("--duration", type=float, default=60.0, help="Recording duration in seconds (0 = until Ctrl-C).")
    p.add_argument("--out-dir", default="field_trials", help="Parent directory for capture folders.")
    p.add_argument("--name", default=None, help="Optional capture label (default: UTC timestamp + freq).")

    # QSO / RF metadata for qso_meta.toml
    p.add_argument("--freq-mhz", type=float, default=14.105, help="Dial frequency in MHz (default: 14.105).")
    p.add_argument("--grid-a", default="CN85ic", help="Transmitting station Maidenhead grid (default: CN85ic).")
    p.add_argument("--grid-b", default="CN87uq", help="Receiving station / KiwiSDR Maidenhead grid.")
    p.add_argument("--power-a", type=float, default=50.0, help="Station A TX power in Watts (default: 50).")
    p.add_argument("--power-b", type=float, default=50.0, help="Station B TX power in Watts (default: 50).")
    p.add_argument("--gain-a", type=float, default=0.0, help="Station A antenna gain in dBi (default: 0).")
    p.add_argument("--gain-b", type=float, default=0.0, help="Station B antenna gain in dBi (default: 0).")
    p.add_argument("--noise-env", choices=VALID_NOISE_ENVS, default="rural", help="RX ITU-R P.372 noise environment.")
    p.add_argument("--narrow", action="store_true", help="Capture/sound 500 Hz narrowband mode instead of wide 2800 Hz.")
    p.add_argument("--no-swpc", action="store_true", help="Skip live NOAA SWPC fetch (offline mode).")

    # Optional solo sounding via local ohf-modemd JSON API
    p.add_argument(
        "--sound-via-api",
        default=None,
        help="Optional local ohf-modemd API host:port (e.g. 127.0.0.1:7355) to TX CQ sounding bursts during capture.",
    )
    p.add_argument("--callsign", default="N0CALL", help="Callsign tag for solo sounding burst text.")
    p.add_argument("--tx-gear", default="G2", help="Gear for solo sounding bursts (default: G2).")
    p.add_argument("--tx-bursts", type=int, default=3, help="Number of solo sounding bursts (default: 3).")
    p.add_argument("--tx-interval", type=float, default=9.0, help="Seconds between solo sounding bursts (default: 9.0).")
    p.add_argument(
        "--confirm-tx",
        action="store_true",
        help="Required safety flag confirming intentional RF transmission when --sound-via-api is used.",
    )
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    if args.list_sources:
        list_pipewire_and_alsa_sources()
        return 0

    if args.sound_via_api and not args.confirm_tx:
        print("REFUSED: --sound-via-api transmits on RF and requires --confirm-tx.", file=sys.stderr)
        return 2

    now = dt.datetime.now(dt.timezone.utc)
    stamp = now.strftime("%Y%m%d_%H%M%SZ")
    utc_hour = now.hour + now.minute / 60.0 + now.second / 3600.0
    label = args.name or f"trial_{stamp}_{args.freq_mhz:.3f}MHz"
    trial_dir = Path(args.out_dir) / label
    trial_dir.mkdir(parents=True, exist_ok=True)
    wav_path = trial_dir / "rx_audio.wav"

    # 1. Fetch NOAA SWPC space weather snapshot
    if args.no_swpc:
        swpc = parse_swpc_feeds(None, None, None, now_utc=now.strftime("%Y-%m-%dT%H:%M:%SZ"))
        swpc_warns = ["SWPC fetch skipped (--no-swpc)"]
    else:
        print("[1/3] Fetching live NOAA SWPC space weather (SFI / Kp / Dst)...")
        swpc, swpc_warns = fetch_swpc_snapshot()
        print(
            f"      SFI={swpc['sfi']} (SSN~{swpc['ssn']}), Kp={swpc['kp']}, "
            f"Dst={swpc['dst_nt']} nT [{swpc['source']}]"
        )
        for w in swpc_warns:
            print(f"      note: {w}")
    swpc_path = trial_dir / "swpc_snapshot.json"
    swpc_path.write_text(json.dumps(swpc, indent=2) + "\n", encoding="utf-8")

    # 2. Write QsoMetadata TOML
    meta_toml = format_qso_meta_toml(
        grid_a=args.grid_a,
        grid_b=args.grid_b,
        freq_mhz=args.freq_mhz,
        tx_power_a_w=args.power_a,
        tx_power_b_w=args.power_b,
        ant_gain_a_dbi=args.gain_a,
        ant_gain_b_dbi=args.gain_b,
        rx_noise_env=args.noise_env,
        utc_hour=utc_hour,
    )
    meta_path = trial_dir / "qso_meta.toml"
    meta_path.write_text(meta_toml, encoding="utf-8")

    # 3. Record or import WAV
    tx_log: list[dict[str, Any]] = []
    if args.source == "import":
        if not args.wav:
            print("ERROR: --wav <path> is required with --source import", file=sys.stderr)
            return 2
        src_wav = Path(args.wav).expanduser()
        if not src_wav.is_file():
            print(f"ERROR: WAV not found: {src_wav}", file=sys.stderr)
            return 2
        shutil.copy2(src_wav, wav_path)
        print(f"[2/3] Imported {src_wav} -> {wav_path}")
    else:
        dur = args.duration if args.duration and args.duration > 0 else None
        try:
            cmd = build_record_command(
                source=args.source,
                device=args.device,
                wav_path=wav_path,
                rate_hz=args.rate,
                duration_sec=dur,
                kiwi_host=args.kiwi_host,
                kiwirecorder_bin=args.kiwirecorder,
                freq_mhz=args.freq_mhz,
                narrow=args.narrow,
            )
        except RuntimeError as exc:
            print(f"ERROR: {exc}", file=sys.stderr)
            return 2

        dur_desc = f"{dur:.0f} s" if dur else "until Ctrl-C"
        print(f"[2/3] Recording ({args.source}, {dur_desc}) -> {wav_path}")
        print(f"      cmd: {' '.join(cmd)}")
        if args.sound_via_api:
            def _tx_cb(proc):
                nonlocal tx_log
                tx_log = trigger_sounding_bursts(
                    api_addr=args.sound_via_api,
                    callsign=args.callsign,
                    gear=args.tx_gear,
                    count=max(1, args.tx_bursts),
                    interval_sec=max(1.0, args.tx_interval),
                    is_alive=lambda: proc.poll() is None,
                )

            _run_recording_subprocess(cmd, dur, on_started=_tx_cb)
        else:
            _run_recording_subprocess(cmd, dur)

    # Validate captured WAV
    try:
        wav_info = inspect_wav_file(wav_path)
    except Exception as exc:
        print(f"ERROR: captured WAV failed validation: {exc}", file=sys.stderr)
        return 1

    mode_str = "narrow" if args.narrow else "wide"
    trace_path = trial_dir / "empirical_trace.json"
    manifest = {
        "captured_utc": now.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "source": args.source,
        "device": args.device or args.kiwi_host or args.wav,
        "freq_mhz": args.freq_mhz,
        "mode": mode_str,
        "wav": wav_info,
        "swpc": swpc,
        "swpc_warnings": swpc_warns,
        "tx_sounding_results": tx_log,
        "next_commands": {
            "extract_channel": f"ohf-scorecard sound --wav {wav_path} --mode {mode_str} --out {trace_path}",
            "replay_empirical": f"ohf-scorecard sim --scenario itur_moderate_20db --empirical {trace_path}",
            "grade_qso_zip": (
                f"ohf-scorecard score --log-a <ohf-report-A.zip> --log-b <ohf-report-B.zip> "
                f"--meta {meta_path} --swpc {swpc_path} --html-out {trial_dir / 'scorecard.html'}"
            ),
        },
    }
    manifest_path = trial_dir / "capture_manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    print(
        f"[3/3] Capture complete: {wav_info['duration_sec']:.1f} s @ {wav_info['sample_rate_hz']} Hz "
        f"({wav_info['size_bytes'] / 1024.0:.1f} KiB) -> {trial_dir}"
    )
    print("\nNext steps:")
    for k, v in manifest["next_commands"].items():
        print(f"  {k:18s}: {v}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
