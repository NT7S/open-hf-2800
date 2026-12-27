"""Wire framing for open-hf-2800 bursts: rugged 144-bit (R=1/4) v2 header + CRC-32 payload + § 97.119 ID + Micro-Beacons."""

from __future__ import annotations

from dataclasses import dataclass
from enum import IntFlag
import math
import struct
import zlib
import numpy as np


HEADER_MAGIC_NIBBLE = 0x40  # Upper nibble 'OH' marker (0x4x)
PROTOCOL_VERSION = 2        # L1 Wire Freeze v2 (Wave 3: fixed tables, 18B R=1/4 header, 24/16 narrow blocks)
HEADER_MAGIC_VER = HEADER_MAGIC_NIBBLE | (PROTOCOL_VERSION & 0x0F)  # 0x42
HEADER_BYTES = 18           # Exact 144 bits == K of N=576 R=1/4 QC-LDPC codeword!
# L1 v2 Struct layout (big-endian, 18 bytes = 144 bits total):
#   magic_ver (B, 1B: 0x42) | gear_flags (B, 1B: bits0..3=gear_idx, bits4..5=rv, bit6=narrow, bit7=beacon) |
#   callsign (8s, 8B: 58-bit base-38 11-char call + 4-bit SSID + 2 spare bits) |
#   n_blocks (B, 1B) | payload_len (H, 2B) | seq_num (H, 2B) | crc24 (3s, 3B: CRC-24Q)
# Micro-beacons have no payload, so they carry their 48-bit BeaconInfo in the fields they don't need: the low 40 bits
# in the last 5 body bytes, and beacon_seq in gear_flags bits0..5 (low 6 bits) and the 2 spare callsign bits (high 2).
_HDR_FMT_NOCRC = ">BB8sBHH"
assert struct.calcsize(_HDR_FMT_NOCRC) == HEADER_BYTES - 3

HDR_GEAR_MASK = 0x0F
HDR_RV_SHIFT = 4
HDR_RV_MASK = 0x03
HDR_FLAG_NARROW = 0x40
HDR_FLAG_BEACON = 0x80

# Base-38 callsign packing alphabet (same as modem/open_hf_l2/callsign.py): 38^11 < 2^58, + 4b SSID + 2b spare = 64b
_CALL_ALPHABET = " 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"
_CALL_BASE = len(_CALL_ALPHABET)
HDR_CALL_CHARS = 11
_CALL_CHAR_TO_VAL = {ch: i for i, ch in enumerate(_CALL_ALPHABET)}

# Wire gear_idx <-> gear_id table:
#   0..7  : Main ladder G0 (500 Hz BPSK 80 bps) + G1..G7 (Wide 2.76 kHz 600..10,500 bps)
#   8..15 : With HDR_FLAG_NARROW=1: Narrowband N1..N3 + Phase B N0, N1H, N2H, N4, N5
#   8     : With HDR_FLAG_NARROW=0: v0.7 intermediate wide gear G1H (2400 Bd QPSK R1/3, 1,200 bps)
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
    "N0": 11,
    "N1H": 12,
    "N2H": 13,
    "N4": 14,
    "N5": 15,
    "G1H": 16,
}
GEAR_IDX_TO_ID: dict[int, str] = {v: k for k, v in GEAR_ID_TO_IDX.items()}


def gear_id_to_wire_idx(gear_id: str) -> int:
    gid = gear_id.upper()
    if gid == "G1H":
        return 8
    return GEAR_ID_TO_IDX[gid]


def gear_id_from_wire(wire_idx: int, narrow: bool) -> str | None:
    if wire_idx < 0 or wire_idx > 15:
        return None
    if not narrow and wire_idx == 8:
        return "G1H"
    if not narrow and (wire_idx == 0 or wire_idx > 8):
        return None
    if narrow and wire_idx in (1, 2, 3, 4, 5, 6, 7):
        return None
    return GEAR_IDX_TO_ID.get(wire_idx)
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
    """Self-describing burst header (always sent in rugged pi/2-BPSK R=1/4)."""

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


def crc24q(data: bytes) -> int:
    """Standard CRC-24Q (RTCM/Galileo poly 0x1864CFB, init 0xB704CE) for L1 v2 BurstHeader."""
    crc = 0xB704CE
    for b in data:
        crc ^= b << 16
        for _ in range(8):
            crc <<= 1
            if crc & 0x1000000:
                crc ^= 0x1864CFB
    return crc & 0xFFFFFF


