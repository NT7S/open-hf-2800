#!/usr/bin/env python3
"""Safe Icom IC-7300 CI-V PTT + PipeWire 48 kHz USB-DATA audio transmitter for Phase 2 bench tests."""

from __future__ import annotations

import argparse
import fcntl
import os
from pathlib import Path
import select
import struct
import subprocess
import sys
import termios
import time

DEFAULT_SERIAL = "/dev/serial/by-id/usb-Silicon_Labs_CP2102_USB_to_UART_Bridge_Controller_IC-7300_02033760-if00-port0"
DEFAULT_SINK = "alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo"
BAUD_MAP = {
    9600: termios.B9600,
    19200: termios.B19200,
    38400: termios.B38400,
    57600: termios.B57600,
    115200: termios.B115200,
}
MODE_NAMES = {
    0x00: "LSB",
    0x01: "USB",
    0x02: "AM",
    0x03: "CW",
    0x04: "RTTY",
    0x05: "FM",
    0x07: "CW-R",
    0x08: "RTTY-R",
}


class CIVPort:
    """Minimal pure-Python stdlib Icom CI-V serial controller (no pyserial required)."""

    def __init__(self, device: str, baud: int = 19200, rig_addr: int = 0x94, pc_addr: int = 0xE0) -> None:
        self.device = device
        self.baud = baud
        self.rig_addr = rig_addr
        self.pc_addr = pc_addr
        self.fd: int | None = None

    def __enter__(self) -> "CIVPort":
        fd = os.open(self.device, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
        attrs = termios.tcgetattr(fd)
        attrs[0] = 0
        attrs[1] = 0
        attrs[2] = termios.CS8 | termios.CREAD | termios.CLOCAL
        attrs[3] = 0
        b_const = BAUD_MAP[self.baud]
        attrs[4] = b_const
        attrs[5] = b_const
        termios.tcsetattr(fd, termios.TCSANOW, attrs)
        try:
            # Drop DTR/RTS immediately so radios with USB SEND enabled don't key on open
            fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("I", termios.TIOCM_DTR | termios.TIOCM_RTS))
        except OSError:
            pass
        termios.tcflush(fd, termios.TCIOFLUSH)
        self.fd = fd
        return self

    def __exit__(self, exc_type, exc, tb) -> None:
        if self.fd is not None:
            try:
                # Failsafe: always guarantee PTT OFF on exit
                self.set_ptt(False)
            except Exception:
                pass
            os.close(self.fd)
            self.fd = None

    def _xfer(self, payload: bytes, timeout_s: float = 0.4) -> bytes | None:
        assert self.fd is not None
        termios.tcflush(self.fd, termios.TCIFLUSH)
        frame = bytes([0xFE, 0xFE, self.rig_addr, self.pc_addr]) + payload + bytes([0xFD])
        os.write(self.fd, frame)
        reply_hdr = bytes([0xFE, 0xFE, self.pc_addr, self.rig_addr])
        buf = b""
        t_end = time.monotonic() + timeout_s
        while time.monotonic() < t_end:
            r, _, _ = select.select([self.fd], [], [], 0.03)
            if r:
                buf += os.read(self.fd, 256)
                if reply_hdr in buf:
                    idx = buf.index(reply_hdr)
                    if 0xFD in buf[idx:]:
                        end = buf.index(0xFD, idx)
                        return buf[idx : end + 1]
        return None

    def read_freq_hz(self) -> int | None:
        resp = self._xfer(bytes([0x03]))
        if not resp or len(resp) < 11 or resp[4] != 0x03:
            return None
        hz = 0
        mult = 1
        for byte in resp[5:10]:
            hz += (byte & 0x0F) * mult
            mult *= 10
            hz += ((byte >> 4) & 0x0F) * mult
            mult *= 10
        return hz

    def set_freq_hz(self, freq_hz: int) -> bool:
        val = int(round(freq_hz))
        if val < 0:
            raise ValueError(f"Invalid frequency: {freq_hz}")
        bcd = bytearray(5)
        for i in range(5):
            lo = val % 10
            val //= 10
            hi = val % 10
            val //= 10
            bcd[i] = (hi << 4) | lo
        resp = self._xfer(bytes([0x05]) + bytes(bcd))
        return bool(resp and len(resp) >= 6 and resp[4] == 0xFB)

    def read_att_db(self) -> int | None:
        """Read Icom attenuator setting in dB (0 = OFF, 20 = ON on IC-7300/IC-705)."""
        resp = self._xfer(bytes([0x11]))
        if not resp or len(resp) < 7 or resp[4] != 0x11:
            return None
        b = resp[5]
        return ((b >> 4) & 0x0F) * 10 + (b & 0x0F)

    def set_att_db(self, db: int) -> bool:
        """Set Icom attenuator (0 = OFF, 20 = 20 dB ON on IC-7300/IC-705)."""
        bcd = ((int(db) // 10) << 4) | (int(db) % 10)
        resp = self._xfer(bytes([0x11, bcd]))
        return bool(resp and len(resp) >= 6 and resp[4] == 0xFB)

    def read_rfg(self) -> int | None:
        """Read Icom RF/SQL gain (0..255)."""
        resp = self._xfer(bytes([0x14, 0x02]))
        if not resp or len(resp) < 9 or resp[4] != 0x14 or resp[5] != 0x02:
            return None
        b1, b2 = resp[6], resp[7]
        return ((b1 >> 4) & 0x0F) * 1000 + (b1 & 0x0F) * 100 + ((b2 >> 4) & 0x0F) * 10 + (b2 & 0x0F)

    def set_rfg(self, val: int) -> bool:
        """Set Icom RF/SQL gain (0..255)."""
        v = max(0, min(255, int(val)))
        h, t, o = v // 100, (v % 100) // 10, v % 10
        resp = self._xfer(bytes([0x14, 0x02, h, (t << 4) | o]))
        return bool(resp and len(resp) >= 6 and resp[4] == 0xFB)

    def read_mode(self) -> tuple[str, bool]:
        resp_m = self._xfer(bytes([0x04]))
        mode_str = "UNKNOWN"
        if resp_m and len(resp_m) >= 7 and resp_m[4] == 0x04:
            mode_str = MODE_NAMES.get(resp_m[5], f"0x{resp_m[5]:02X}")
        resp_d = self._xfer(bytes([0x1A, 0x06]))
        data_on = bool(resp_d and len(resp_d) >= 8 and resp_d[6] == 0x01)
        return mode_str, data_on

    def set_ptt(self, tx_on: bool) -> bool:
        resp = self._xfer(bytes([0x1C, 0x00, 0x01 if tx_on else 0x00]))
        return bool(resp and len(resp) >= 6 and resp[4] == 0xFB)


def main() -> int:
    p = argparse.ArgumentParser(description="Safe IC-7300 CI-V PTT + PipeWire WAV transmitter")
    p.add_argument("--wav", type=Path, required=True, help="48 kHz WAV file to transmit")
    p.add_argument("--device", default=DEFAULT_SERIAL, help="IC-7300 CI-V serial device")
    p.add_argument("--baud", type=int, default=19200, choices=sorted(BAUD_MAP.keys()))
    p.add_argument("--addr", type=lambda s: int(s, 0), default=0x94, help="CI-V hex address (default 0x94)")
    p.add_argument("--sink", default=DEFAULT_SINK, help="PipeWire/PulseAudio playback sink")
    p.add_argument("--sink-vol", default=None, help="Optional PipeWire sink volume (e.g. '40%%' or '55%%')")
    p.add_argument("--ptt-lead-ms", type=float, default=150.0, help="Delay after PTT ON before audio starts")
    p.add_argument("--ptt-tail-ms", type=float, default=150.0, help="Delay after audio ends before PTT OFF")
    p.add_argument("--dry-run", action="store_true", help="Query rig frequency/mode only; do NOT key PTT or play audio")
    args = p.parse_args()

    if not args.wav.exists():
        raise SystemExit(f"WAV file not found: {args.wav}")

    if args.sink_vol:
        subprocess.run(["pactl", "set-sink-volume", args.sink, args.sink_vol], check=True)

    with CIVPort(args.device, baud=args.baud, rig_addr=args.addr) as civ:
        freq_hz = civ.read_freq_hz()
        if freq_hz is None:
            raise SystemExit(f"No CI-V response from IC-7300 on {args.device} at {args.baud} baud (addr 0x{args.addr:02X})")
        mode_str, data_on = civ.read_mode()
        mode_full = f"{mode_str}-D" if data_on else mode_str
        print(f"[IC-7300] Connected: {freq_hz/1e6:.6f} MHz | Mode: {mode_full} | WAV: {args.wav}", flush=True)

        if args.dry_run:
            print("[IC-7300] Dry-run complete (PTT not keyed).")
            return 0

        if not data_on:
            print("[WARN] Rig DATA mode appears OFF (not USB-D) — check DATA MOD = USB!", flush=True)

        print("[IC-7300] Keying PTT ON via CI-V...", flush=True)
        try:
            ok = civ.set_ptt(True)
            if not ok:
                raise RuntimeError("IC-7300 rejected CI-V PTT ON command!")
            time.sleep(args.ptt_lead_ms / 1000.0)
            t0 = time.monotonic()
            subprocess.run(["paplay", "-d", args.sink, str(args.wav)], check=True)
            dt = time.monotonic() - t0
            time.sleep(args.ptt_tail_ms / 1000.0)
            print(f"[IC-7300] Audio playback finished ({dt:.2f}s).", flush=True)
        finally:
            ok_off = civ.set_ptt(False)
            time.sleep(0.05)
            civ.set_ptt(False)
            print(f"[IC-7300] PTT OFF sent (ack={ok_off}).", flush=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
