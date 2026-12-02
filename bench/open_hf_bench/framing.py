"""Wire framing for open-hf-2800 bursts: robust 192-bit header + CRC-32 payload + § 97.119 ID + L1 Micro-Beacons."""

from __future__ import annotations

from dataclasses import dataclass
from enum import IntFlag
import struct
import zlib
import numpy as np


HEADER_MAGIC = 0x4F48  # 'OH' (open-hf-2800)
PROTOCOL_VERSION = 1
HEADER_BYTES = 24  # Exact 192 bits == K of N=576 R=1/3 QC-LDPC codeword!
# Struct layout (big-endian, 24 bytes total):
#   magic (H, 2B) | version (B, 1B) | gear_idx (B, 1B) | flags (B, 1B) | n_blocks (B, 1B) |
#   payload_len (H, 2B) | seq_num (H, 2B) | callsign (10s, 10B) | reserved (H, 2B) | crc16 (H, 2B)
# When flags bit 3 (HDR_FLAG_BEACON) is set and n_blocks == 0:
#   payload_len (2B) | seq_num (2B) | reserved (2B) carry a compact 48-bit Micro-Beacon payload:
#     bits  0..24 (25b): 6-char Maidenhead grid code (0..18,662,399; 0x1FFFFFF = none)
#     bit      25 ( 1b): grid_6char precision flag (1=6-char, 0=4-char)
#     bits 26..31 ( 6b): TX power in dBm (0..63 dBm, 1 mW .. 2 kW)
#     bits 32..39 ( 8b): BeaconCaps station capability bitmask
#     bits 40..47 ( 8b): rolling beacon_seq (0..255)
_HDR_FMT_NOCRC = ">HBBBBHH10sH"
_HDR_FMT = ">HBBBBHH10sHH"
assert struct.calcsize(_HDR_FMT) == HEADER_BYTES

HDR_FLAG_NARROW = 0x01
HDR_FLAG_RV_SHIFT = 1
HDR_FLAG_RV_MASK = 0x03
HDR_FLAG_BEACON = 0x08

# Wire gear_idx <-> gear_id table:
#   0..7  : Main ladder G0 (500 Hz BPSK 100 bps) + G1..G7 (Wide 2.76 kHz 600..10,500 bps)
#   8..10 : High-SNR 500 Hz Narrowband ladder N1..N3 (300 / 600 / 900 bps, 472 Hz OBW)
GEAR_ID_TO_IDX: dict[str, int] = {
    "G0": 0,
    "G1": 1,
    "G2": 2,
    "G3": 3,
    "G4": 4,
    "G5": 5,
    "G6": 6,
    "G7": 7,
    "N1": 8,
    "N2": 9,
    "N3": 10,
}
GEAR_IDX_TO_ID: dict[int, str] = {v: k for k, v in GEAR_ID_TO_IDX.items()}
_GRID_NONE = 0x1FFFFFF


class BeaconCaps(IntFlag):
    """8-bit station role/capability bitmask carried in Header-Only Micro-Beacons."""

    NONE = 0x00
    QRP = 0x01       # <= 10 W portable / QRP station
    POTA = 0x02      # Parks on the Air activator
    SOTA = 0x04      # Summits on the Air activator
    IGATE = 0x08     # APRS / Telemetry HF-to-Internet gateway
    BBS = 0x10       # Remote BBS / mailbox service active
    WINLINK = 0x20   # Winlink / Pat B2F gateway active
    WIDE = 0x40      # Station supports 2.76 kHz Wide gears (G1..G7)
    SPOTTER = 0x80   # Active propagation spotter / PSKReporter feed


@dataclass(frozen=True)
class BeaconInfo:
    """Decoded 48-bit Header-Only Micro-Beacon propagation payload."""

    grid: str = ""          # 4-char ('CN85') or 6-char ('CN85kc') Maidenhead locator
    pwr_dbm: int = 37       # TX power in dBm (0..63; 37 dBm = 5 W, 40 dBm = 10 W, 50 dBm = 100 W)
    caps: int = 0           # BeaconCaps bitmask
    beacon_seq: int = 0     # Rolling 8-bit beacon sequence (0..255)

    def caps_names(self) -> list[str]:
        return [flag.name for flag in BeaconCaps if flag != BeaconCaps.NONE and (self.caps & int(flag)) and flag.name]