def _pack_hdr_callsign(callsign: str, spare: int = 0) -> bytes:
    """Pack an up to 11-char callsign + optional '-SSID' (0..15) + 2 spare bits into 8 bytes."""
    s = callsign.strip().upper()
    ssid = 0
    if "-" in s:
        base_s, ssid_s = s.rsplit("-", 1)
        if ssid_s.isdigit() and 0 <= int(ssid_s) <= 15:
            s, ssid = base_s.strip(), int(ssid_s)
    clean = "".join(ch for ch in s if ch in _CALL_CHAR_TO_VAL and ch != " ")
    if len(clean) > HDR_CALL_CHARS:
        # Never shorten a callsign: the burst would identify a different station (§ 97.119)
        raise ValueError(f"Callsign {callsign!r} is longer than {HDR_CALL_CHARS} characters")
    val = 0
    for ch in clean.ljust(HDR_CALL_CHARS, " "):
        val = val * _CALL_BASE + _CALL_CHAR_TO_VAL[ch]
    return ((val << 6) | (ssid << 2) | (spare & 0x03)).to_bytes(8, "big")


def _unpack_hdr_callsign(raw: bytes) -> tuple[str, int]:
    """Unpack the 8-byte header callsign field into (callsign[-SSID], 2 spare bits)."""
    word = int.from_bytes(raw, "big")
    ssid = (word >> 2) & 0x0F
    val = word >> 6
    chars = []
    for _ in range(HDR_CALL_CHARS):
        val, rem = divmod(val, _CALL_BASE)
        chars.append(_CALL_ALPHABET[rem])
    call = "".join(reversed(chars)).strip()
    return (f"{call}-{ssid}" if (call and ssid) else call), word & 0x03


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
    """Serialize BurstHeader into exact 18 bytes (144 bits) with CRC-24Q for L1 Wire v2 (R=1/4 LDPC)."""
    gid = hdr.gear_id.upper()
    if gid not in GEAR_ID_TO_IDX:
        raise ValueError(f"Unsupported gear_id: {hdr.gear_id!r}")
    magic_ver = HEADER_MAGIC_NIBBLE | (hdr.version & 0x0F)
    narrow_flag = HDR_FLAG_NARROW if hdr.narrow_mode else 0x00
    if hdr.is_beacon:
        w_hi, w_mid, w_lo = pack_beacon_48b(hdr.beacon or BeaconInfo(beacon_seq=hdr.seq_num & 0xFF))
        bseq, caps = w_hi >> 8, w_hi & 0xFF
        gear_flags = HDR_FLAG_BEACON | narrow_flag | (bseq & 0x3F)
        call = _pack_hdr_callsign(hdr.callsign, spare=bseq >> 6)
        body = struct.pack(_HDR_FMT_NOCRC, magic_ver, gear_flags, call, caps, w_mid, w_lo)
    else:
        gear_flags = (gear_id_to_wire_idx(gid) & HDR_GEAR_MASK) | ((hdr.rv & HDR_RV_MASK) << HDR_RV_SHIFT) | narrow_flag
        body = struct.pack(
            _HDR_FMT_NOCRC,
            magic_ver,
            gear_flags,
            _pack_hdr_callsign(hdr.callsign),
            hdr.n_payload_blocks,
            hdr.payload_len,
            hdr.seq_num & 0xFFFF,
        )
    crc = crc24q(body)
    return body + crc.to_bytes(3, "big")


