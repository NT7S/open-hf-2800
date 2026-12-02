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


class FrameType(IntEnum):
    CONNECT = 0x01
    CONN_ACK = 0x02
    DATA = 0x03
    SACK = 0x04
    STREAM_RESUME = 0x05
    DGRAM = 0x06
    ID_FRAME = 0x07
    DISCONNECT = 0x08


# L2 flags bitfield:
#   bits 0..1: compression algorithm (0=none, 1=zstd, 2=zlib)
#   bit  2:    FIN / end-of-stream
#   bit  3:    EOT / explicit §97.119 ID flag
#   bit  4:    URGENT / high-priority interactive stream (e.g., chat)
#   bits 5..6: HARQ redundancy version (RV 0..3)
FLAG_COMP_MASK = 0x03
FLAG_FIN = 0x04
FLAG_EOT_ID = 0x08
FLAG_URGENT = 0x10
FLAG_RV_SHIFT = 5
FLAG_RV_MASK = 0x03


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
    def is_urgent(self) -> bool:
        return bool(self.flags & FLAG_URGENT)

    @property
    def rv(self) -> int:
        return (self.flags >> FLAG_RV_SHIFT) & FLAG_RV_MASK


def make_flags(
    comp_alg: int = COMP_NONE,
    fin: bool = False,
    eot_id: bool = False,
    urgent: bool = False,
    rv: int = 0,
) -> int:
    f = comp_alg & FLAG_COMP_MASK
    if fin:
        f |= FLAG_FIN
    if eot_id:
        f |= FLAG_EOT_ID
    if urgent:
        f |= FLAG_URGENT
    f |= (rv & FLAG_RV_MASK) << FLAG_RV_SHIFT
    return f


def pack_l2_frame(frame: L2Frame) -> bytes:
    """Serialize L2Frame to compact wire bytes."""
    hdr = struct.pack(
        _L2_HDR_FMT,
        L2_MAGIC_VER,
        int(frame.ftype),
        frame.flags & 0xFF,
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
