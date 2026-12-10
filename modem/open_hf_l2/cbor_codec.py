"""Zero-dependency RFC 8949 CBOR codec + open zstd/zlib compression framing.

100% public, cleartext, and auditable per 47 CFR § 97.309(a)(4) & § 97.113(a)(4).
Uses Python 3.14+ stdlib `compression.zstd` when available, with transparent
fallback to RFC 1950 `zlib` so older Python 3.11+ hosts interoperate cleanly.
"""

from __future__ import annotations

import math
import struct
import zlib
from typing import Any

try:
    from compression import zstd as _stdlib_zstd  # Python 3.14+
except ImportError:  # pragma: no cover
    _stdlib_zstd = None

try:
    import zstandard as _pypi_zstd  # Optional PyPI fallback on Python 3.10-3.13
except ImportError:  # pragma: no cover
    _pypi_zstd = None


COMP_NONE = 0
COMP_ZSTD = 1
COMP_ZLIB = 2

# Maximum decompressed size accepted for any single over-the-air L2 subframe (shared with Rust `cbor.rs`).
# Largest legal G7 subframe is 1,080 bytes; 16 KiB leaves ample headroom while blocking decompression bombs.
MAX_DECOMPRESSED_PAYLOAD_BYTES = 16_384


def has_zstd() -> bool:
    return (_stdlib_zstd is not None) or (_pypi_zstd is not None)


def supported_comp_names() -> list[str]:
    """Return ordered list of supported open compression algorithms for L2 CONNECT negotiation."""
    return ["zstd", "zlib"] if has_zstd() else ["zlib"]


def _zstd_compress(data: bytes) -> bytes:
    if _stdlib_zstd is not None:
        return _stdlib_zstd.compress(data, level=3)
    if _pypi_zstd is not None:
        return _pypi_zstd.ZstdCompressor(level=3).compress(data)
    raise RuntimeError("zstd unavailable")


def _zstd_decompress(data: bytes, max_bytes: int = MAX_DECOMPRESSED_PAYLOAD_BYTES) -> bytes:
    if _stdlib_zstd is not None:
        dobj = _stdlib_zstd.ZstdDecompressor()
        out = dobj.decompress(data, max_length=max_bytes + 1)
        if len(out) > max_bytes:
            raise ValueError(f"Decompressed zstd payload exceeds {max_bytes}-byte safety cap")
        if not dobj.eof:
            raise ValueError("Truncated zstd frame")
        return out
    if _pypi_zstd is not None:
        dobj = _pypi_zstd.ZstdDecompressor()
        # Bounded read first: caps memory before anything is fully decoded.
        with dobj.stream_reader(data) as reader:
            out = reader.read(max_bytes + 1)
        if len(out) > max_bytes:
            raise ValueError(f"Decompressed zstd payload exceeds {max_bytes}-byte safety cap")
        # stream_reader returns partial (even empty) output for a truncated frame without raising. The first
        # frame is now known to fit the cap, so decode it again with decompressobj, which reports `eof`.
        dobj2 = _pypi_zstd.ZstdDecompressor().decompressobj()
        out = dobj2.decompress(data)
        if len(out) > max_bytes:
            raise ValueError(f"Decompressed zstd payload exceeds {max_bytes}-byte safety cap")
        if not dobj2.eof:
            raise ValueError("Truncated zstd frame")
        return out
    raise RuntimeError("Payload requires zstd (Python 3.14+ or `pip install zstandard`)")


def compress_payload(data: bytes, prefer_zstd: bool = True, min_gain_bytes: int = 4) -> tuple[bytes, int]:
    """Compress payload only if it yields at least `min_gain_bytes` reduction.

    Returns (encoded_bytes, comp_alg_id) where comp_alg_id in {COMP_NONE, COMP_ZSTD, COMP_ZLIB}.
    Pre-compressed files (JPEG, WebP, Codec2, zip) automatically stay COMP_NONE.
    """
    if len(data) < 24:
        return data, COMP_NONE
    if prefer_zstd and has_zstd():
        comp = _zstd_compress(data)
        if len(comp) + min_gain_bytes <= len(data):
            return comp, COMP_ZSTD
        return data, COMP_NONE
    comp = zlib.compress(data, level=6)
    if len(comp) + min_gain_bytes <= len(data):
        return comp, COMP_ZLIB
    return data, COMP_NONE


def decompress_payload(data: bytes, alg: int, max_bytes: int = MAX_DECOMPRESSED_PAYLOAD_BYTES) -> bytes:
    """Decompress payload according to algorithm tag, rejecting outputs larger than `max_bytes`."""
    if alg == COMP_NONE:
        if len(data) > max_bytes:
            raise ValueError(f"Payload exceeds {max_bytes}-byte safety cap")
        return data
    if alg == COMP_ZSTD:
        return _zstd_decompress(data, max_bytes=max_bytes)
    if alg == COMP_ZLIB:
        dobj = zlib.decompressobj()
        out = dobj.decompress(data, max_bytes + 1)
        if len(out) <= max_bytes:
            out += dobj.flush(max_bytes + 1 - len(out))
        if len(out) > max_bytes or dobj.unconsumed_tail or not dobj.eof:
            raise ValueError(f"Decompressed zlib payload exceeds {max_bytes}-byte safety cap")
        return out
    raise ValueError(f"Unknown compression algorithm tag: {alg}")