def unpack_header(raw: bytes) -> tuple[BurstHeader | None, bool]:
    """Parse 18-byte L1 v2 BurstHeader and verify magic/version + CRC-24Q. Returns (header_or_None, crc_ok)."""
    if len(raw) != HEADER_BYTES:
        return None, False
    body = raw[:-3]
    rx_crc = int.from_bytes(raw[-3:], "big")
    if rx_crc != crc24q(body):
        return None, False
    magic_ver, gear_flags, call_b, n_blk, plen_field, seq_field = struct.unpack(_HDR_FMT_NOCRC, body)
    ver = magic_ver & 0x0F
    if (magic_ver & 0xF0) != HEADER_MAGIC_NIBBLE or ver != PROTOCOL_VERSION:
        return None, False
    callsign, spare = _unpack_hdr_callsign(call_b)
    narrow = bool(gear_flags & HDR_FLAG_NARROW)
    if gear_flags & HDR_FLAG_BEACON:
        bseq = (spare << 6) | (gear_flags & 0x3F)
        binfo = unpack_beacon_48b((bseq << 8) | n_blk, plen_field, seq_field)
        hdr = BurstHeader(
            gear_id="G0" if narrow else "G1",
            narrow_mode=narrow,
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
        gear_idx = gear_flags & HDR_GEAR_MASK
        gid = gear_id_from_wire(gear_idx, narrow)
        if gid is None:
            return None, False
        hdr = BurstHeader(
            gear_id=gid,
            narrow_mode=narrow,
            n_payload_blocks=n_blk,
            payload_len=plen_field,
            callsign=callsign,
            seq_num=seq_field,
            version=ver,
            rv=(gear_flags >> HDR_RV_SHIFT) & HDR_RV_MASK,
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


SHORT_SACK_BYTES = 12
SHORT_SACK_MAGIC_NIBBLE = 0xA0
SHORT_SACK_FAST_BLOCKS = 8
SHORT_SACK_ROBUST_BLOCKS = 12


@dataclass(frozen=True)
class ShortSack:
    """Compact 12-byte (96-bit) Narrowband Short-SACK (matches Rust `ohf_phy::ShortSack`)."""

    session_id: int
    ack_seq: int
    ok: bool
    next_rv: int
    sub_count: int
    ack_bitmap: int
    rec_gear: str
    snr_db: float | None = None
    evm_db: float | None = None
    robust_bpsk: bool = False


def pack_short_sack(ss: ShortSack) -> bytes:
    """Serialize ShortSack into exact 12 bytes (9-byte body + 3-byte big-endian CRC-24Q)."""
    g_idx = GEAR_ID_TO_IDX["G1"] if ss.rec_gear.upper() == "G1H" else GEAR_ID_TO_IDX[ss.rec_gear]
    b0 = (
        SHORT_SACK_MAGIC_NIBBLE
        | (0x08 if ss.ok else 0x00)
        | (0x04 if ss.robust_bpsk else 0x00)
        | (int(ss.next_rv) & 0x03)
    )
    b5 = ((int(ss.sub_count) & 0x0F) << 4) | (g_idx & 0x0F)
    b6 = int(ss.ack_bitmap) & 0xFF
    if ss.snr_db is not None and np.isfinite(ss.snr_db):
        b7 = int(max(0, min(254, math.floor((float(ss.snr_db) + 30.0) * 2.0 + 0.5))))
    else:
        b7 = 0xFF
    if ss.evm_db is not None and np.isfinite(ss.evm_db) and float(ss.evm_db) <= 0.0:
        b8 = int(max(0, min(254, math.floor((-float(ss.evm_db)) * 4.0 + 0.5))))
    else:
        b8 = 0xFF
    body = struct.pack(">BHHBBBB", b0, int(ss.session_id) & 0xFFFF, int(ss.ack_seq) & 0xFFFF, b5, b6, b7, b8)
    crc = crc24q(body)
    return body + bytes([(crc >> 16) & 0xFF, (crc >> 8) & 0xFF, crc & 0xFF])


def unpack_short_sack(raw: bytes) -> ShortSack | None:
    """Parse 12-byte ShortSack, verifying 0xA_ magic nibble, valid GearId, and CRC-24Q."""
    if len(raw) != SHORT_SACK_BYTES:
        return None
    body = raw[:9]
    rx_crc = (raw[9] << 16) | (raw[10] << 8) | raw[11]
    if rx_crc != crc24q(body):
        return None
    b0, session_id, ack_seq, b5, b6, b7, b8 = struct.unpack(">BHHBBBB", body)
    if (b0 & 0xF0) != SHORT_SACK_MAGIC_NIBBLE:
        return None
    rec_gear = GEAR_IDX_TO_ID.get(b5 & 0x0F)
    if rec_gear is None:
        return None
    snr_db = None if b7 == 0xFF else (float(b7) * 0.5 - 30.0)
    evm_db = None if b8 == 0xFF else -(float(b8) * 0.25)
    return ShortSack(
        session_id=session_id,
        ack_seq=ack_seq,
        ok=bool(b0 & 0x08),
        next_rv=b0 & 0x03,
        sub_count=(b5 >> 4) & 0x0F,
        ack_bitmap=b6,
        rec_gear=rec_gear,
        snr_db=snr_db,
        evm_db=evm_db,
        robust_bpsk=bool(b0 & 0x04),
    )
