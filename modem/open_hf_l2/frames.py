"""Layer 2 wire frame definitions for open-hf-2800 Phase 3.

All Layer 2 frames ride inside the Phase 2 BurstHeader + QC-LDPC/IR-HARQ PHY payload.
Every frame carries compact 6-byte src/dst callsign+SSID addressing (12 bytes total),
a 1-byte frame type, 1-byte flags (compression, EOT, narrow hint, RV), 1-byte stream_id,
and 2-byte frame sequence number (17-byte fixed header + body).

Frame types:
  - CONNECT / CONN_ACK / DISCONNECT: 1-RTT session establishment & graceful close (with EOT ID)
  - DATA: Multiplexed reliable stream chunk (with resumable 32-bit byte offset & optional zstd)
  - SACK: Selective ACK / HARQ NACK carrying:
      * last contiguous seq + SACK/NACK bitmask
      * requested HARQ redundancy version (RV1..RV3) for failed frame
      * closed-loop ACM feedback (measured SNR dB, EVM dB, recommended TX gear)
  - STREAM_RESUME: Explicit byte-offset resume handshake for interrupted transfers
  - DGRAM: Best-effort FEC-only datagram (CQ, beacon, APRS/telemetry, Codec2, zero ARQ)
  - ID_FRAME: Explicit 47 CFR § 97.119 cleartext ASCII station ID + optional grid/status
"""

from __future__ import annotations

from dataclasses import dataclass, field
from enum import IntEnum
import struct
from typing import Any

from .callsign import CallsignAddress, pack_callsign_6b, unpack_callsign_6b
from .cbor_codec import COMP_NONE, cbor_dumps, cbor_loads


L2_MAGIC_VER = 0x31  # Version 3, Subversion 1
# Fixed 18-byte L2 header:
#   ver (B) | ftype (B) | flags (B) | stream_id (B) | seq (H) | src (6s) | dst (6s)
_L2_HDR_FMT = ">BBBBH6s6s"
L2_HDR_BYTES = struct.calcsize(_L2_HDR_FMT)
assert L2_HDR_BYTES == 18

# Compact 7-byte binary SACK body (total SACK = 25 B -> 1 single G2 CW = 0.56s!):
#   ack_seq (H, 2B) | sack_bits (B, 1B: bit0=ok, bits1..2=next_rv, bits3..5=rec_gear 0..7, bit6=has_snr, bit7=has_evm) |
#   snr_c_db (h, 2B signed int16 in 0.01 dB) | evm_c_db (h, 2B signed int16 in 0.01 dB)
_SACK_BIN_FMT = ">HBhh"
_SACK_BIN_BYTES = struct.calcsize(_SACK_BIN_FMT)
assert _SACK_BIN_BYTES == 7


class FrameType(IntEnum):
    CONNECT = 0x01
    CONN_ACK = 0x02
    DATA = 0x03
    SACK = 0x04
    STREAM_RESUME = 0x05
    DGRAM = 0x06
    ID_FRAME = 0x07
    DISCONNECT = 0x08


class StreamID(IntEnum):
    """Canonical 1-byte Well-Known Layer 2 Application Port Registry (0..255).

    0..127   : Standard open-hf-2800 profiles / station personae
    128..254 : User-defined / experimental application sandbox
    255      : Extended service escape (reserved for future sub-protocol dispatch)
    """

    RAW_CQ = 0        # Raw unformatted CQ / general broadcast DGRAM
    CHAT = 1          # Interactive 1-to-1 DM (URGENT DATA) or Group/IRC talkgroup (DGRAM)
    FILE = 2          # Resumable chunked file transfer (CBOR header + SHA-256)
    BBS = 3           # Remote BBS / file-request RPC (LIST, GET, MAILBOX)
    IMAGE = 4         # Adaptive progressive images (data file transfer; wide Digital SSTV only in phone/image segments per §97.3(c)(2)-(3))
    WINLINK = 5       # Pat / Winlink B2F TNC bridge (WinlinkTncShim)
    VOICE = 6         # Reserved: Digital Voice (Codec2/FreeDV — phone emission, blocked on HF data segments per §97.305(c))
    TELEMETRY = 7     # Compact CBOR heartbeats, sensor telemetry, Maidenhead grid & SNR beacons
    IP_GATEWAY = 8    # Profile 2 Split-TCP PEP + ROHC/SCHC IP gateway (ohf-ipd)
    DTN = 9           # Profile 3 Cleartext Amateur DTN (BPv7 store-and-forward)
    QSO = 10          # Structured rapid QSO / POTA / SOTA / Contest exchanges (compact CBOR over DGRAM)
    APRS = 11         # Verbatim APRS TNC2 info payloads (zero CBOR tax for HF iGates & KISS bridges)
    EXTENDED = 255    # Reserved escape for future extended service multiplexing


