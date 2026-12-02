"""Zero-friction CLI entrypoints for `open-hf-2800` (`ohf-daemon`, `ohf-chat`, `ohf-file`).

Lives inside the `open_hf_l2` package so both non-editable `pip install git+https://...`
wheels (Windows/macOS/Linux) AND direct `python3 modem/ohf_*.py` invocations work identically.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
from pathlib import Path
import signal
import struct
import threading
import time

from .api_server import L2ApiClient, L2ApiServer
from .cbor_codec import cbor_dumps, cbor_loads
from .link_engine import OpenHFLinkEngine
from .phy_bridge import HARQPhyModem
from .rig_io import (
    BasePttDriver,
    BaseRigBackend,
    CivPtt,
    FlrigPtt,
    PipeWireCivBackend,
    RigctldPtt,
    SerialPtt,
    SoundDeviceBackend,
    UdpAudioBackend,
    VoxPtt,
    list_sounddevice_devices,
)
from .winlink_shim import WinlinkTncShim


CHAT_STREAM_ID = 1
FILE_STREAM_ID = 2


# ---------------------------------------------------------------------------
# Shared Profile 1 Resumable File Framing Helpers
# ---------------------------------------------------------------------------


def pack_file_stream_payload(file_path: Path) -> tuple[bytes, str]:
    """Pack file into [4B meta_len][CBOR {name, size, sha256}][raw bytes] -> (stream_bytes, sha256_hex)."""
    raw = file_path.read_bytes()
    digest = hashlib.sha256(raw).hexdigest()
    meta = cbor_dumps({"name": file_path.name, "size": len(raw), "sha256": digest})
    return struct.pack(">I", len(meta)) + meta + raw, digest


def unpack_file_stream_payload(stream_bytes: bytes) -> tuple[str, int, str, bytes, bool]:
    """Unpack completed file stream and verify SHA-256 integrity."""
    if len(stream_bytes) < 4:
        raise ValueError("Stream too short for file metadata length")
    meta_len = struct.unpack_from(">I", stream_bytes, 0)[0]
    meta = cbor_loads(stream_bytes[4 : 4 + meta_len])
    body = stream_bytes[4 + meta_len : 4 + meta_len + int(meta["size"])]
    calc = hashlib.sha256(body).hexdigest()
    return str(meta["name"]), int(meta["size"]), str(meta["sha256"]), body, (calc == meta["sha256"])


# ---------------------------------------------------------------------------
# 1. `ohf-daemon` — Live Layer 2 Modem Daemon
# ---------------------------------------------------------------------------


def _parse_host_port(spec: str) -> tuple[str, int]:
    host, port_s = spec.rsplit(":", 1)
    return host, int(port_s)


def _parse_audio_dev(val: str | None) -> int | str | None:
    if val is None or val == "":
        return None
    try:
        return int(val)
    except ValueError:
        return val


def _build_ptt(args: argparse.Namespace) -> BasePttDriver:
    if args.ptt == "civ":
        return CivPtt(args.civ_port, baud=args.civ_baud, rig_addr=int(args.civ_addr, 0))
    if args.ptt == "rigctld":
        return RigctldPtt(args.rigctld_host, args.rigctld_port)
    if args.ptt == "flrig":
        return FlrigPtt(args.flrig_host, args.flrig_port)
    if args.ptt in ("rts", "dtr"):
        return SerialPtt(args.serial_port, line=args.ptt)
    return VoxPtt()


def build_daemon_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="open-hf-2800 Phase 3 Live Layer 2 Modem Daemon")
    p.add_argument("--list-audio", action="store_true", help="List available cross-platform PortAudio devices and exit")
    p.add_argument("--callsign", default="", help="Station callsign (e.g. NT7S or NT7S-1) for § 97.119 ID")
    p.add_argument(
        "--backend",
        choices=["sounddevice", "pipewire", "udp"],
        default="sounddevice",
        help="Audio/RF backend (default: sounddevice cross-platform)",
    )
    p.add_argument("--audio-in", default="", help="Input audio device index or substring (e.g. 'USB Audio')")
    p.add_argument("--audio-out", default="", help="Output audio device index or substring (e.g. 'USB Audio')")
    p.add_argument("--tx-gain", type=float, default=0.5, help="Digital TX audio scaling (0.05..1.0, default 0.5 for zero-ALC headroom)")
    p.add_argument("--ptt-lead-ms", type=float, default=120.0, help="PTT key-up lead time before audio (ms)")
    p.add_argument("--ptt-tail-ms", type=float, default=120.0, help="PTT release tail time after audio (ms)")
    p.add_argument("--sink", default="", help="PipeWire TX sink name (for --backend pipewire)")
    p.add_argument("--source", default="", help="PipeWire RX source name (for --backend pipewire)")
    p.add_argument("--udp-bind", default="127.0.0.1:9100", help="UDP bind host:port")
    p.add_argument("--udp-peer", default="127.0.0.1:9101", help="UDP peer host:port")
    p.add_argument(
        "--ptt",
        choices=["vox", "rigctld", "flrig", "civ", "rts", "dtr"],
        default="vox",
        help="PTT driver: vox, rigctld (Hamlib), flrig (XML-RPC), civ (Icom), rts/dtr (serial pin)",
    )
    p.add_argument("--rigctld-host", default="127.0.0.1", help="Hamlib rigctld host")
    p.add_argument("--rigctld-port", type=int, default=4532, help="Hamlib rigctld port")
    p.add_argument("--flrig-host", default="127.0.0.1", help="FLRIG XML-RPC host")
    p.add_argument("--flrig-port", type=int, default=12345, help="FLRIG XML-RPC port")
    p.add_argument("--serial-port", default="/dev/ttyUSB0", help="Serial port for --ptt rts|dtr (e.g. COM4 or /dev/ttyUSB0)")
    p.add_argument("--civ-port", default="/dev/ttyUSB0", help="Icom CI-V serial port (e.g. COM3 or /dev/ttyUSB0)")
    p.add_argument("--civ-baud", type=int, default=19200, help="Icom CI-V baud rate")
    p.add_argument("--civ-addr", default="0x94", help="Icom CI-V rig address in hex (0x94=IC-7300, 0xA4=IC-705)")
    p.add_argument(
        "--calibrate-tx",
        action="store_true",
        help="Transmit one ~2.0 s G4 calibration burst (with § 97.119 ID) to adjust TX drive to 0-1 bar ALC, then exit",
    )
    p.add_argument("--initial-gear", default="G2", help="Initial ACM gear (G0..G7)")
    p.add_argument("--min-gear", default="G0", help="Minimum ACM gear")
    p.add_argument("--max-gear", default="G7", help="Maximum ACM gear")
    p.add_argument("--ack-timeout", type=float, default=4.0, help="ARQ/HARQ ACK timeout in seconds")
    p.add_argument("--host", default="127.0.0.1", help="Local bind host for L2 API and Winlink TNC")
    p.add_argument("--api-port", type=int, default=7350, help="Layer 2 Link API TCP port")
    p.add_argument("--tnc-ctrl-port", type=int, default=8300, help="Pat/Winlink TNC control TCP port (0 to disable)")
    p.add_argument("--tnc-data-port", type=int, default=8301, help="Pat/Winlink TNC data TCP port")
    return p


def cli_daemon(argv: list[str] | None = None) -> int:
    args = build_daemon_parser().parse_args(argv)

    if args.list_audio:
        devs = list_sounddevice_devices()
        print("Available PortAudio devices (use index or unique name substring with --audio-in / --audio-out):")
        for d in devs:
            print(f"  [{d['index']:2d}] {d['name']}  (in={d['max_in']}, out={d['max_out']}, sr={int(d['default_sr'])} Hz)")
        return 0

    if not args.callsign:
        raise SystemExit("--callsign is required (e.g. --callsign NT7S)")

    backend: BaseRigBackend
    if args.backend == "udp":
        bh, bp = _parse_host_port(args.udp_bind)
        ph, pp = _parse_host_port(args.udp_peer)
        backend = UdpAudioBackend(bh, bp, ph, pp)
    elif args.backend == "pipewire":
        if not args.sink or not args.source:
            raise SystemExit("--sink and --source are required for --backend pipewire")
        backend = PipeWireCivBackend(
            args.sink,
            args.source,
            ptt=_build_ptt(args),
            ptt_lead_ms=args.ptt_lead_ms,
            ptt_tail_ms=args.ptt_tail_ms,
            tx_gain=args.tx_gain,
        )
    else:
        backend = SoundDeviceBackend(
            input_device=_parse_audio_dev(args.audio_in),
            output_device=_parse_audio_dev(args.audio_out),
            ptt=_build_ptt(args),
            ptt_lead_ms=args.ptt_lead_ms,
            ptt_tail_ms=args.ptt_tail_ms,
            tx_gain=args.tx_gain,
        )

    if args.calibrate_tx:
        try:
            phy = HARQPhyModem()
            msg = (f"DE {args.callsign.upper()} OPEN-HF-2800 TX ALC CALIBRATION BURST (SET 0-1 BAR ALC) 73! " * 14).encode("ascii")[:900]
            tx = phy.encode_harq_burst(msg, gear_id="G4", callsign=args.callsign.upper(), seq_num=1, rv=0)
            print(
                f"[ohf-daemon] Sending {tx.duration_sec:.2f}s G4 calibration burst (tx_gain={args.tx_gain:.2f}, "
                f"OBW99={tx.spectrum.obw_99_hz:.0f} Hz, PAPR={tx.papr_999_db:.2f} dB)..."
            )
            backend.transmit(tx.baseband_iq, tx.usb_audio)
            print("[ohf-daemon] Calibration burst complete. Adjust --tx-gain or OS slider for 0-1 bar ALC.")
            return 0
        finally:
            backend.close()

    engine = OpenHFLinkEngine(
        callsign=args.callsign,
        backend=backend,
        initial_gear=args.initial_gear,
        min_gear=args.min_gear,
        max_gear=args.max_gear,
        ack_timeout_sec=args.ack_timeout,
    )
    api = L2ApiServer(engine, host=args.host, port=args.api_port)
    tnc = (
        WinlinkTncShim(engine, host=args.host, ctrl_port=args.tnc_ctrl_port, data_port=args.tnc_data_port)
        if args.tnc_ctrl_port > 0
        else None
    )

    api.start()
    if tnc is not None:
        tnc.start()
    engine.start()

    print(
        f"[ohf-daemon] Callsign={engine.local_addr.format()} | Backend={args.backend} | PTT={args.ptt} | "
        f"Gear={args.initial_gear}..{args.max_gear} | L2-API={args.host}:{api.bound_port}"
        + (f" | Winlink-TNC={args.host}:{tnc.bound_ctrl_port}/{tnc.bound_data_port}" if tnc else ""),
        flush=True,
    )

    stop_flag = False

    def _sig(_signum: int, _frame: object) -> None:
        nonlocal stop_flag
        stop_flag = True

    signal.signal(signal.SIGINT, _sig)
    if hasattr(signal, "SIGTERM"):
        signal.signal(signal.SIGTERM, _sig)

    try:
        while not stop_flag:
            time.sleep(0.25)
    finally:
        print("\n[ohf-daemon] Shutting down cleanly...", flush=True)
        engine.stop()
        if tnc is not None:
            tnc.stop()
        api.stop()
        backend.close()
    return 0


# ---------------------------------------------------------------------------
# 2. `ohf-chat` — Profile 1 Interactive Chat Client
# ---------------------------------------------------------------------------


def cli_chat(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="open-hf-2800 Profile 1 Interactive HF Chat")
    p.add_argument("--host", default="127.0.0.1")
    p.add_argument("--port", type=int, default=7350)
    p.add_argument("--peer", default="", help="Optional peer callsign to connect immediately")
    args = p.parse_args(argv)

    cli = L2ApiClient(args.host, args.port)
    cli.open_stream(CHAT_STREAM_ID, name="chat", compressible=True, urgent=True)
    if args.peer:
        cli.connect_peer(args.peer)

    stop = threading.Event()

    def _event_printer() -> None:
        while not stop.is_set():
            ev = cli.next_event(timeout=0.3)
            if ev is None:
                continue
            et = ev.get("event")
            if et == "STREAM_DATA" and ev.get("stream_id") == CHAT_STREAM_ID:
                txt = base64.b64decode(ev["data_b64"]).decode("utf-8", errors="replace")
                print(f"\r[PEER] {txt}", end="" if txt.endswith("\n") else "\n", flush=True)
                print("> ", end="", flush=True)
            elif et == "DGRAM_RX":
                txt = base64.b64decode(ev["data_b64"]).decode("utf-8", errors="replace")
                print(f"\r[DGRAM {ev.get('src')} | SNR {ev.get('snr_db')} dB] {txt}\n> ", end="", flush=True)
            elif et == "STATE":
                print(f"\r[LINK] State={ev.get('state')} Peer={ev.get('peer')}\n> ", end="", flush=True)

    threading.Thread(target=_event_printer, daemon=True).start()
    print(f"Connected to ohf-daemon at {args.host}:{args.port}. Type /status, /connect <CALL>, /cq <msg>, or text.")

    try:
        while True:
            line = input("> ")
            s = line.strip()
            if not s:
                continue
            if s.startswith("/quit"):
                break
            if s.startswith("/connect "):
                parts = s.split()
                cli.connect_peer(parts[1], gear=parts[2] if len(parts) >= 3 else None)
            elif s == "/disconnect":
                cli.disconnect_peer()
            elif s.startswith("/cq "):
                cli.send_dgram("CQ", s[4:].encode("utf-8"))
            elif s == "/id":
                cli.send_cmd({"cmd": "ID_NOW"})
            elif s == "/status":
                st = cli.get_status()
                print(
                    f"[STATUS] {st.get('callsign')} -> {st.get('peer')} ({st.get('state')}) | "
                    f"Gear={st.get('tx_gear')} ({st.get('tx_bps')} bps) | SNR={st.get('rx_snr_db')} dB | "
                    f"EVM={st.get('rx_evm_db')} dB | HARQ TX/RX={st.get('harq_repairs_tx')}/{st.get('harq_repairs_rx')} | "
                    f"ID due in {st.get('id_due_in_sec')}s"
                )
            else:
                cli.send_stream_data(CHAT_STREAM_ID, (line + "\n").encode("utf-8"))
    except (EOFError, KeyboardInterrupt):
        pass
    finally:
        stop.set()
        cli.close()
    return 0


# ---------------------------------------------------------------------------
# 3. `ohf-file` — Profile 1 Resumable Chunked File Transfer Client
# ---------------------------------------------------------------------------


def _file_send(args: argparse.Namespace) -> int:
    fpath = Path(args.file)
    stream_bytes, digest = pack_file_stream_payload(fpath)
    cli = L2ApiClient(args.host, args.port)
    try:
        st = cli.get_status()
        if st.get("state") != "CONNECTED":
            if not args.peer:
                raise SystemExit("Not connected; provide --peer <CALL>")
            cli.connect_peer(args.peer, gear=args.gear)
            deadline = time.monotonic() + 20.0
            while time.monotonic() < deadline:
                ev = cli.next_event(timeout=0.3)
                if ev and ev.get("event") == "STATE" and ev.get("state") == "CONNECTED":
                    break
            else:
                raise SystemExit("Timed out waiting for peer CONNECT")

        offset = int(args.resume_offset)
        cli.open_stream(
            FILE_STREAM_ID,
            name=fpath.name,
            compressible=not args.no_compress,
            urgent=False,
            resume_offset=offset,
        )
        print(f"[SEND] {fpath.name} ({len(stream_bytes)} B stream, sha256={digest[:12]}...) from offset {offset}")
        cli.send_stream_data(FILE_STREAM_ID, stream_bytes[offset:], fin=True)

        while True:
            ev = cli.next_event(timeout=0.3)
            if ev and ev.get("event") == "STREAM_RESUME_REQ" and ev.get("stream_id") == FILE_STREAM_ID:
                new_off = int(ev["rx_offset"])
                print(f"[SEND] Peer requested STREAM_RESUME at byte {new_off}")
                cli.open_stream(FILE_STREAM_ID, name=fpath.name, compressible=not args.no_compress, resume_offset=new_off)
                cli.send_stream_data(FILE_STREAM_ID, stream_bytes[new_off:], fin=True)
            st = cli.get_status()
            if st.get("tx_queue_bytes", 0) == 0 and st.get("in_flight_seq") is None:
                print(
                    f"[SEND] Transfer complete! Gear={st.get('tx_gear')} "
                    f"HARQ repairs={st.get('harq_repairs_tx')} Wire bytes={st.get('bytes_tx_wire')}"
                )
                return 0
    finally:
        cli.close()


def _file_recv(args: argparse.Namespace) -> int:
    out_dir = Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    part_path = out_dir / "incoming.ohf.part"
    buf = bytearray(part_path.read_bytes()) if part_path.exists() else bytearray()

    cli = L2ApiClient(args.host, args.port)
    try:
        cli.open_stream(FILE_STREAM_ID, name="recv", resume_offset=len(buf))
        if len(buf) > 0:
            print(f"[RECV] Existing partial transfer found ({len(buf)} bytes); will send STREAM_RESUME on connect.")
        print(f"[RECV] Waiting for Stream #{FILE_STREAM_ID} on {args.host}:{args.port}...")
        while True:
            ev = cli.next_event(timeout=0.5)
            if ev is None:
                continue
            if ev.get("event") == "STATE" and ev.get("state") == "CONNECTED" and len(buf) > 0:
                cli.send_cmd({"cmd": "STREAM_RESUME", "stream_id": FILE_STREAM_ID, "rx_offset": len(buf)})
            elif ev.get("event") == "STREAM_DATA" and ev.get("stream_id") == FILE_STREAM_ID:
                off = int(ev["offset"])
                chunk = base64.b64decode(ev["data_b64"])
                if off == len(buf):
                    buf.extend(chunk)
                    part_path.write_bytes(buf)
                print(f"[RECV] Received {len(buf)} bytes (fin={ev.get('fin')})")
                if ev.get("fin"):
                    name, size, sha, body, ok = unpack_file_stream_payload(bytes(buf))
                    dest = out_dir / Path(name).name
                    dest.write_bytes(body)
                    part_path.unlink(missing_ok=True)
                    print(f"[RECV] Saved {dest} ({size} B) | SHA-256={'PASS' if ok else 'FAIL'} ({sha[:12]}...)")
                    return 0 if ok else 1
    finally:
        cli.close()


def cli_file(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description="open-hf-2800 Profile 1 Resumable File Transfer")
    sub = p.add_subparsers(dest="cmd", required=True)

    ps = sub.add_parser("send", help="Send a file over L2 Stream #2")
    ps.add_argument("--host", default="127.0.0.1")
    ps.add_argument("--port", type=int, default=7350)
    ps.add_argument("--peer", default="")
    ps.add_argument("--file", required=True)
    ps.add_argument("--gear", default=None)
    ps.add_argument("--resume-offset", type=int, default=0)
    ps.add_argument("--no-compress", action="store_true")

    pr = sub.add_parser("recv", help="Receive a file over L2 Stream #2")
    pr.add_argument("--host", default="127.0.0.1")
    pr.add_argument("--port", type=int, default=7351)
    pr.add_argument("--out-dir", required=True)

    args = p.parse_args(argv)
    return _file_send(args) if args.cmd == "send" else _file_recv(args)
