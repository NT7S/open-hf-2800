#!/usr/bin/env python3
"""open-hf-2800 Profile 1 Client: Interactive Keyboard-to-Keyboard HF Chat + Telemetry HUD.

Connects to a local `ohf_daemon.py` over the Layer 2 Link API TCP port and uses
URGENT Stream #1 (preempting bulk file transfers!) plus FEC-only CQ datagrams.

Commands:
  /connect <CALL> [G0..G7]   Initiate 1-RTT L2 session
  /disconnect                Graceful disconnect with § 97.119 EOT ID
  /cq <message>              Send single-shot FEC-only CQ datagram (zero ARQ)
  /status                    Show current gear, SNR, EVM, HARQ & ID timer
  /id                        Transmit explicit § 97.119 station ID
  /quit                      Exit chat client
"""

from __future__ import annotations

import argparse
import base64
from pathlib import Path
import sys
import threading

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.api_server import L2ApiClient  # noqa: E402


CHAT_STREAM_ID = 1


def main(argv: list[str] | None = None) -> int:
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
    print(f"Connected to ohf_daemon at {args.host}:{args.port}. Type /status, /connect <CALL>, /cq <msg>, or text.")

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


if __name__ == "__main__":
    raise SystemExit(main())