def pack_maidenhead_grid(grid: str) -> tuple[int, bool]:
    """Encode 4-char ('CN85') or 6-char ('CN85kc') Maidenhead locator into (25-bit int, is_6char)."""
    g = grid.strip()
    if not g:
        return _GRID_NONE, False
    if len(g) == 4:
        g6 = g.upper() + "MM"
        is_6 = False
    elif len(g) >= 6:
        g6 = g[:6].upper()
        is_6 = True
    else:
        raise ValueError(f"Maidenhead grid must be empty, 4 chars, or 6 chars, got {grid!r}")

    f1 = ord(g6[0]) - ord("A")
    f2 = ord(g6[1]) - ord("A")
    s1 = ord(g6[2]) - ord("0")
    s2 = ord(g6[3]) - ord("0")
    u1 = ord(g6[4]) - ord("A")
    u2 = ord(g6[5]) - ord("A")
    if not (0 <= f1 < 18 and 0 <= f2 < 18 and 0 <= s1 < 10 and 0 <= s2 < 10 and 0 <= u1 < 24 and 0 <= u2 < 24):
        raise ValueError(f"Invalid Maidenhead grid locator: {grid!r}")
    code = ((((f1 * 18 + f2) * 10 + s1) * 10 + s2) * 24 + u1) * 24 + u2
    return code, is_6


def unpack_maidenhead_grid(code: int, is_6char: bool) -> str:
    """Decode (25-bit int, is_6char) back into 'CN85' or 'CN85kc' (or '' if unset)."""
    if code == _GRID_NONE or code >= 18 * 18 * 10 * 10 * 24 * 24:
        return ""
    v = int(code)
    v, u2 = divmod(v, 24)
    v, u1 = divmod(v, 24)
    v, s2 = divmod(v, 10)
    v, s1 = divmod(v, 10)
    f1, f2 = divmod(v, 18)
    base = f"{chr(ord('A') + f1)}{chr(ord('A') + f2)}{s1}{s2}"
    if is_6char:
        return f"{base}{chr(ord('a') + u1)}{chr(ord('a') + u2)}"
    return base


def pack_beacon_48b(info: BeaconInfo) -> tuple[int, int, int]:
    """Pack BeaconInfo into three 16-bit unsigned integers (word_hi, word_mid, word_lo)."""
    grid_code, is_6 = pack_maidenhead_grid(info.grid)
    pwr = max(0, min(63, int(info.pwr_dbm)))
    caps = int(info.caps) & 0xFF
    bseq = int(info.beacon_seq) & 0xFF
    word48 = (
        (grid_code & 0x1FFFFFF)
        | ((1 if is_6 else 0) << 25)
        | ((pwr & 0x3F) << 26)
        | (caps << 32)
        | (bseq << 40)
    )
    return (word48 >> 32) & 0xFFFF, (word48 >> 16) & 0xFFFF, word48 & 0xFFFF


def unpack_beacon_48b(word_hi: int, word_mid: int, word_lo: int) -> BeaconInfo:
    """Unpack three 16-bit unsigned integers from a beacon BurstHeader into BeaconInfo."""
    word48 = ((word_hi & 0xFFFF) << 32) | ((word_mid & 0xFFFF) << 16) | (word_lo & 0xFFFF)
    grid_code = word48 & 0x1FFFFFF
    is_6 = bool((word48 >> 25) & 0x01)
    pwr = (word48 >> 26) & 0x3F
    caps = (word48 >> 32) & 0xFF
    bseq = (word48 >> 40) & 0xFF
    return BeaconInfo(
        grid=unpack_maidenhead_grid(grid_code, is_6),
        pwr_dbm=pwr,
        caps=caps,
        beacon_seq=bseq,
    )


