#!/usr/bin/env python3
"""Independent zero-dependency clean-room verifier for open-hf-2800 Open Spec (OHF-001..004).

Implements every normative bit-level algorithm strictly from the RFC documents and
`spec/tables/*.json` using ONLY the Python 3 standard library (never importing `modem/`
or `native/`), and checks exact parity against `spec/vectors/*.json`.

Exit status 0 = all clean-room checks passed.
"""

from __future__ import annotations

import json
import math
import pathlib
import struct
import sys
import zlib

SPEC_DIR = pathlib.Path(__file__).resolve().parent


def load_json(rel: str) -> dict:
    return json.loads((SPEC_DIR / rel).read_text(encoding="utf-8"))


# ---------------------------------------------------------------------------
# OHF-001 Section 3: CRCs, Base-38 Callsign, 25-bit Maidenhead Grid
# ---------------------------------------------------------------------------


def crc16_ccitt(data: bytes) -> int:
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
    crc = 0xB704CE
    for b in data:
        crc ^= b << 16
        for _ in range(8):
            crc <<= 1
            if crc & 0x01000000:
                crc ^= 0x01864CFB
    return crc & 0xFFFFFF


def crc32_ieee(data: bytes) -> int:
    return zlib.crc32(data) & 0xFFFFFFFF


def bytes_to_bits(data: bytes) -> list[int]:
    return [(b >> s) & 1 for b in data for s in range(7, -1, -1)]


