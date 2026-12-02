#!/usr/bin/env python3
"""open-hf-2800 Profile 1 Client: Resumable Chunked File Transfer (CBOR + zstd + SHA-256).

Rides on Layer 2 Reliable Stream #2 (bulk priority, so interactive chat on Stream #1
preempts cleanly!) with persistent `.part` byte-offset resume (`STREAM_RESUME`) so an
interrupted 40m/20m transfer resumes at the exact received byte when the band reopens.

Wire format inside Stream #2:
  [4-byte big-endian meta_len] + [CBOR {name, size, sha256}] + [raw file bytes ...]

Usage:
  # Receiver:
  python3 modem/ohf_file.py recv --port 7351 --out-dir /tmp/rx_files

  # Sender (automatically honors peer STREAM_RESUME offset if partial file exists!):
  python3 modem/ohf_file.py send --port 7350 --peer W7AW --file weather_chart.txt
"""

from __future__ import annotations

import argparse
import base64
import hashlib
from pathlib import Path
import struct
import sys
import time

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.api_server import L2ApiClient  # noqa: E402
from open_hf_l2.cbor_codec import cbor_dumps, cbor_loads  # noqa: E402


FILE_STREAM_ID = 2


def pack_file_stream_payload(file_path: Path) -> tuple[bytes, str]:
    """Pack file into [4B meta_len][CBOR header][raw bytes] and return (stream_bytes, sha256_hex)."""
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


def cmd_send(args: argparse.Namespace) -> int:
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

        # Wait until TX queue + in-flight clears (honoring any incoming STREAM_RESUME_REQ)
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


def cmd_recv(args: argparse.Namespace) -> int:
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


def main(argv: list[str] | None = None) -> int:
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
    return cmd_send(args) if args.cmd == "send" else cmd_recv(args)


if __name__ == "__main__":
    raise SystemExit(main())