@dataclass(frozen=True)
class BurstHeader:
    """Self-describing burst header (always sent in rugged pi/2-BPSK R=1/3)."""

    gear_id: str  # 'G0'..'G7' or 'N1'..'N3'
    narrow_mode: bool
    n_payload_blocks: int
    payload_len: int  # Exact user payload bytes (excluding 4-byte CRC-32); 0 for Header-Only Micro-Beacon
    callsign: str = "NT7S"  # Mandatory 47 CFR § 97.119 Station ID
    seq_num: int = 0
    version: int = PROTOCOL_VERSION
    rv: int = 0  # Type-II IR-HARQ redundancy version (0=initial, 1=IR1, 2=IR2, 3=Chase refresh)
    is_beacon: bool = False  # True for Header-Only Micro-Beacon (n_payload_blocks == 0)
    beacon: BeaconInfo | None = None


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
    gid = hdr.gear_id.upper()
    if gid not in GEAR_ID_TO_IDX:
        raise ValueError(f"Unsupported gear_id: {hdr.gear_id!r}")
    gear_idx = GEAR_ID_TO_IDX[gid]
    flags = (
        (HDR_FLAG_NARROW if hdr.narrow_mode else 0x00)
        | ((hdr.rv & HDR_FLAG_RV_MASK) << HDR_FLAG_RV_SHIFT)
        | (HDR_FLAG_BEACON if hdr.is_beacon else 0x00)
    )
    call_bytes = hdr.callsign.upper().encode("ascii", errors="ignore")[:10].ljust(10, b" ")
    if hdr.is_beacon:
        binfo = hdr.beacon or BeaconInfo(beacon_seq=hdr.seq_num & 0xFF)
        w_hi, w_mid, w_lo = pack_beacon_48b(binfo)
        n_blk = 0
        plen_field, seq_field, res_field = w_hi, w_mid, w_lo
    else:
        n_blk = hdr.n_payload_blocks
        plen_field = hdr.payload_len
        seq_field = hdr.seq_num & 0xFFFF
        res_field = 0
    body = struct.pack(
        _HDR_FMT_NOCRC,
        HEADER_MAGIC,
        hdr.version,
        gear_idx,
        flags,
        n_blk,
        plen_field,
        seq_field,
        call_bytes,
        res_field,
    )
    crc = crc16_ccitt(body)
    return body + struct.pack(">H", crc)


def unpack_header(raw: bytes) -> tuple[BurstHeader | None, bool]:
    """Parse 24-byte BurstHeader and verify magic + CRC-16. Returns (header_or_None, crc_ok)."""
    if len(raw) != HEADER_BYTES:
        return None, False
    magic, ver, gear_idx, flags, n_blk, plen_field, seq_field, call_b, res_field, rx_crc = struct.unpack(_HDR_FMT, raw)
    calc_crc = crc16_ccitt(raw[:-2])
    if rx_crc != calc_crc or magic != HEADER_MAGIC or ver != PROTOCOL_VERSION or gear_idx not in GEAR_IDX_TO_ID:
        return None, False
    callsign = call_b.decode("ascii", errors="replace").strip()
    is_beacon = bool(flags & HDR_FLAG_BEACON) and (n_blk == 0)
    if is_beacon:
        binfo = unpack_beacon_48b(plen_field, seq_field, res_field)
        hdr = BurstHeader(
            gear_id=GEAR_IDX_TO_ID[gear_idx],
            narrow_mode=bool(flags & HDR_FLAG_NARROW),
            n_payload_blocks=0,
            payload_len=0,
            callsign=callsign,
            seq_num=binfo.beacon_seq,
            version=ver,
            rv=0,
            is_beacon=True,
            beacon=binfo,
        )
    else:
        hdr = BurstHeader(
            gear_id=GEAR_IDX_TO_ID[gear_idx],
            narrow_mode=bool(flags & HDR_FLAG_NARROW),
            n_payload_blocks=n_blk,
            payload_len=plen_field,
            callsign=callsign,
            seq_num=seq_field,
            version=ver,
            rv=(flags >> HDR_FLAG_RV_SHIFT) & HDR_FLAG_RV_MASK,
            is_beacon=False,
            beacon=None,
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