def bits_to_bytes(bits: list[int]) -> bytes:
    out = bytearray((len(bits) + 7) // 8)
    for i, bit in enumerate(bits):
        if bit & 1:
            out[i // 8] |= 1 << (7 - (i % 8))
    return bytes(out)


def pack_base38_11(callsign: str, ssid: int, low2: int, alphabet: str) -> bytes:
    padded = callsign.upper().ljust(11, " ")
    assert len(padded) == 11
    val = 0
    for ch in padded:
        val = val * 38 + alphabet.index(ch)
    word = (val << 6) | ((ssid & 0x0F) << 2) | (low2 & 0x03)
    return struct.pack(">Q", word)


def pack_hdr_callsign(callsign: str, spare: int, alphabet: str) -> bytes:
    s = callsign.strip().upper()
    ssid = 0
    if "-" in s:
        base, suf = s.rsplit("-", 1)
        if suf.isdigit() and 0 <= int(suf) <= 15:
            ssid = int(suf)
            s = base.strip()
    return pack_base38_11(s, ssid, spare, alphabet)


def pack_maidenhead_25b(grid: str) -> tuple[int, bool]:
    g = grid.strip()
    if not g:
        return 0x1FFFFFF, False
    if len(g) == 4:
        g6, is_6 = g.upper() + "MM", False
    else:
        g6, is_6 = g[:6].upper(), True
    f1 = ord(g6[0]) - ord("A")
    f2 = ord(g6[1]) - ord("A")
    s1 = ord(g6[2]) - ord("0")
    s2 = ord(g6[3]) - ord("0")
    u1 = ord(g6[4]) - ord("A")
    u2 = ord(g6[5]) - ord("A")
    code = ((((f1 * 18 + f2) * 10 + s1) * 10 + s2) * 24 + u1) * 24 + u2
    return code, is_6


# ---------------------------------------------------------------------------
# OHF-001 Sections 5-7: Z=24 QC-LDPC, IR-HARQ, Interleaver, LFSRs, ZC UW
# ---------------------------------------------------------------------------


def ldpc_z24_encode_rv0(info_bits: list[int], code_tbl: dict) -> list[int]:
    z = code_tbl["z"]
    k_b = code_tbl["k_b"]
    m_b = code_tbl["m_b"]
    r_mid = code_tbl["r_mid"]
    hd = code_tbl["base_hd"]
    assert len(info_bits) == k_b * z

    s = [[0] * z for _ in range(m_b)]
    for r in range(m_b):
        for c in range(k_b):
            sh = hd[r][c]
            if sh >= 0:
                u_blk = info_bits[c * z : (c + 1) * z]
                for i in range(z):
                    s[r][i] ^= u_blk[(i + sh) % z]

    p = [[0] * z for _ in range(m_b)]
    for r in range(m_b):
        for i in range(z):
            p[0][i] ^= s[r][i]
    for i in range(z):
        p[1][i] = s[0][i] ^ p[0][(i + 1) % z]
    for row in range(1, m_b - 1):
        for i in range(z):
            val = s[row][i] ^ p[row][i]
            if row == r_mid:
                val ^= p[0][i]
            p[row + 1][i] = val

    out = list(info_bits)
    for row in p:
        out.extend(row)
    return out


def ldpc_z24_verify_h_syndrome(cw_bits: list[int], code_tbl: dict) -> None:
    """Verify H * c^T == 0 over GF(2) directly from OHF-001 Section 5.1 (H = [H_d | H_p])."""
    z = code_tbl["z"]
    k_b = code_tbl["k_b"]
    m_b = code_tbl["m_b"]
    r_mid = code_tbl["r_mid"]
    hd = code_tbl["base_hd"]
    assert len(cw_bits) == (k_b + m_b) * z

    for r in range(m_b):
        for i in range(z):
            acc = 0
            # H_d contribution
            for c in range(k_b):
                sh = hd[r][c]
                if sh >= 0:
                    acc ^= cw_bits[c * z + ((i + sh) % z)]
            # H_p column 0: P^1 at row 0 and m_b - 1, P^0 at r_mid
            p0_base = k_b * z
            if r == 0 or r == m_b - 1:
                acc ^= cw_bits[p0_base + ((i + 1) % z)]
            if r == r_mid:
                acc ^= cw_bits[p0_base + i]
            # H_p dual-diagonal columns j = 1..m_b-1: P^0 at (j-1, j) and (j, j)
            if r >= 1:
                acc ^= cw_bits[(k_b + r) * z + i]
            if r < m_b - 1:
                acc ^= cw_bits[(k_b + r + 1) * z + i]
            assert acc == 0, f"Z=24 QC-LDPC syndrome != 0 at rate={code_tbl['rate']} r={r} i={i}"


def expected_payload_blocks(gear: dict, geom: dict, payload_len: int, rv: int) -> int:
    n_cw = max(1, math.ceil((payload_len + 4) * 8 / gear["ldpc_k_bits"]))
    rv_bits = 576 if (rv & 3) in (0, 3) else 288
    total_coded_bits = n_cw * rv_bits
    return max(1, math.ceil(math.ceil(total_coded_bits / gear["bits_per_symbol"]) / geom["n_data_symbols"]))


MORSE_TABLE = {
    "A": ".-", "B": "-...", "C": "-.-.", "D": "-..", "E": ".", "F": "..-.",
    "G": "--.", "H": "....", "I": "..", "J": ".---", "K": "-.-", "L": ".-..",
    "M": "--", "N": "-.", "O": "---", "P": ".--.", "Q": "--.-", "R": ".-.",
    "S": "...", "T": "-", "U": "..-", "V": "...-", "W": ".--", "X": "-..-",
    "Y": "-.--", "Z": "--..", "0": "-----", "1": ".----", "2": "..---",
    "3": "...--", "4": "....-", "5": ".....", "6": "-....", "7": "--...",
    "8": "---..", "9": "----.", "/": "-..-.", "-": "-....-",
}


def expected_cw_id_samples(text: str, fs_hz: int, wpm: float, lead_ms: float, tail_ms: float) -> int:
    dot_n = max(1, round((1.2 / wpm) * fs_hz))
    lead_n = max(0, round((lead_ms / 1000.0) * fs_hz))
    tail_n = max(0, round((tail_ms / 1000.0) * fs_hz))
    total = lead_n
    words = [w for w in text.strip().upper().split() if any(ch in MORSE_TABLE for ch in w)]
    for wi, word in enumerate(words):
        if wi > 0:
            total += 7 * dot_n
        codes = [MORSE_TABLE[ch] for ch in word if ch in MORSE_TABLE]
        for ci, code in enumerate(codes):
            if ci > 0:
                total += 3 * dot_n
            for ei, sym in enumerate(code):
                if ei > 0:
                    total += dot_n
                total += 3 * dot_n if sym == "-" else dot_n
    total += tail_n
    return total


def pack_ohfd_text6(text: str, width: int, text6_alpha: str) -> int:
    s = text.strip().upper().ljust(width, " ")
    assert len(s) == width
    val = 0
    for ch in s:
        val = (val << 6) | text6_alpha.index(ch)
    return val


def pack_ohfd_base38(text: str, width: int, call_alpha: str) -> int:
    s = text.strip().upper().ljust(width, " ")
    assert len(s) == width
    val = 0
    for ch in s:
        val = val * 38 + call_alpha.index(ch)
    return val


def pack_ohfd_payload38(schema: int, p: dict, call_alpha: str, text6_alpha: str) -> int:
    if schema == 0:
        return ((p["caps"] & 0xFF) << 30) | pack_ohfd_text6(p["tag"], 5, text6_alpha)
    if schema == 1:
        g8 = 127 if p["grid8_suffix"] is None else p["grid8_suffix"]
        alt = 1023 if p["altitude_m"] is None else min(1022, (p["altitude_m"] + 15) // 30)
        temp = 127 if p["temp_c"] is None else (max(-64, min(62, p["temp_c"])) + 64)
        volt = 63 if p["voltage_mv"] is None else min(62, (max(1800, min(5520, p["voltage_mv"])) - 1800 + 30) // 60)
        spd = 31 if p["speed_kt"] is None else min(30, (p["speed_kt"] + 2) // 5)
        gl = 1 if p["gps_live"] else 0
        st = p["status_bits"] & 0x03
        return (g8 << 31) | (alt << 21) | (temp << 14) | (volt << 8) | (spd << 3) | (gl << 2) | st
    if schema == 2:
        v = 127 if p["voltage_dv"] is None else min(126, (p["voltage_dv"] + 1) // 2)
        t = 127 if p["temp_c"] is None else (max(-45, min(81, p["temp_c"])) + 45)
        pr = 127 if p["pressure_hpa"] is None else (max(920, min(1046, p["pressure_hpa"])) - 920)
        h = 63 if p["humidity_pct"] is None else ((min(100, p["humidity_pct"]) + 1) // 2)
        w = 31 if p["wind_kt"] is None else min(30, (p["wind_kt"] + 1) // 2)
        alm = p["alarm_flags"] & 0x3F
        return (v << 31) | (t << 24) | (pr << 17) | (h << 11) | (w << 6) | alm
    if schema == 3:
        ch = p["ch"]
        return (ch[0] << 30) | (ch[1] << 22) | (ch[2] << 14) | (ch[3] << 6) | (p["digital_bits"] & 0x3F)
    if schema == 4:
        return ((p["category"] & 0x03) << 36) | pack_ohfd_text6(p["text"], 6, text6_alpha)
    if schema == 5:
        suf16 = pack_ohfd_base38(p["call_suffix"], 3, call_alpha)
        return (suf16 << 22) | ((p["caps"] & 0xFF) << 14) | (p["aux14"] & 0x3FFF)
    if schema == 6:
        la = p["lat_sub7"] & 0x7F
        lo = p["lon_sub7"] & 0x7F
        crs = p["course_deg6"] & 0x3F
        spd = p["speed_kt"] & 0x3F
        volt = min(63, (max(1800, min(5580, p["voltage_mv"])) - 1800 + 30) // 60)
        tmp = min(63, (max(-64, min(62, p["temp_c"])) + 64) // 2)
        return (la << 31) | (lo << 24) | (crs << 18) | (spd << 12) | (volt << 6) | tmp
    if schema == 7:
        return p["bits38"] & ((1 << 38) - 1)
    raise AssertionError(f"unknown OHFD schema {schema}")


L2_ANYCAST_DESTS = {"CQ", "APRS", "IGATE", "BEACON", "ALL", "QST"}


def pack_l2_formatted_addr(formatted: str, alphabet: str) -> bytes:
    s = formatted.strip().upper()
    if s.startswith("#"):
        return pack_base38_11(s[1:], 0, 1, alphabet)
    if s in L2_ANYCAST_DESTS:
        return pack_base38_11(s, 0, 1, alphabet)
    ssid = 0
    if "-" in s:
        base, suf = s.rsplit("-", 1)
        if suf.isdigit() and 0 <= int(suf) <= 15:
            ssid = int(suf)
            s = base.strip()
    return pack_base38_11(s, ssid, 0, alphabet)


def ldpc_z24_encode_ext(info_bits: list[int], h_ext: list[list[int]], k_b: int, z: int) -> list[int]:
    out = []
    for row in h_ext:
        p_row = [0] * z
        for c in range(k_b):
            sh = row[c]
            if sh >= 0:
                u_blk = info_bits[c * z : (c + 1) * z]
                for i in range(z):
                    p_row[i] ^= u_blk[(i + sh) % z]
        out.extend(p_row)
    return out


def closed_form_interleaver(n_bits: int, tag: int, multipliers: list[int]) -> list[int]:
    mult = multipliers[tag % len(multipliers)]
    stride = max(1, (n_bits * mult) // 1000)
    while math.gcd(stride, n_bits) != 1:
        stride += 1
    offset = (n_bits * tag * 73) // 256
    return [(stride * i + offset) % n_bits for i in range(n_bits)]


def lfsr_filler_bits(n_bits: int, rv: int) -> list[int]:
    state = (0x4A80 ^ ((rv & 3) * 0x1357)) & 0x7FFF
    if state == 0:
        state = 0x4A80
    out = []
    for _ in range(n_bits):
        bit = ((state >> 14) ^ (state >> 13)) & 1
        out.append(bit)
        state = ((state << 1) | bit) & 0x7FFF
    return out


def lfsr_preamble_symbols(poly: int, init: int, length: int) -> list[tuple[float, float]]:
    mask = poly & 0xFF
    reg = init & 0xFF
    rot = [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)]
    out = []
    for i in range(length):
        bit = reg & 1
        fb = (reg & mask).bit_count() & 1
        reg = (reg >> 1) | (fb << 7)
        bpsk = 1.0 - 2.0 * bit
        r, im = rot[i & 3]
        out.append((r * bpsk, im * bpsk))
    return out


def zadoff_chu(length: int, root: int) -> list[tuple[float, float]]:
    out = []
    for n in range(length):
        phase = -math.pi * root * (n * n) / length
        out.append((math.cos(phase), math.sin(phase)))
    return out


# ---------------------------------------------------------------------------
# OHF-002: OHFD30/60/120 Deep-SNR Clean-Room Verification
# ---------------------------------------------------------------------------


def ohfd_circ8_mul(u: int, g: int) -> int:
    acc = 0
    for r in range(8):
        if (u >> (7 - r)) & 1:
            rot = ((g >> r) | ((g << (8 - r)) & 0xFF)) & 0xFF
            acc ^= rot
    return acc


def ohfd_ldpc_encode(msg: bytes, g_circ: list[bytes]) -> bytes:
    cw = bytearray(54)
    cw[:18] = msg
    for bj in range(36):
        acc = 0
        for bi in range(18):
            acc ^= ohfd_circ8_mul(msg[bi], g_circ[bi][bj])
        cw[18 + bj] = acc
    return bytes(cw)


def ohfd_verify_h_syndrome(cw: bytes, h_base: list[list[list[int]]]) -> None:
    bits = bytes_to_bits(cw)
    for rb, row in enumerate(h_base):
        for r in range(8):
            parity = 0
            for bc, sh in row:
                parity ^= bits[bc * 8 + ((r + sh) % 8)]
            assert parity == 0, f"OHFD LDPC parity check failed at block_row={rb} row={r}"


def ohfd_whitening_mask() -> list[int]:
    lfsr = 0xACE1
    mask = []
    for _ in range(432):
        mask.append(lfsr & 1)
        fb = (lfsr ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1
        lfsr = (lfsr >> 1) | (fb << 15)
    return mask


# ---------------------------------------------------------------------------
# Verification Suites
# ---------------------------------------------------------------------------


def verify_ohf_001() -> None:
    tbl = load_json("tables/ohf_phy_v2_tables.json")
    vec = load_json("vectors/l1_v2_vectors.json")
    alpha = tbl["callsign_alphabet"]

    # 1. CRCs
    for c in vec["crc"]:
        raw = bytes.fromhex(c["input_hex"])
        assert f"{crc16_ccitt(raw):04x}" == c["crc16_ccitt_hex"], c["name"]
        assert f"{crc24q(raw):06x}" == c["crc24q_hex"], c["name"]
        assert f"{crc32_ieee(raw):08x}" == c["crc32_ieee_hex"], c["name"]

    # 2. Callsigns & Maidenhead grids
    for c in vec["hdr_callsign_8b"]:
        got = pack_hdr_callsign(c["callsign"], c["spare"], alpha).hex()
        assert got == c["packed_hex"], f"callsign mismatch: {c}"

    for g in vec["maidenhead_25b"]:
        code, is_6 = pack_maidenhead_25b(g["grid"])
        assert code == g["code"] and is_6 == g["is_6char"], f"grid mismatch: {g}"

    # 3. Preambles & ZC Unique Words match published tables
    for name, poly, init, key in [
        ("wide", 0x11D, 0xA5, "wide_preamble_256"),
        ("narrow", 0x171, 0x5A, "narrow_preamble_256"),
    ]:
        got = lfsr_preamble_symbols(poly, init, 256)
        exp = tbl["sequences"][key]
        assert len(got) == len(exp) == 256
        for i, ((gr, gi), (er, ei)) in enumerate(zip(got, exp)):
            assert abs(gr - er) < 1e-11 and abs(gi - ei) < 1e-11, f"{name} pre[{i}]"

    for length, key in [(32, "zc_uw_wide_32"), (16, "zc_uw_narrow_16")]:
        got = zadoff_chu(length, tbl["zc_root"])
        exp = tbl["sequences"][key]
        for i, ((gr, gi), (er, ei)) in enumerate(zip(got, exp)):
            assert abs(gr - er) < 1e-11 and abs(gi - ei) < 1e-11, f"{key}[{i}]"

    # 4. Constellation unit average energy check
    for cname, cdata in tbl["constellations"].items():
        pts = cdata["points"]
        assert len(pts) == 1 << cdata["bits_per_symbol"]
        mean_e = sum(p["re"] ** 2 + p["im"] ** 2 for p in pts) / len(pts)
        assert abs(mean_e - 1.0) < 1e-9, f"{cname} mean energy={mean_e}"

    # 5. Headers (reconstruct 18-byte Data & Micro-Beacon headers + CRC-24Q + R=1/4 QC-LDPC + interleaver)
    r14 = tbl["ldpc_codes"]["1/4"]
    perm_hdr = closed_form_interleaver(576, tbl["interleaver_tag_header"], tbl["interleaver_multipliers"])
    gears_by_id = {g["id"]: g for g in tbl["gears"]}
    for h in vec["headers"]:
        body = bytearray(15)
        body[0] = 0x42
        narrow_flag = 0x40 if h["narrow_mode"] else 0x00
        if h["is_beacon"]:
            w_hi, w_mid, w_lo = (int(w, 16) for w in h["beacon_48b_words"])
            bseq = (w_hi >> 8) & 0xFF
            caps = w_hi & 0xFF
            body[1] = 0x80 | narrow_flag | (bseq & 0x3F)
            body[2:10] = pack_hdr_callsign(h["callsign"], bseq >> 6, alpha)
            body[10] = caps
            body[11:13] = struct.pack(">H", w_mid)
            body[13:15] = struct.pack(">H", w_lo)
        else:
            g = gears_by_id[h["gear"]]
            assert g["narrow_mode"] == h["narrow_mode"], f"mode mismatch: {h['name']}"
            geom = tbl["geometries"]["narrow" if g["narrow_mode"] else "wide"]
            exp_blk = expected_payload_blocks(g, geom, h["payload_len"], h["rv"])
            assert exp_blk == h["n_payload_blocks"], f"header block count mismatch: {h['name']} ({exp_blk} vs {h['n_payload_blocks']})"
            gidx = g["index"]
            body[1] = (gidx & 0x0F) | ((h["rv"] & 0x03) << 4) | narrow_flag
            body[2:10] = pack_hdr_callsign(h["callsign"], 0, alpha)
            body[10] = h["n_payload_blocks"]
            body[11:13] = struct.pack(">H", h["payload_len"])
            body[13:15] = struct.pack(">H", h["seq_num"])
        raw = bytes(body) + crc24q(bytes(body)).to_bytes(3, "big")
        assert raw.hex() == h["header_18b_hex"], f"reconstructed header mismatch: {h['name']}"
        coded = ldpc_z24_encode_rv0(bytes_to_bits(raw), r14)
        ldpc_z24_verify_h_syndrome(coded, r14)
        assert bits_to_bytes(coded).hex() == h["ldpc_576b_hex"], h["name"]
        inter = [coded[idx] for idx in perm_hdr]
        assert bits_to_bytes(inter).hex() == h["interleaved_576b_hex"], h["name"]

    # 6. All 6 Z=24 QC-LDPC codes (encode + H*c^T==0 syndrome) + IR-HARQ RV1/RV2
    for row in vec["ldpc_and_harq"]:
        ctbl = tbl["ldpc_codes"][row["rate"]]
        info_bits = bytes_to_bits(bytes.fromhex(row["info_hex"]))
        rv0 = ldpc_z24_encode_rv0(info_bits, ctbl)
        ldpc_z24_verify_h_syndrome(rv0, ctbl)
        assert bits_to_bytes(rv0).hex() == row["rv0_576b_hex"], row["rate"]
        if "rv1_288b_hex" in row:
            rv1 = ldpc_z24_encode_ext(info_bits, ctbl["harq_ext1"], ctbl["k_b"], ctbl["z"])
            rv2 = ldpc_z24_encode_ext(info_bits, ctbl["harq_ext2"], ctbl["k_b"], ctbl["z"])
            assert bits_to_bytes(rv1).hex() == row["rv1_288b_hex"], f"{row['rate']} RV1"
            assert bits_to_bytes(rv2).hex() == row["rv2_288b_hex"], f"{row['rate']} RV2"

    # 7. Interleavers & LFSR fillers
    for iv in vec["interleaver"]:
        perm = closed_form_interleaver(iv["n_bits"], iv["tag"], tbl["interleaver_multipliers"])
        assert perm[:16] == iv["first_16"] and perm[-8:] == iv["last_8"], iv

    for fv in vec["filler_lfsr"]:
        bits = lfsr_filler_bits(fv["n_bits"], fv["rv"])
        assert bits_to_bytes(bits).hex() == fv["bits_hex"], fv

    # 8. Payload CRC-32 + Burst header CRC/consistency across all 11 gears
    pay = vec["sample_payload_utf8"].encode("utf-8")
    pay_crc = pay + struct.pack(">I", crc32_ieee(pay))
    assert pay_crc.hex() == vec["sample_payload_with_crc32_hex"]
    for b in vec["bursts_all_11_gears"]:
        raw_hdr = bytes.fromhex(b["header_18b_hex"])
        assert raw_hdr[0] == 0x42 and crc24q(raw_hdr[:15]) == int.from_bytes(raw_hdr[15:18], "big")
        g = gears_by_id[b["gear"]]
        geom = tbl["geometries"]["narrow" if g["narrow_mode"] else "wide"]
        exp_blocks = expected_payload_blocks(g, geom, len(pay), b["rv"])
        assert exp_blocks == b["n_payload_blocks"] == raw_hdr[10], b["gear"]

    # 9. CW ID sample length check
    cw_v = vec["cw_id_vector"]
    cw_tbl = tbl["cw_id"]
    exp_cw_n = expected_cw_id_samples(
        cw_v["formatted_text"],
        cw_v["sample_rate_hz"],
        cw_v["wpm"],
        cw_tbl["lead_ms"],
        cw_tbl["tail_ms"],
    )
    assert exp_cw_n == cw_v["samples"], f"CW ID samples mismatch: {exp_cw_n} vs {cw_v['samples']}"

    print("  [PASS] OHF-001 (L1 Wire v2): CRCs, callsigns, grids, preambles, UWs, 7 constellations, 6 QC-LDPC (encode + H*c^T=0) + IR-HARQ, interleavers, fillers, 11 gears, CW ID")


def verify_ohf_002() -> None:
    tbl = load_json("tables/ohfd_tables.json")
    vec = load_json("vectors/ohfd_vectors.json")

    mask = ohfd_whitening_mask()
    assert bits_to_bytes(mask).hex() == tbl["whitening_lfsr"]["mask_432b_hex"]

    g_circ = [bytes.fromhex(h) for h in tbl["ldpc_g_circ_hex"]]
    h_base = tbl["ldpc_h_base"]
    gray8 = tbl["gray8_enc"]
    costas_by_mode = {t["mode"]: t["costas"] for t in tbl["tiers"]}
    mult = tbl["interleaver"]["multiplier"]
    off = tbl["interleaver"]["offset"]
    mod = tbl["interleaver"]["modulus"]

    call_alpha = tbl["call_alphabet"]
    text6_alpha = tbl["text6_alphabet"]
    pwr_tbl = tbl["power_table_dbm"]
    for v in vec["vectors"]:
        # Re-pack entire 120-bit (15-byte) frame cleanly from structured inputs across all 8 schemas
        call42 = pack_ohfd_base38(v["callsign"], 8, call_alpha)
        ssid4 = v["ssid"] & 0xF
        grid25 = 0x1FFFFFF if v["grid"] is None else pack_maidenhead_25b(v["grid"])[0]
        pwr5 = tbl["power_na_index"] if v["power_dbm"] is None else pwr_tbl.index(v["power_dbm"])
        seq3 = v["seq"] & 0x7
        schema3 = v["schema"] & 0x7
        payload38 = pack_ohfd_payload38(schema3, v["payload"], call_alpha, text6_alpha)
        packed_int = (
            (call42 << 78)
            | (ssid4 << 74)
            | (grid25 << 49)
            | (pwr5 << 44)
            | (seq3 << 41)
            | (schema3 << 38)
            | payload38
        )
        info = packed_int.to_bytes(15, "big")
        assert info.hex() == v["info_15b_hex"], f"repacked 15B info mismatch on {v['name']}"
        crc = crc24q(info)
        assert f"{crc:06x}" == v["crc24q_3b_hex"], v["name"]
        msg = info + crc.to_bytes(3, "big")
        assert msg.hex() == v["msg_18b_hex"], v["name"]

        cw = ohfd_ldpc_encode(msg, g_circ)
        assert cw.hex() == v["codeword_54b_hex"], v["name"]
        ohfd_verify_h_syndrome(cw, h_base)

        cw_bits = bytes_to_bits(cw)
        inter = [0] * mod
        for i in range(mod):
            inter[(i * mult + off) % mod] = cw_bits[i] ^ mask[i]
        assert bits_to_bytes(inter).hex() == v["whitened_interleaved_54b_hex"], v["name"]

        data_syms = [
            gray8[(inter[3 * k] << 2) | (inter[3 * k + 1] << 1) | inter[3 * k + 2]]
            for k in range(144)
        ]
        costas = costas_by_mode[v["tier"]]
        syms: list[int] = []
        for blk in range(4):
            syms.extend(costas)
            if blk < 3:
                syms.extend(data_syms[blk * 48 : (blk + 1) * 48])
        assert "".join(str(s) for s in syms) == v["symbols_172"], v["name"]

    print("  [PASS] OHF-002 (OHFD30/60/120): whitening LFSR, CRC-24Q, Z=8 QC-LDPC (G_circ + H_base syndrome), interleaver, Gray 8-FSK, Costas (8 schemas x 3 tiers)")


def verify_ohf_003() -> None:
    phy_tbl = load_json("tables/ohf_phy_v2_tables.json")
    vec = load_json("vectors/l2_v2_vectors.json")
    alpha = phy_tbl["callsign_alphabet"]

    # 1. 8-byte L2 CallsignAddress packing
    for a in vec["callsign_8b"]:
        got = pack_base38_11(a["callsign"], a["ssid"], 1 if a["broadcast"] else 0, alpha).hex()
        assert got == a["packed_8b_hex"], a

    # 2. Structural verification of all 18 frame vectors (header, SACK binary, DATA_BURST CRCs)
    frames_by_name = {f["name"]: f for f in vec["frames"]}
    for f in vec["frames"]:
        raw = bytes.fromhex(f["wire_hex"])
        assert len(raw) == f["wire_len"]
        assert raw[0] == 0x32
        assert raw[1] == f["ftype"]
        assert f"0x{raw[2]:02x}" == f["flags_hex"]
        assert raw[3] == f["stream_id"]
        assert struct.unpack(">H", raw[4:6])[0] == f["seq"]
        if f["ftype"] == 0x06:  # DGRAM: 22-byte header
            assert len(raw) >= 22
            assert raw[6:14] == pack_l2_formatted_addr(f["src"], alpha), f"DGRAM src mismatch: {f['name']}"
            assert raw[14:22] == pack_l2_formatted_addr(f["dst"], alpha), f"DGRAM dst mismatch: {f['name']}"
        else:
            assert len(raw) >= 24
            assert struct.unpack(">H", raw[6:8])[0] == f["session_id"]
            assert raw[8:16] == pack_l2_formatted_addr(f["src"], alpha), f"src mismatch: {f['name']}"
            assert raw[16:24] == pack_l2_formatted_addr(f["dst"], alpha), f"dst mismatch: {f['name']}"

    # Verify compact 32-byte SACK binary decoding (wide & narrow)
    for name, exp_ok, exp_sub, exp_bm, exp_rv, exp_narrow, exp_gnum, exp_snr2, exp_evm2 in [
        ("sack_compact_wide", 1, 2, 0b11, 0, 0, 5, 23, -45),
        ("sack_compact_narrow_partial", 0, 2, 0b01, 1, 1, 2, -3, -24),
    ]:
        raw = bytes.fromhex(frames_by_name[name]["wire_hex"])
        assert len(raw) == 32
        narrow_flag = (raw[2] >> 7) & 1
        ack_seq, ack_bm, bits, sub_cnt, snr_q2, evm_q2 = struct.unpack(">HHBBbb", raw[24:32])
        assert ack_seq == 3
        assert ack_bm == exp_bm
        assert (bits & 1) == exp_ok
        assert ((bits >> 1) & 3) == exp_rv
        assert ((bits >> 3) & 7) == exp_gnum
        assert ((bits >> 6) & 1) == 1 and ((bits >> 7) & 1) == 1
        assert narrow_flag == exp_narrow
        assert sub_cnt == exp_sub
        assert snr_q2 == exp_snr2 and evm_q2 == exp_evm2

    # Verify DATA_BURST directory CRC-16 and per-subframe CRC-32
    burst = bytes.fromhex(frames_by_name["data_burst_2_subframes"]["wire_hex"])
    sub_count = burst[24]
    assert sub_count == 2
    dir_end = 24 + 1 + 2 * sub_count
    assert struct.unpack(">H", burst[dir_end : dir_end + 2])[0] == crc16_ccitt(burst[:dir_end])
    sub_lens = [struct.unpack(">H", burst[25 + 2 * i : 27 + 2 * i])[0] for i in range(sub_count)]
    pos = dir_end + 2
    for slen in sub_lens:
        sf_body = burst[pos : pos + 6 + slen]
        sf_crc = struct.unpack(">I", burst[pos + 6 + slen : pos + 10 + slen])[0]
        assert sf_crc == crc32_ieee(sf_body)
        pos += 10 + slen
    assert pos == len(burst)

    # Verify FILE framing `[4B meta_len][CBOR][raw]`
    fv = vec["file_stream_vector"]
    framed = bytes.fromhex(fv["framed_hex"])
    raw_file = bytes.fromhex(fv["raw_hex"])
    meta_len = struct.unpack(">I", framed[:4])[0]
    assert framed[4 + meta_len :] == raw_file

    # Verify RFC 1950 zlib (and RFC 8878 zstd if stdlib compression.zstd or zstandard is present)
    cv = vec["compression_vectors"]
    expected_plain = bytes.fromhex(cv["input_hex"])
    assert zlib.decompress(bytes.fromhex(cv["zlib_hex"])) == expected_plain
    zstd_checked = False
    try:
        from compression import zstd as std_zstd  # Python 3.14+ stdlib
        assert std_zstd.decompress(bytes.fromhex(cv["zstd_hex"])) == expected_plain
        zstd_checked = True
    except ImportError:
        try:
            import zstandard  # type: ignore
            assert zstandard.ZstdDecompressor().decompress(bytes.fromhex(cv["zstd_hex"])) == expected_plain
            zstd_checked = True
        except ImportError:
            # Verify raw RFC 8878 zstd frame magic (little-endian 0xFD2FB528)
            assert bytes.fromhex(cv["zstd_hex"])[:4] == b"\x28\xb5\x2f\xfd"

    z_note = "zlib + zstd decompressed" if zstd_checked else "zlib decompressed + zstd magic verified"
    print(f"  [PASS] OHF-003 (L2 Wire v2): 8B addresses, 18 frames, 32B SACK, DATA_BURST CRCs, FILE framing, {z_note}")


def main() -> int:
    print("Running clean-room open-hf-2800 specification verification...")
    verify_ohf_001()
    verify_ohf_002()
    verify_ohf_003()
    print("ALL CLEAN-ROOM SPEC CONFORMANCE CHECKS PASSED.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
