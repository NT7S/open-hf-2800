#!/usr/bin/env python3
"""Export canonical L1 v2 (0x42) and L2 v2 (0x32) golden test vectors for the native Rust workspace.

Writes:
  - native/test_vectors/golden_l1_l2_v2.json

Uses the frozen Python Phase 3 stack (sim/, bench/, modem/) as the single source of truth so
native Rust crates (`ohf-phy`, `ohf-l2`, `ohf-proto`) can prove 100% bit-exact wire parity.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys

import numpy as np

SCRIPT_DIR = Path(__file__).resolve().parent
NATIVE_DIR = SCRIPT_DIR.parent
REPO_ROOT = NATIVE_DIR.parent
for _p in (REPO_ROOT / "sim", REPO_ROOT / "bench", REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.fec import get_ldpc_code  # noqa: E402
from open_hf_sim.l1_tables import (  # noqa: E402
    L1_WIRE_VERSION,
    closed_form_interleaver,
    lfsr_filler_bits,
    lfsr_preamble_symbols,
)
from open_hf_bench.framing import (  # noqa: E402
    HEADER_BYTES,
    BeaconCaps,
    BeaconInfo,
    BurstHeader,
    pack_header,
)
from open_hf_l2.callsign import CallsignAddress, pack_callsign_8b  # noqa: E402
from open_hf_l2.frames import (  # noqa: E402
    DGRAM_HDR_BYTES,
    L2_HDR_BYTES,
    L2_MAGIC_VER,
    FrameType,
    L2Frame,
    StreamID,
    SubFrame,
    make_flags,
    pack_l2_frame,
)
from open_hf_l2.harq import get_ir_harq_codec  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402


def _sha256_bytes(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


def _sha256_complex(arr: np.ndarray) -> str:
    q = np.round(np.column_stack([arr.real, arr.imag]) * 1e6).astype(np.int64)
    return _sha256_bytes(q.tobytes())


def export_all() -> dict:
    out: dict = {
        "schema_version": 1,
        "l1_wire_version": L1_WIRE_VERSION,
        "l1_header_bytes": HEADER_BYTES,
        "l2_magic_ver": L2_MAGIC_VER,
        "l2_header_bytes": L2_HDR_BYTES,
        "l2_dgram_header_bytes": DGRAM_HDR_BYTES,
    }

    # 1. 8-byte 11-char callsigns
    cs_list = [
        "NT7S",
        "NT7S-1",
        "NT7S-15",
        "KH6/W1ABC",
        "KH6/W1ABC-7",
        "VP2E/W1AB/P",
        "VP2E/W1AB/P-15",
        "CQ",
        "APRS",
        "IGATE",
        "BEACON",
        "ALL",
    ]
    out["callsigns"] = [
        {
            "text": cs,
            "normalized": CallsignAddress.parse(cs).format(),
            "broadcast": CallsignAddress.parse(cs).broadcast,
            "ssid": CallsignAddress.parse(cs).ssid,
            "hex": pack_callsign_8b(CallsignAddress.parse(cs)).hex(),
        }
        for cs in cs_list
    ]

    # 2. L1 v2 headers (normal & micro-beacons)
    hdr_cases = [
        (
            "wide_g4_rv0",
            BurstHeader(
                gear_id="G4",
                callsign="NT7S-7",
                n_payload_blocks=6,
                payload_len=49,
                seq_num=1234,
                rv=0,
                narrow_mode=False,
            ),
        ),
        (
            "narrow_n2_rv1",
            BurstHeader(
                gear_id="N2",
                callsign="KH6/W1ABC-3",
                n_payload_blocks=8,
                payload_len=22,
                seq_num=42,
                rv=1,
                narrow_mode=True,
            ),
        ),
        (
            "beacon_6char_narrow",
            BurstHeader(
                gear_id="G0",
                callsign="NT7S",
                n_payload_blocks=0,
                payload_len=0,
                seq_num=0,
                rv=0,
                narrow_mode=True,
                is_beacon=True,
                beacon=BeaconInfo(
                    grid="CN85kc",
                    pwr_dbm=40,
                    caps=int(BeaconCaps.POTA | BeaconCaps.WIDE | BeaconCaps.SPOTTER),
                    beacon_seq=173,
                ),
            ),
        ),
        (
            "beacon_4char_wide",
            BurstHeader(
                gear_id="G1",
                callsign="VP2E/W1AB/P",
                n_payload_blocks=0,
                payload_len=0,
                seq_num=0,
                rv=0,
                narrow_mode=False,
                is_beacon=True,
                beacon=BeaconInfo(
                    grid="FK88",
                    pwr_dbm=37,
                    caps=int(BeaconCaps.QRP | BeaconCaps.SOTA),
                    beacon_seq=7,
                ),
            ),
        ),
    ]
    out["l1_headers"] = {
        name: {
            "hex": pack_header(h).hex(),
            "gear_id": h.gear_id,
            "callsign": h.callsign,
            "n_payload_blocks": h.n_payload_blocks,
            "payload_len": h.payload_len,
            "seq_num": h.seq_num,
            "rv": h.rv,
            "narrow_mode": h.narrow_mode,
            "is_beacon": h.is_beacon,
            "beacon": (
                {
                    "grid": h.beacon.grid,
                    "pwr_dbm": h.beacon.pwr_dbm,
                    "caps": h.beacon.caps,
                    "beacon_seq": h.beacon.beacon_seq,
                }
                if h.beacon is not None
                else None
            ),
        }
        for name, h in hdr_cases
    }

    # 3. QC-LDPC & IR-HARQ vectors
    out["ldpc"] = {}
    for rate_lbl in ("1/4", "1/3", "1/2", "2/3", "3/4", "5/6"):
        code = get_ldpc_code(rate_lbl)
        info = np.array([((i * 7 + 3) >> 2) & 1 for i in range(code.k_bits)], dtype=np.uint8)
        coded = code.encode(info)
        coded_bytes = np.packbits(coded, bitorder="big").tobytes()
        out["ldpc"][rate_lbl] = {
            "k_bits": code.k_bits,
            "n_bits": code.n_bits,
            "coded_sha256": _sha256_bytes(coded_bytes),
            "coded_hex": coded_bytes.hex(),
        }

    out["harq"] = {}
    for rate_lbl in ("1/3", "1/2", "2/3", "3/4", "5/6"):
        codec = get_ir_harq_codec(rate_lbl)
        info = np.array([((i * 11 + 5) >> 1) & 1 for i in range(codec.k_bits)], dtype=np.uint8)
        out["harq"][rate_lbl] = {}
        for rv in (0, 1, 2, 3):
            cb = codec.encode_rv(info, rv=rv)
            raw = np.packbits(cb, bitorder="big").tobytes()
            out["harq"][rate_lbl][f"rv{rv}"] = {
                "n_bits": int(len(cb)),
                "sha256": _sha256_bytes(raw),
                "prefix_hex": raw[:16].hex(),
            }

    # 4. Interleavers, filler & preambles
    out["interleavers"] = {}
    for n_bits in (288, 576, 1152):
        for tag in (0, 1, 2, 3, 4):
            perm, _ = closed_form_interleaver(n_bits, tag=tag)
            out["interleavers"][f"N{n_bits}_tag{tag}"] = {
                "sha256": _sha256_bytes(perm.astype(np.int32).tobytes()),
                "first_16": perm[:16].tolist(),
            }
    out["filler"] = {
        f"rv{rv}": np.packbits(lfsr_filler_bits(128, rv=rv), bitorder="big").tobytes().hex()
        for rv in (0, 1, 2, 3)
    }
    out["preambles"] = {
        "wide_sha256": _sha256_complex(lfsr_preamble_symbols(False)),
        "narrow_sha256": _sha256_complex(lfsr_preamble_symbols(True)),
    }

    # 5. All 11 gears (G0..G7, N1..N3) end-to-end L1 bursts (rv=0 + rv=1)
    phy = HARQPhyModem()
    sample_msg = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73"
    out["bursts"] = {}
    for gid in ("G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3"):
        for rv in (0, 1):
            tx = phy.encode_harq_burst(sample_msg, gear_id=gid, callsign="NT7S-7", seq_num=1234, rv=rv)
            out["bursts"][f"{gid}_rv{rv}"] = {
                "header_hex": pack_header(tx.header).hex(),
                "n_payload_blocks": tx.header.n_payload_blocks,
                "n_bb_samples": int(len(tx.baseband_iq)),
                "bb_sha256": _sha256_complex(tx.baseband_iq),
            }

    # 6. L2 Wire v2 (0x32) frames
    src = CallsignAddress.parse("NT7S-1")
    dst = CallsignAddress.parse("KH6/W1ABC-2")
    l2_cases = {
        "connect": L2Frame(
            ftype=FrameType.CONNECT,
            src=src,
            dst=dst,
            seq=1,
            session_id=0x1234,
            flags=make_flags(narrow=False),
            meta={"caps": ["chat", "file", "winlink"], "comp": ["zstd", "zlib"], "max_gear": "G7"},
        ),
        "conn_ack": L2Frame(
            ftype=FrameType.CONN_ACK,
            src=dst,
            dst=src,
            seq=1,
            session_id=0x1234,
            flags=make_flags(narrow=False),
            meta={"caps": ["chat", "file"], "comp": "zlib", "rec_gear": "G4"},
        ),
        "conn_busy": L2Frame(
            ftype=FrameType.CONN_BUSY,
            src=dst,
            dst=CallsignAddress.parse("W7AW"),
            seq=9,
            session_id=0x1234,
            meta={"reason": "busy", "peer": "NT7S-1"},
        ),
        "data_urgent_chat": L2Frame(
            ftype=FrameType.DATA,
            src=src,
            dst=dst,
            seq=2,
            session_id=0x1234,
            stream_id=int(StreamID.CHAT),
            flags=make_flags(urgent=True, tx_epoch=1),
            stream_offset=0,
            payload="73 de NT7S 📻".encode("utf-8"),
        ),
        "data_burst_2sub": L2Frame(
            ftype=FrameType.DATA_BURST,
            src=src,
            dst=dst,
            seq=3,
            session_id=0x1234,
            stream_id=int(StreamID.FILE),
            flags=make_flags(),
            subframes=[
                SubFrame(stream_id=int(StreamID.FILE), flags=make_flags(), stream_offset=0, payload=b"HEAD" * 16),
                SubFrame(
                    stream_id=int(StreamID.FILE),
                    flags=make_flags(fin=True, tx_epoch=1),
                    stream_offset=64,
                    payload=b"TAIL" * 8,
                ),
            ],
        ),
        "sack_wide_partial": L2Frame(
            ftype=FrameType.SACK,
            src=dst,
            dst=src,
            seq=300,
            session_id=0xBEEF,
            meta={
                "ack_seq": 1234,
                "ack_bitmap": 0b1011,
                "sub_count": 4,
                "ok": False,
                "next_rv": 1,
                "snr": 14.5,
                "evm": -26.5,
                "rec_gear": "G4",
            },
        ),
        "sack_narrow_ok": L2Frame(
            ftype=FrameType.SACK,
            src=dst,
            dst=src,
            seq=301,
            session_id=0xBEEF,
            meta={
                "ack_seq": 1235,
                "ack_bitmap": 0x0001,
                "sub_count": 1,
                "ok": True,
                "next_rv": 0,
                "snr": 9.0,
                "evm": -22.0,
                "rec_gear": "N3",
            },
        ),
        "dgram_cq_ackreq": L2Frame(
            ftype=FrameType.DGRAM,
            src=src,
            dst=CallsignAddress.parse("IGATE"),
            seq=55,
            stream_id=int(StreamID.APRS),
            flags=make_flags(ack_req=True, rv=3),
            payload=b":SOTA     :K7POTA 14.115 USB-D{01",
        ),
        "id_frame": L2Frame(
            ftype=FrameType.ID_FRAME,
            src=src,
            dst=CallsignAddress.parse("ALL"),
            seq=99,
            session_id=0x1234,
            flags=make_flags(eot_id=True),
            meta={"callsign": "NT7S-1", "text": "DE NT7S-1 OPEN-HF-2800"},
        ),
    }
    out["l2_frames"] = {
        name: {
            "ftype": int(fr.ftype),
            "wire_len": len(pack_l2_frame(fr)),
            "wire_hex": pack_l2_frame(fr).hex(),
        }
        for name, fr in l2_cases.items()
    }

    return out


def main() -> int:
    vec = export_all()
    dest = NATIVE_DIR / "test_vectors" / "golden_l1_l2_v2.json"
    dest.parent.mkdir(parents=True, exist_ok=True)
    dest.write_text(json.dumps(vec, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"Wrote {dest} ({dest.stat().st_size:,} bytes): "
          f"{len(vec['callsigns'])} callsigns, {len(vec['l1_headers'])} L1 headers, "
          f"{len(vec['bursts'])} bursts across G0-G7/N1-N3, {len(vec['l2_frames'])} L2 frames.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
