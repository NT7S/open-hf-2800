#!/usr/bin/env python3
"""open-hf-2800 Phase 3 Live Layer 2 Modem Daemon.

Bridges a real transceiver (PipeWire + CI-V / rigctld / VOX PTT) or UDP loopback
to the Layer 2 Link API (TCP JSON-lines) and the Pat/Winlink B2F TCP TNC shim.

Examples:
  # Two local daemons over UDP loopback (Station A & Station B):
  python3 modem/ohf_daemon.py --callsign NT7S --backend udp --udp-bind 127.0.0.1:9100 --udp-peer 127.0.0.1:9101 --api-port 7350 --tnc-ctrl-port 8300 --tnc-data-port 8301
  python3 modem/ohf_daemon.py --callsign W7AW --backend udp --udp-bind 127.0.0.1:9101 --udp-peer 127.0.0.1:9100 --api-port 7351 --tnc-ctrl-port 8302 --tnc-data-port 8303

  # Live IC-7300 on Linux PipeWire + CI-V PTT (19200 baud):
  python3 modem/ohf_daemon.py --callsign NT7S --backend pipewire \
    --sink alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo \
    --source alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo \
    --ptt civ --civ-port /dev/ttyUSB0 --civ-baud 19200
"""

from __future__ import annotations

import argparse
from pathlib import Path
import signal
import sys
import time

_THIS_DIR = Path(__file__).resolve().parent
if str(_THIS_DIR) not in sys.path:
    sys.path.insert(0, str(_THIS_DIR))

from open_hf_l2.api_server import L2ApiServer  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.rig_io import (  # noqa: E402
    BaseRigBackend,
    CivPtt,
    PipeWireCivBackend,
    RigctldPtt,
    UdpAudioBackend,
    VoxPtt,
)
from open_hf_l2.winlink_shim import WinlinkTncShim  # noqa: E402


def _parse_host_port(spec: str) -> tuple[str, int]:
    host, port_s = spec.rsplit(":", 1)
    return host, int(port_s)


def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="open-hf-2800 Phase 3 Live Layer 2 Modem Daemon")
    p.add_argument("--callsign", required=True, help="Station callsign (e.g. NT7S or NT7S-1) for § 97.119 ID")
    p.add_argument("--backend", choices=["udp", "pipewire"], default="udp", help="Audio/PTT backend")
    # UDP loopback args
    p.add_argument("--udp-bind", default="127.0.0.1:9100", help="UDP bind host:port")
    p.add_argument("--udp-peer", default="127.0.0.1:9101", help="UDP peer host:port")
    # PipeWire + PTT args
    p.add_argument("--sink", default="", help="PipeWire TX sink name (e.g. IC-7300 USB Audio)")
    p.add_argument("--source", default="", help="PipeWire RX source name")
    p.add_argument("--ptt", choices=["vox", "civ", "rigctld"], default="vox", help="PTT driver for pipewire backend")
    p.add_argument("--civ-port", default="/dev/ttyUSB0", help="Icom CI-V serial port")
    p.add_argument("--civ-baud", type=int, default=19200, help="Icom CI-V baud rate")
    p.add_argument("--civ-addr", default="0x94", help="Icom CI-V rig address in hex (0x94=IC-7300, 0xA4=IC-705)")
    p.add_argument("--rigctld-host", default="127.0.0.1", help="Hamlib rigctld host")
    p.add_argument("--rigctld-port", type=int, default=4532, help="Hamlib rigctld port")
    # ACM & framing args
    p.add_argument("--initial-gear", default="G2", help="Initial ACM gear (G0..G7)")
    p.add_argument("--min-gear", default="G0", help="Minimum ACM gear")
    p.add_argument("--max-gear", default="G7", help="Maximum ACM gear")
    p.add_argument("--ack-timeout", type=float, default=4.0, help="ARQ/HARQ ACK timeout in seconds")
    # API & Winlink TNC ports
    p.add_argument("--host", default="127.0.0.1", help="Local bind host for L2 API and Winlink TNC")
    p.add_argument("--api-port", type=int, default=7350, help="Layer 2 Link API TCP port")
    p.add_argument("--tnc-ctrl-port", type=int, default=8300, help="Pat/Winlink TNC control TCP port (0 to disable)")
    p.add_argument("--tnc-data-port", type=int, default=8301, help="Pat/Winlink TNC data TCP port")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    backend: BaseRigBackend
    if args.backend == "udp":
        bh, bp = _parse_host_port(args.udp_bind)
        ph, pp = _parse_host_port(args.udp_peer)
        backend = UdpAudioBackend(bh, bp, ph, pp)
    else:
        if not args.sink or not args.source:
            raise SystemExit("--sink and --source are required for --backend pipewire")
        if args.ptt == "civ":
            ptt = CivPtt(args.civ_port, baud=args.civ_baud, rig_addr=int(args.civ_addr, 0))
        elif args.ptt == "rigctld":
            ptt = RigctldPtt(args.rigctld_host, args.rigctld_port)
        else:
            ptt = VoxPtt()
        backend = PipeWireCivBackend(args.sink, args.source, ptt=ptt)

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
        f"[ohf-daemon] Callsign={engine.local_addr.format()} | Backend={args.backend} | "
        f"Gear={args.initial_gear}..{args.max_gear} | L2-API={args.host}:{api.bound_port}"
        + (f" | Winlink-TNC={args.host}:{tnc.bound_ctrl_port}/{tnc.bound_data_port}" if tnc else ""),
        flush=True,
    )

    stop_flag = False

    def _sig(_signum: int, _frame: object) -> None:
        nonlocal stop_flag
        stop_flag = True

    signal.signal(signal.SIGINT, _sig)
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


if __name__ == "__main__":
    raise SystemExit(main())
