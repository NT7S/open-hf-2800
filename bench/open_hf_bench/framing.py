"""Wire framing for open-hf-2800 Phase 2 bursts: robust 192-bit header + CRC-32 payload + § 97.119 ID."""

from __future__ import annotations

from dataclasses import dataclass
import struct
import zlib
import numpy as np


HEADER_MAGIC = 0x4F48  # 'OH' (open-hf-2800)
PROTOCOL_VERSION = 1
HEADER_BYTES = 24  # Exact 192 bits == K of N=576 R=1/3 QC-LDPC codeword!
# Struct layout (big-endian, 24 bytes total):
#   magic (H, 2B) | version (B, 1B) | gear_idx (B, 1B) | flags (B, 1B) | n_blocks (B, 1B) |
#   payload_len (H, 2B) | seq_num (H, 2B) | callsign (10s, 10B) | reserved (H, 2B) | crc16 (H, 2B)
_HDR_FMT_NOCRC = ">HBBBBHH10sH"
_HDR_FMT = ">HBBBBHH10sHH"
assert struct.calcsize(_HDR_FMT) == HEADER_BYTES


@dataclass(frozen=True)
class BurstHeader:
    """Self-describing burst header (always sent in rugged pi/2-BPSK R=1/3)."""

    gear_id: str  # 'G0'..'G7'
    narrow_mode: bool
    n_payload_blocks: int
    payload_len: int  # Exact user payload bytes (excluding 4-byte CRC-32)
    callsign: str = "NT7S"  # Mandatory 47 CFR § 97.119 Station ID
    seq_num: int = 0
    version: int = PROTOCOL_VERSION
    rv: int = 0  # Type-II IR-HARQ redundancy version (0=initial, 1=IR1, 2=IR2, 3=Chase refresh)


def crc16_ccitt(data: bytes) -> int:
    """Standard CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF)."""
    crc = 0xFFFF
    for b in data:
        crc ^= b << 8
        for _ in range(8):
            if crc & 0x8000:
                crc = ((crc << 1) ^ 0x1021) & 0xFFFF
            else:
                crc = (crc << 1) & 0xFFFF
    return crc


def bytes_to_bits(data: bytes) -> np.ndarray:
    """Convert bytes -> MSB-first uint8 bit array."""
    arr = np.frombuffer(data, dtype=np.uint8)
    return np.unpackbits(arr, bitorder="big")


def bits_to_bytes(bits: np.ndarray) -> bytes:
    """Convert MSB-first uint8 bit array (length divisible by 8) -> bytes."""
    b = np.asarray(bits, dtype=np.uint8)
    rem = (-len(b)) % 8
    if rem:
        b = np.concatenate([b, np.zeros(rem, dtype=np.uint8)])
    return np.packbits(b, bitorder="big").tobytes()


def pack_header(hdr: BurstHeader) -> bytes:
    """Serialize BurstHeader into exact 24 bytes (192 bits) with CRC-16."""
    gear_idx = int(hdr.gear_id[1:])
    flags = (0x01 if hdr.narrow_mode else 0x00) | ((hdr.rv & 0x03) << 1)
    call_bytes = hdr.callsign.upper().encode("ascii", errors="ignore")[:10].ljust(10, b" ")
    body = struct.pack(
        _HDR_FMT_NOCRC,
        HEADER_MAGIC,
        hdr.version,
        gear_idx,
        flags,
        hdr.n_payload_blocks,
        hdr.payload_len,
        hdr.seq_num & 0xFFFF,
        call_bytes,
        0,
    )
    crc = crc16_ccitt(body)
    return body + struct.pack(">H", crc)


def unpack_header(raw: bytes) -> tuple[BurstHeader | None, bool]:
    """Parse 24-byte BurstHeader and verify magic + CRC-16. Returns (header_or_None, crc_ok)."""
    if len(raw) != HEADER_BYTES:
        return None, False
    magic, ver, gear_idx, flags, n_blk, plen, seq, call_b, _res, rx_crc = struct.unpack(_HDR_FMT, raw)
    calc_crc = crc16_ccitt(raw[:-2])
    if rx_crc != calc_crc or magic != HEADER_MAGIC or ver != PROTOCOL_VERSION or not (0 <= gear_idx <= 7):
        return None, False
    callsign = call_b.decode("ascii", errors="replace").strip()
    hdr = BurstHeader(
        gear_id=f"G{gear_idx}",
        narrow_mode=bool(flags & 0x01),
        n_payload_blocks=n_blk,
        payload_len=plen,
        callsign=callsign,
        seq_num=seq,
        version=ver,
        rv=(flags >> 1) & 0x03,
    )
    return hdr, True


def pack_payload_with_crc32(payload: bytes) -> bytes:
    """Append standard IEEE CRC-32 (4 bytes, big-endian) to payload bytes."""
    crc = zlib.crc32(payload) & 0xFFFFFFFF
    return payload + struct.pack(">I", crc)


def unpack_payload_with_crc32(raw: bytes, payload_len: int) -> tuple[bytes, bool]:
    """Slice payload_len bytes + 4-byte CRC-32 and verify integrity."""
    if len(raw) < payload_len + 4:
        return b"", False
    data = raw[:payload_len]
    rx_crc = struct.unpack(">I", raw[payload_len : payload_len + 4])[0]
    calc_crc = zlib.crc32(data) & 0xFFFFFFFF
    return data, (rx_crc == calc_crc)