# ---------------------------------------------------------------------------
# Minimal RFC 8949 Canonical CBOR Encoder / Decoder (zero external deps)
# Supports: int, bytes, str, list/tuple, dict, bool, None, float64
# ---------------------------------------------------------------------------


def _encode_head(major: int, val: int) -> bytes:
    mt = major << 5
    if val < 24:
        return bytes([mt | val])
    if val < 0x100:
        return struct.pack(">BB", mt | 24, val)
    if val < 0x10000:
        return struct.pack(">BH", mt | 25, val)
    if val < 0x100000000:
        return struct.pack(">BI", mt | 26, val)
    return struct.pack(">BQ", mt | 27, val)


def _cbor_encode(obj: Any, out: bytearray) -> None:
    if obj is None:
        out.append(0xF6)
    elif obj is False:
        out.append(0xF4)
    elif obj is True:
        out.append(0xF5)
    elif isinstance(obj, int):
        if obj >= 0:
            out.extend(_encode_head(0, obj))
        else:
            out.extend(_encode_head(1, -1 - obj))
    elif isinstance(obj, (bytes, bytearray, memoryview)):
        b = bytes(obj)
        out.extend(_encode_head(2, len(b)))
        out.extend(b)
    elif isinstance(obj, str):
        b = obj.encode("utf-8")
        out.extend(_encode_head(3, len(b)))
        out.extend(b)
    elif isinstance(obj, (list, tuple)):
        out.extend(_encode_head(4, len(obj)))
        for item in obj:
            _cbor_encode(item, out)
    elif isinstance(obj, dict):
        out.extend(_encode_head(5, len(obj)))
        for k, v in obj.items():
            _cbor_encode(k, out)
            _cbor_encode(v, out)
    elif isinstance(obj, float):
        if math.isnan(obj):
            out.extend(b"\xf9\x7e\x00")
        else:
            out.append(0xFB)
            out.extend(struct.pack(">d", obj))
    else:
        raise TypeError(f"Unsupported CBOR type: {type(obj).__name__}")


def cbor_dumps(obj: Any) -> bytes:
    """Serialize Python object to compact RFC 8949 CBOR bytes."""
    buf = bytearray()
    _cbor_encode(obj, buf)
    return bytes(buf)


def _read_arg(buf: bytes, pos: int, ai: int) -> tuple[int, int]:
    if ai < 24:
        return ai, pos
    if ai == 24:
        return buf[pos], pos + 1
    if ai == 25:
        return struct.unpack_from(">H", buf, pos)[0], pos + 2
    if ai == 26:
        return struct.unpack_from(">I", buf, pos)[0], pos + 4
    if ai == 27:
        return struct.unpack_from(">Q", buf, pos)[0], pos + 8
    raise ValueError(f"Unsupported CBOR additional info: {ai}")


def _cbor_decode(buf: bytes, pos: int) -> tuple[Any, int]:
    if pos >= len(buf):
        raise ValueError("Truncated CBOR input")
    ib = buf[pos]
    pos += 1
    major = ib >> 5
    ai = ib & 0x1F

    if major == 0:
        return _read_arg(buf, pos, ai)
    if major == 1:
        val, pos = _read_arg(buf, pos, ai)
        return -1 - val, pos
    if major == 2:
        n, pos = _read_arg(buf, pos, ai)
        if pos + n > len(buf):
            raise ValueError("Truncated CBOR byte string")
        return buf[pos : pos + n], pos + n
    if major == 3:
        n, pos = _read_arg(buf, pos, ai)
        if pos + n > len(buf):
            raise ValueError("Truncated CBOR text string")
        return buf[pos : pos + n].decode("utf-8"), pos + n
    if major == 4:
        n, pos = _read_arg(buf, pos, ai)
        arr = []
        for _ in range(n):
            v, pos = _cbor_decode(buf, pos)
            arr.append(v)
        return arr, pos
    if major == 5:
        n, pos = _read_arg(buf, pos, ai)
        d: dict[Any, Any] = {}
        for _ in range(n):
            k, pos = _cbor_decode(buf, pos)
            v, pos = _cbor_decode(buf, pos)
            d[k] = v
        return d, pos
    if major == 7:
        if ai == 20:
            return False, pos
        if ai == 21:
            return True, pos
        if ai == 22:
            return None, pos
        if ai == 25:
            # IEEE 754 half-precision (minimal NaN / float support)
            raw = struct.unpack_from(">H", buf, pos)[0]
            if (raw & 0x7FFF) == 0x7E00:
                return float("nan"), pos + 2
            return struct.unpack(">e", buf[pos : pos + 2])[0], pos + 2
        if ai == 26:
            return struct.unpack_from(">f", buf, pos)[0], pos + 4
        if ai == 27:
            return struct.unpack_from(">d", buf, pos)[0], pos + 8
    raise ValueError(f"Unsupported CBOR major={major} ai={ai}")


def cbor_loads(data: bytes) -> Any:
    """Deserialize RFC 8949 CBOR bytes into Python objects."""
    val, pos = _cbor_decode(data, 0)
    if pos != len(data):
        raise ValueError(f"Trailing bytes after CBOR object ({len(data) - pos} extra)")
    return val