# L2 flags bitfield:
#   bits 0..1: compression algorithm (0=none, 1=zstd, 2=zlib)
#   bit  2:    FIN (on DATA stream frames) / ACK_REQ (on connectionless DGRAM frames -> 1-shot SACK!)
#   bit  3:    EOT / explicit §97.119 ID flag
#   bit  4:    URGENT / high-priority interactive stream (e.g., chat)
#   bits 5..6: HARQ redundancy version (RV 0..3)
#   bit  7:    NARROW (on SACK: rec_gear 0..3 maps to 500 Hz ladder G0, N1, N2, N3)
FLAG_COMP_MASK = 0x03
FLAG_FIN = 0x04
FLAG_ACK_REQ = 0x04
FLAG_EOT_ID = 0x08
FLAG_URGENT = 0x10
FLAG_RV_SHIFT = 5
FLAG_RV_MASK = 0x03
FLAG_NARROW = 0x80


@dataclass
class L2Frame:
    """Decoded Layer 2 protocol frame."""

    ftype: FrameType
    src: CallsignAddress
    dst: CallsignAddress
    seq: int = 0
    stream_id: int = 0
    flags: int = 0
    # For DATA frames: explicit byte offset in stream + raw/compressed chunk bytes
    stream_offset: int = 0
    payload: bytes = b""
    # For control frames (CONNECT, CONN_ACK, SACK, STREAM_RESUME, ID_FRAME, DISCONNECT): CBOR dict
    meta: dict[str, Any] = field(default_factory=dict)

    @property
    def comp_alg(self) -> int:
        return self.flags & FLAG_COMP_MASK

    @property
    def is_fin(self) -> bool:
        return bool(self.flags & FLAG_FIN)

    @property
    def is_ack_req(self) -> bool:
        return self.ftype == FrameType.DGRAM and bool(self.flags & FLAG_ACK_REQ)

    @property
    def is_urgent(self) -> bool:
        return bool(self.flags & FLAG_URGENT)

    @property
    def is_narrow(self) -> bool:
        return bool(self.flags & FLAG_NARROW)

    @property
    def rv(self) -> int:
        return (self.flags >> FLAG_RV_SHIFT) & FLAG_RV_MASK


def make_flags(
    comp_alg: int = COMP_NONE,
    fin: bool = False,
    eot_id: bool = False,
    urgent: bool = False,
    rv: int = 0,
    ack_req: bool = False,
    narrow: bool = False,
) -> int:
    f = comp_alg & FLAG_COMP_MASK
    if fin or ack_req:
        f |= FLAG_FIN
    if eot_id:
        f |= FLAG_EOT_ID
    if urgent:
        f |= FLAG_URGENT
    f |= (rv & FLAG_RV_MASK) << FLAG_RV_SHIFT
    if narrow:
        f |= FLAG_NARROW
    return f


