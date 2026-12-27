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

from open_hf_sim.constellations import get_constellation  # noqa: E402
from open_hf_sim.fec import get_ldpc_code  # noqa: E402
from open_hf_sim.l1_tables import (  # noqa: E402
    L1_WIRE_VERSION,
    closed_form_interleaver,
    lfsr_filler_bits,
    lfsr_preamble_symbols,
)
from open_hf_bench.audio_io import BASEBAND_FS_HZ, write_cf32  # noqa: E402
from open_hf_bench.framing import (  # noqa: E402
    HEADER_BYTES,
    BeaconCaps,
    BeaconInfo,
    BurstHeader,
    ShortSack,
    pack_header,
    pack_short_sack,
)
from open_hf_bench.impairments import apply_cfo_and_sro  # noqa: E402
from open_hf_l2.callsign import CallsignAddress, pack_callsign_8b  # noqa: E402
from open_hf_l2.cw_id import cw_callsign_text, generate_cw_audio  # noqa: E402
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


def _sha256_real(arr: np.ndarray) -> str:
    q = np.round(np.asarray(arr, dtype=np.float64) * 1e6).astype(np.int64)
    return _sha256_bytes(q.tobytes())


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

    # 4b. Operational constellations (exact unit-energy points & labeling)
    out["constellations"] = {}
    for cname in ("pi2_bpsk", "qpsk", "8psk", "16apsk", "32apsk", "64apsk", "128apsk"):
        c = get_constellation(cname)
        out["constellations"][cname] = {
            "bits_per_symbol": int(c.bits_per_symbol),
            "pi2_rotate": bool(c.pi2_rotate),
            "points": [[float(p.real), float(p.imag)] for p in c.points],
        }

    # 5. All 17 gears (G0..G7, G1H, N0..N5) end-to-end L1 bursts (rv=0 + rv=1)
    phy = HARQPhyModem()
    sample_msg = b"CQ CQ DE NT7S OPEN-HF-2800 L1 V2 GOLDEN VECTOR 73"
    out["bursts"] = {}
    usb_check_keys = {"G0_rv0", "G1H_rv0", "G4_rv0", "N2_rv0", "N2H_rv0", "N5_rv0"}
    for gid in (
        "G0", "G1", "G1H", "G2", "G3", "G4", "G5", "G6", "G7",
        "N0", "N1", "N1H", "N2", "N2H", "N3", "N4", "N5",
    ):
        for rv in (0, 1):
            tx = phy.encode_harq_burst(sample_msg, gear_id=gid, callsign="NT7S-7", seq_num=1234, rv=rv)
            key = f"{gid}_rv{rv}"
            entry = {
                "header_hex": pack_header(tx.header).hex(),
                "n_payload_blocks": tx.header.n_payload_blocks,
                "n_bb_samples": int(len(tx.baseband_iq)),
                "bb_sha256": _sha256_complex(tx.baseband_iq),
            }
            if key in usb_check_keys:
                entry["n_usb_samples"] = int(len(tx.usb_audio))
                entry["usb_sha256"] = _sha256_real(tx.usb_audio)
            out["bursts"][key] = entry

    # 5a. OHF500 Phase B Compact Narrow Short-SACKs (Fast QPSK 1.48 s + Robust pi/2-BPSK 1.88 s)
    out["short_sacks"] = {}
    for sname, ss in (
        (
            "fast_qpsk",
            ShortSack(
                session_id=0x5150,
                ack_seq=73,
                ok=True,
                next_rv=0,
                sub_count=5,
                ack_bitmap=0,
                rec_gear="N2H",
                snr_db=13.5,
                evm_db=-16.5,
                robust_bpsk=False,
            ),
        ),
        (
            "robust_bpsk",
            ShortSack(
                session_id=0xBEEF,
                ack_seq=421,
                ok=False,
                next_rv=1,
                sub_count=6,
                ack_bitmap=0x2D,
                rec_gear="N0",
                snr_db=2.5,
                evm_db=-4.0,
                robust_bpsk=True,
            ),
        ),
    ):
        stx = phy.encode_narrow_short_sack(ss)
        out["short_sacks"][sname] = {
            "packed_hex": pack_short_sack(ss).hex(),
            "n_bb_samples": int(len(stx.baseband_iq)),
            "bb_sha256": _sha256_complex(stx.baseband_iq),
            "n_usb_samples": int(len(stx.usb_audio)),
            "usb_sha256": _sha256_real(stx.usb_audio),
        }

    # 5b. Full Header-Only Micro-Beacons (narrow & wide)
    out["beacons"] = {}
    for bname, bkwargs in (
        (
            "narrow_6char",
            dict(
                callsign="NT7S",
                grid="CN85kc",
                pwr_dbm=40,
                caps=int(BeaconCaps.POTA | BeaconCaps.WIDE | BeaconCaps.SPOTTER),
                seq_num=173,
                narrow_mode=True,
            ),
        ),
        (
            "wide_4char",
            dict(
                callsign="VP2E/W1AB/P",
                grid="FK88",
                pwr_dbm=37,
                caps=int(BeaconCaps.QRP | BeaconCaps.SOTA),
                seq_num=7,
                narrow_mode=False,
            ),
        ),
    ):
        btx = phy.encode_beacon(**bkwargs)
        out["beacons"][bname] = {
            "header_hex": pack_header(btx.header).hex(),
            "n_bb_samples": int(len(btx.baseband_iq)),
            "bb_sha256": _sha256_complex(btx.baseband_iq),
            "n_usb_samples": int(len(btx.usb_audio)),
            "usb_sha256": _sha256_real(btx.usb_audio),
        }

    # 5c. Raised-cosine CW ID (§ 97.119(b)(1)) golden vectors
    cw_wav = generate_cw_audio("DE NT7S")
    out["cw_id"] = {
        "callsign_texts": {
            "NT7S-1": cw_callsign_text("NT7S-1"),
            "KH6/W1ABC-7": cw_callsign_text("KH6/W1ABC-7"),
            "VP2E/W1AB/P": cw_callsign_text("VP2E/W1AB/P"),
        },
        "de_nt7s_default": {
            "text": "DE NT7S",
            "n_samples": int(len(cw_wav)),
            "rms": float(np.sqrt(np.mean(cw_wav ** 2))),
            "sha256": _sha256_real(cw_wav),
        },
    }

    # 5d. Python-TX -> Rust-RX impaired baseband fixtures (.cf32)
    rx_dir = NATIVE_DIR / "test_vectors" / "rx_fixtures"
    rx_dir.mkdir(parents=True, exist_ok=True)
    rng = np.random.default_rng(20261210)
    out["rx_fixtures"] = {}

    def _add_awgn_bb(sig: np.ndarray, snr_db: float, rng_obj: np.random.Generator) -> np.ndarray:
        # Reference SNR in 2.5 kHz noise BW at 19.2 kHz baseband sample rate
        sig_pwr = 1.0
        n0_per_hz = sig_pwr / (10.0 ** (snr_db / 10.0) * 2500.0)
        var_samp = n0_per_hz * BASEBAND_FS_HZ
        sigma = np.sqrt(var_samp / 2.0)
        noise = sigma * (rng_obj.standard_normal(len(sig)) + 1j * rng_obj.standard_normal(len(sig)))
        return sig + noise

    # Case 1: G4 rv=0 with +87.5 Hz CFO, +55 ppm SRO, causal 2-tap multipath (0 & 1.67 ms), AWGN +18 dB
    tx_g4 = phy.encode_harq_burst(sample_msg, gear_id="G4", callsign="NT7S-7", seq_num=1234, rv=0)
    lead = np.zeros(2400, dtype=np.complex128)
    tail = np.zeros(2400, dtype=np.complex128)
    bb_g4 = np.concatenate([lead, tx_g4.baseband_iq, tail])
    h_mp = np.zeros(33, dtype=np.complex128)
    h_mp[0] = 0.8944 + 0.0j
    h_mp[32] = 0.35 - 0.28j  # 1.67 ms delayed path (32 samples @ 19.2 kHz)
    bb_g4 = np.convolve(bb_g4, h_mp, mode="full")[: len(bb_g4)]
    bb_g4 = apply_cfo_and_sro(bb_g4, fs_hz=BASEBAND_FS_HZ, cfo_hz=87.5, sro_ppm=55.0, sub_sample_delay=0.33)
    bb_g4 = _add_awgn_bb(bb_g4, 18.0, rng)
    write_cf32(rx_dir / "g4_hostile.cf32", bb_g4)
    rx_check = HARQPhyModem().decode_harq_baseband(bb_g4.astype(np.complex64).astype(np.complex128), mode="wide")
    assert rx_check.payload_ok and rx_check.payload == sample_msg, f"g4_hostile failed Python self-check: {rx_check}"
    out["rx_fixtures"]["g4_hostile"] = {
        "file": "rx_fixtures/g4_hostile.cf32",
        "mode": "wide",
        "expected_gear": "G4",
        "expected_callsign": "NT7S-7",
        "expected_seq": 1234,
        "expected_rv": 0,
        "expected_payload_hex": sample_msg.hex(),
        "py_cfo_hz": float(rx_check.total_cfo_hz),
        "py_sro_ppm": float(rx_check.sro_ppm),
        "py_est_snr_db": float(rx_check.est_snr_db),
    }

    # Case 2: G7 rv=0 with 120 Hz PSU hum (4.5 deg PM + 1.2% AM) + +28 dB AWGN
    tx_g7 = phy.encode_harq_burst(sample_msg, gear_id="G7", callsign="NT7S-7", seq_num=4321, rv=0)
    bb_g7 = np.concatenate([np.zeros(1600, dtype=np.complex128), tx_g7.baseband_iq, np.zeros(1600, dtype=np.complex128)])
    t_g7 = np.arange(len(bb_g7), dtype=np.float64) / BASEBAND_FS_HZ
    hum_am = 1.0 + 0.012 * np.cos(2.0 * np.pi * 120.0 * t_g7 + 0.4)
    hum_pm = np.exp(1j * np.deg2rad(4.5) * np.sin(2.0 * np.pi * 120.0 * t_g7 + 0.2))
    bb_g7 = _add_awgn_bb(bb_g7 * hum_am * hum_pm, 28.0, rng)
    write_cf32(rx_dir / "g7_hum120.cf32", bb_g7)
    rx_g7 = HARQPhyModem().decode_harq_baseband(bb_g7.astype(np.complex64).astype(np.complex128), mode="wide")
    assert rx_g7.payload_ok and rx_g7.payload == sample_msg, f"g7_hum120 failed Python self-check: {rx_g7}"
    out["rx_fixtures"]["g7_hum120"] = {
        "file": "rx_fixtures/g7_hum120.cf32",
        "mode": "wide",
        "expected_gear": "G7",
        "expected_callsign": "NT7S-7",
        "expected_seq": 4321,
        "expected_rv": 0,
        "expected_payload_hex": sample_msg.hex(),
        "py_hum_freq_hz": float(rx_g7.hum_freq_hz),
        "py_hum_gain_db": float(rx_g7.hum_gain_db),
    }

    # Case 3: Wide micro-beacon with +45 Hz CFO + +8 dB AWGN
    tx_bw = phy.encode_beacon(
        callsign="VP2E/W1AB/P",
        grid="FK88",
        pwr_dbm=37,
        caps=int(BeaconCaps.QRP | BeaconCaps.SOTA),
        seq_num=7,
        narrow_mode=False,
    )
    bb_bw = np.concatenate([np.zeros(1600, dtype=np.complex128), tx_bw.baseband_iq, np.zeros(1600, dtype=np.complex128)])
    bb_bw = apply_cfo_and_sro(bb_bw, fs_hz=BASEBAND_FS_HZ, cfo_hz=45.0)
    bb_bw = _add_awgn_bb(bb_bw, 8.0, rng)
    write_cf32(rx_dir / "beacon_wide.cf32", bb_bw)
    rx_bw = HARQPhyModem().decode_harq_baseband(bb_bw.astype(np.complex64).astype(np.complex128), mode="wide")
    assert rx_bw.header_ok and rx_bw.header is not None and rx_bw.header.is_beacon and rx_bw.header.beacon is not None
    assert rx_bw.header.beacon.grid == "FK88"
    out["rx_fixtures"]["beacon_wide"] = {
        "file": "rx_fixtures/beacon_wide.cf32",
        "mode": "wide",
        "expected_callsign": "VP2E/W1AB/P",
        "expected_grid": "FK88",
        "expected_pwr_dbm": 37,
        "expected_caps": int(BeaconCaps.QRP | BeaconCaps.SOTA),
        "expected_beacon_seq": 7,
    }

    # Case 4: HARQ RV0 fails decisively alone (low SNR margin), RV0 + RV1 jointly passes CRC-32!
    harq_msg = b"TYPE-II IR-HARQ GOLDEN REPAIR TEST NT7S 73"
    tx_h0 = phy.encode_harq_burst(harq_msg, gear_id="G4", callsign="NT7S-7", seq_num=777, rv=0)
    tx_h1 = phy.encode_harq_burst(harq_msg, gear_id="G4", callsign="NT7S-7", seq_num=777, rv=1)
    bb_h0_clean = np.concatenate([np.zeros(1200, dtype=np.complex128), tx_h0.baseband_iq, np.zeros(1200, dtype=np.complex128)])
    bb_h1_clean = np.concatenate([np.zeros(1200, dtype=np.complex128), tx_h1.baseband_iq, np.zeros(1200, dtype=np.complex128)])
    harq_found = False
    # Search from lower SNR upward so RV0 sits clearly below threshold while RV0+RV1 passes cleanly
    for snr_try in (7.5, 8.0, 8.5, 9.0, 9.5):
        for _ in range(12):
            b0 = _add_awgn_bb(bb_h0_clean, snr_try, rng).astype(np.complex64).astype(np.complex128)
            b1 = _add_awgn_bb(bb_h1_clean, snr_try, rng).astype(np.complex64).astype(np.complex128)
            m_try = HARQPhyModem()
            r0 = m_try.decode_harq_baseband(b0, mode="wide")
            if r0.header_ok and not r0.payload_ok:
                # Require multiple corrupted bytes in RV0 so it's well below the decode cliff
                diff_bytes = sum(1 for a, b in zip(r0.raw_decoded_bytes, harq_msg) if a != b)
                if diff_bytes < 4:
                    continue
                r1 = m_try.decode_harq_baseband(b1, mode="wide")
                if r1.header_ok and r1.payload_ok and r1.harq_combined and r1.payload == harq_msg:
                    write_cf32(rx_dir / "g4_harq_rv0.cf32", b0)
                    write_cf32(rx_dir / "g4_harq_rv1.cf32", b1)
                    out["rx_fixtures"]["g4_harq_pair"] = {
                        "file_rv0": "rx_fixtures/g4_harq_rv0.cf32",
                        "file_rv1": "rx_fixtures/g4_harq_rv1.cf32",
                        "mode": "wide",
                        "expected_gear": "G4",
                        "expected_callsign": "NT7S-7",
                        "expected_seq": 777,
                        "expected_payload_hex": harq_msg.hex(),
                        "snr_db": snr_try,
                        "rv0_corrupted_bytes": diff_bytes,
                    }
                    harq_found = True
                    break
        if harq_found:
            break
    assert harq_found, "Could not synthesize a deterministic RV0-fail / RV0+RV1-pass HARQ fixture"

    # Case 5: Narrow-mode N3 (400 baud 16-APSK R=3/4) with +22.5 Hz CFO + AWGN (tested with Auto & Narrow)
    narrow_msg = b"POTA DE NT7S CN85"
    tx_n3 = phy.encode_harq_burst(narrow_msg, gear_id="N3", callsign="NT7S-2", seq_num=321, rv=0)
    bb_n3 = np.concatenate([np.zeros(2400, dtype=np.complex128), tx_n3.baseband_iq, np.zeros(2400, dtype=np.complex128)])
    bb_n3 = apply_cfo_and_sro(bb_n3, fs_hz=BASEBAND_FS_HZ, cfo_hz=22.5, sub_sample_delay=0.25)
    bb_n3 = _add_awgn_bb(bb_n3, 9.0, rng)
    write_cf32(rx_dir / "n3_narrow.cf32", bb_n3)
    rx_n3 = HARQPhyModem().decode_harq_baseband(bb_n3.astype(np.complex64).astype(np.complex128), mode="auto")
    assert rx_n3.payload_ok and rx_n3.payload == narrow_msg, f"n3_narrow failed Python self-check: {rx_n3}"
    out["rx_fixtures"]["n3_narrow"] = {
        "file": "rx_fixtures/n3_narrow.cf32",
        "mode": "auto",
        "expected_gear": "N3",
        "expected_callsign": "NT7S-2",
        "expected_seq": 321,
        "expected_rv": 0,
        "expected_payload_hex": narrow_msg.hex(),
        "py_cfo_hz": float(rx_n3.total_cfo_hz),
        "py_est_snr_db": float(rx_n3.est_snr_db),
    }

    # Case 6: Header Chase-combining pair (2 retries of wide micro-beacon; each fails CRC-24Q alone, combined passes!)
    tx_ch = phy.encode_beacon(
        callsign="NT7S",
        grid="CN85kc",
        pwr_dbm=40,
        caps=int(BeaconCaps.POTA | BeaconCaps.WIDE),
        seq_num=88,
        narrow_mode=False,
    )
    bb_ch_clean = np.concatenate([np.zeros(1200, dtype=np.complex128), tx_ch.baseband_iq, np.zeros(1200, dtype=np.complex128)])
    chase_found = False
    for snr_try in (-5.0, -4.5, -4.0, -3.5, -3.0, -2.5):
        for _ in range(20):
            c0 = _add_awgn_bb(bb_ch_clean, snr_try, rng).astype(np.complex64).astype(np.complex128)
            c1 = _add_awgn_bb(bb_ch_clean, snr_try, rng).astype(np.complex64).astype(np.complex128)
            m_alone = HARQPhyModem()
            r1_alone = m_alone.decode_harq_baseband(c1, mode="wide")
            if not (r1_alone.detected and not r1_alone.header_ok):
                continue
            m_comb = HARQPhyModem()
            r0 = m_comb.decode_harq_baseband(c0, mode="wide")
            if not (r0.detected and not r0.header_ok):
                continue
            r1 = m_comb.decode_harq_baseband(c1, mode="wide")
            if r1.detected and r1.header_ok and r1.header is not None and r1.header.beacon is not None and r1.header.beacon.grid == "CN85kc":
                write_cf32(rx_dir / "chase_hdr_0.cf32", c0)
                write_cf32(rx_dir / "chase_hdr_1.cf32", c1)
                out["rx_fixtures"]["chase_header_pair"] = {
                    "file_0": "rx_fixtures/chase_hdr_0.cf32",
                    "file_1": "rx_fixtures/chase_hdr_1.cf32",
                    "mode": "wide",
                    "expected_callsign": "NT7S",
                    "expected_grid": "CN85kc",
                    "expected_pwr_dbm": 40,
                    "expected_caps": int(BeaconCaps.POTA | BeaconCaps.WIDE),
                    "expected_beacon_seq": 88,
                    "snr_db": snr_try,
                }
                chase_found = True
                break
        if chase_found:
            break
    assert chase_found, "Could not synthesize a deterministic Chase header-combining fixture pair"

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