def pack_l2_frame(frame: L2Frame) -> bytes:
    """Serialize L2Frame to compact wire bytes."""
    flags_out = frame.flags & 0xFF
    sack_body: bytes | None = None
    if frame.ftype == FrameType.SACK and frame.meta:
        # Compact 7-byte binary SACK (25 B total wire frame -> 3x faster turnaround than verbose CBOR!)
        ack_seq = int(frame.meta.get("ack_seq", 0)) & 0xFFFF
        ok = 1 if frame.meta.get("ok", False) else 0
        next_rv = int(frame.meta.get("next_rv", 0)) & 0x03
        rec_g_s = str(frame.meta.get("rec_gear", "G2")).upper()
        if len(rec_g_s) == 2 and rec_g_s[0] == "N" and rec_g_s[1].isdigit():
            flags_out |= FLAG_NARROW
            rec_g_i = int(rec_g_s[1:]) & 0x07
        elif len(rec_g_s) == 2 and rec_g_s[0] == "G" and rec_g_s[1].isdigit():
            rec_g_i = int(rec_g_s[1:]) & 0x07
        else:
            rec_g_i = 2
        snr_v = frame.meta.get("snr")
        evm_v = frame.meta.get("evm")
        has_snr = 1 if snr_v is not None else 0
        has_evm = 1 if evm_v is not None else 0
        bits = (ok & 0x01) | (next_rv << 1) | ((rec_g_i & 0x07) << 3) | (has_snr << 6) | (has_evm << 7)
        snr_i = max(-32768, min(32767, int(round(float(snr_v) * 100.0)))) if has_snr else 0
        evm_i = max(-32768, min(32767, int(round(float(evm_v) * 100.0)))) if has_evm else 0
        sack_body = struct.pack(_SACK_BIN_FMT, ack_seq, bits, snr_i, evm_i)

    hdr = struct.pack(
        _L2_HDR_FMT,
        L2_MAGIC_VER,
        int(frame.ftype),
        flags_out,
        frame.stream_id & 0xFF,
        frame.seq & 0xFFFF,
        pack_callsign_6b(frame.src),
        pack_callsign_6b(frame.dst),
    )
    if frame.ftype == FrameType.DATA:
        # 4-byte unsigned stream byte offset + raw/compressed chunk bytes (zero CBOR tax on bulk data!)
        return hdr + struct.pack(">I", frame.stream_offset & 0xFFFFFFFF) + frame.payload
    if frame.ftype == FrameType.DGRAM:
        # Raw FEC-only datagram bytes (zero CBOR overhead)
        return hdr + frame.payload
    if sack_body is not None:
        return hdr + sack_body
    # Compact CBOR control body
    body = cbor_dumps(frame.meta) if frame.meta else b""
    return hdr + body


def unpack_l2_frame(raw: bytes) -> L2Frame:
    """Deserialize wire bytes into L2Frame."""
    if len(raw) < L2_HDR_BYTES:
        raise ValueError(f"L2 frame too short ({len(raw)} < {L2_HDR_BYTES})")
    ver, ft_i, flags, sid, seq, src_b, dst_b = struct.unpack_from(_L2_HDR_FMT, raw, 0)
    if ver != L2_MAGIC_VER:
        raise ValueError(f"Unsupported L2 version: 0x{ver:02x}")
    ftype = FrameType(ft_i)
    src = unpack_callsign_6b(src_b)
    dst = unpack_callsign_6b(dst_b)
    rest = raw[L2_HDR_BYTES:]

    if ftype == FrameType.DATA:
        if len(rest) < 4:
            raise ValueError("DATA frame missing 4-byte stream offset")
        offset = struct.unpack_from(">I", rest, 0)[0]
        return L2Frame(
            ftype=ftype,
            src=src,
            dst=dst,
            seq=seq,
            stream_id=sid,
            flags=flags,
            stream_offset=offset,
            payload=rest[4:],
        )
    if ftype == FrameType.DGRAM:
        return L2Frame(
            ftype=ftype,
            src=src,
            dst=dst,
            seq=seq,
            stream_id=sid,
            flags=flags,
            payload=rest,
        )
    if ftype == FrameType.SACK and len(rest) == _SACK_BIN_BYTES:
        ack_seq, bits, snr_i, evm_i = struct.unpack_from(_SACK_BIN_FMT, rest, 0)
        rec_g_i = (bits >> 3) & 0x07
        if (flags & FLAG_NARROW) and rec_g_i > 0:
            rec_g_str = f"N{rec_g_i}"
        else:
            rec_g_str = f"G{rec_g_i}"
        meta_s: dict[str, Any] = {
            "ack_seq": ack_seq,
            "ok": bool(bits & 0x01),
            "next_rv": (bits >> 1) & 0x03,
            "rec_gear": rec_g_str,
        }
        if bits & 0x40:
            meta_s["snr"] = round(snr_i / 100.0, 2)
        if bits & 0x80:
            meta_s["evm"] = round(evm_i / 100.0, 2)
        return L2Frame(
            ftype=ftype,
            src=src,
            dst=dst,
            seq=seq,
            stream_id=sid,
            flags=flags,
            meta=meta_s,
        )
    meta = cbor_loads(rest) if rest else {}
    if not isinstance(meta, dict):
        raise ValueError("Control frame CBOR body must be a dict")
    return L2Frame(
        ftype=ftype,
        src=src,
        dst=dst,
        seq=seq,
        stream_id=sid,
        flags=flags,
        meta=meta,
    )
