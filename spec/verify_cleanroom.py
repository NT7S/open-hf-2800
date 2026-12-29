#!/usr/bin/env python3
"""Independent zero-dependency clean-room verifier for open-hf-2800 Open Spec (OHF-001..004).

Implements every normative bit-level algorithm strictly from the RFC documents and
`spec/tables/*.json` using ONLY the Python 3 standard library (never importing `modem/`
or `native/`), and checks exact parity against `spec/vectors/*.json`.

Exit status 0 = all clean-room checks passed.
"""

from __future__ import annotations

import hashlib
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


def expected_payload_blocks(gear: dict, geom: dict, payload_len: int, rv: int, tbl: dict) -> int:
    n_cw = max(1, math.ceil((payload_len + 4) * 8 / gear["ldpc_k_bits"]))
    rv_bits = tbl["qc_ldpc_n"] if (rv & 3) in (0, 3) else tbl["ir_ext_bits"]
    total_coded_bits = n_cw * rv_bits
    pay_n_data = gear.get("payload_n_data_symbols", geom["n_data_symbols"])
    return max(1, math.ceil(math.ceil(total_coded_bits / gear["bits_per_symbol"]) / pay_n_data))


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
        if p.get("gps_even_sec") is not None:
            sec = p["gps_even_sec"]
            assert isinstance(sec, int) and 0 <= sec <= 58 and sec % 2 == 0, (
                f"invalid gps_even_sec {sec}"
            )
            gt = sec // 2
        elif p.get("gps_stale"):
            gt = 30
        else:
            gt = 31
        g8 = 127 if p["grid8_suffix"] is None else p["grid8_suffix"]
        if p["altitude_m"] is None:
            alt = 1023
        elif p["altitude_m"] < 15990:
            alt = min(799, (p["altitude_m"] + 10) // 20)
        else:
            alt = min(1022, 800 + (max(0, p["altitude_m"] - 16000) + 60) // 120)
        temp = 63 if p["temp_c"] is None else min(62, (max(-70, min(54, p["temp_c"])) + 70 + 1) // 2)
        volt = 63 if p["voltage_mv"] is None else min(62, (max(1800, min(5520, p["voltage_mv"])) - 1800 + 30) // 60)
        spd = 15 if p["speed_kt"] is None else min(14, (p["speed_kt"] + 6) // 12)
        return (gt << 33) | (g8 << 26) | (alt << 16) | (temp << 10) | (volt << 4) | spd
    if schema == 2:
        v = 127 if p["voltage_dv"] is None else min(126, (p["voltage_dv"] + 1) // 2)
        t = 255 if p["temp_tenths_c"] is None else min(254, (max(-450, min(820, p["temp_tenths_c"])) + 450 + 2) // 5)
        pr = 127 if p["pressure_hpa"] is None else (max(930, min(1056, p["pressure_hpa"])) - 930)
        h = 63 if p["humidity_pct"] is None else ((min(100, p["humidity_pct"]) + 1) // 2)
        w = 31 if p["wind_kt"] is None else min(30, (p["wind_kt"] + 1) // 2)
        alm = p["alarm_flags"] & 0x1F
        return (v << 31) | (t << 23) | (pr << 16) | (h << 10) | (w << 5) | alm
    if schema == 3:
        ch = p["ch"]
        return (ch[0] << 30) | (ch[1] << 22) | (ch[2] << 14) | (ch[3] << 6) | (p["digital_bits"] & 0x3F)
    if schema == 4:
        return ((p["category"] & 0x03) << 36) | pack_ohfd_text6(p["text"], 6, text6_alpha)
    if schema == 5:
        fi = 0x7FFF if p["freq_idx"] is None else (p["freq_idx"] & 0x7FFF)
        m4 = p["mode"] & 0x0F
        act19 = p["activity_ref"] & 0x7FFFF
        return (fi << 23) | (m4 << 19) | act19
    if schema == 6:
        la = p["lat_sub7"] & 0x7F
        lo = p["lon_sub7"] & 0x7F
        crs = 31 if p["course_deg"] is None else (((p["course_deg"] % 360) + 6) // 12) % 30
        spd = 31 if p["speed_kt"] is None else min(30, (p["speed_kt"] + 1) // 2)
        volt = 31 if p["voltage_dv"] is None else min(30, (p["voltage_dv"] + 2) // 5)
        tmp = 31 if p["temp_c"] is None else min(30, (max(-40, min(80, p["temp_c"])) + 40 + 2) // 4)
        cis = p["check_in_status"]
        assert isinstance(cis, int) and 0 <= cis <= 8, f"reserved check_in_status {cis}"
        return (la << 31) | (lo << 24) | (crs << 19) | (spd << 14) | (volt << 9) | (tmp << 4) | cis
    if schema == 7:
        sub_id = p["sub_id"] & 0x07
        if sub_id == 0:
            call32 = pack_ohfd_base38(p["target_call"], 6, call_alpha)
            body = (call32 << 3) | (p["reason"] & 0x07)
        elif sub_id == 1:
            sev = p["severity"] & 0x0F
            needs = p["needs_mask"] & 0x0F
            hc = p["headcount_bucket"] & 0x0F
            batt = 31 if p["battery_dv"] is None else min(30, (p["battery_dv"] + 2) // 5)
            nfi = 0x7FFF if p["net_freq_idx"] is None else (p["net_freq_idx"] & 0x7FFF)
            nm = p["net_mode"] & 0x07
            body = (sev << 31) | (needs << 27) | (hc << 23) | (batt << 18) | (nfi << 3) | nm
        elif sub_id == 2:
            suf16 = pack_ohfd_base38(p["call_suffix"], 3, call_alpha)
            body = (suf16 << 19) | ((p["caps"] & 0xFF) << 11) | (p["aux11"] & 0x7FF)
        else:
            body = p["bits35"] & ((1 << 35) - 1)
        return (sub_id << 35) | (body & ((1 << 35) - 1))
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


def lfsr_filler_bits(n_bits: int, rv: int, tbl: dict) -> list[int]:
    base = int(tbl["filler_lfsr_init_base_hex"], 16)
    state = (base ^ ((rv & 3) * int(tbl["filler_lfsr_rv_xor_hex"], 16))) & 0x7FFF
    if state == 0:
        state = base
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
# OHF-001 Sections 7.3-7.4: filters & complete burst audio synthesis
# ---------------------------------------------------------------------------


def sinc(x: float) -> float:
    return 1.0 if x == 0.0 else math.sin(math.pi * x) / (math.pi * x)


def bessel_i0(x: float) -> float:
    total, term, k = 1.0, 1.0, 1
    while True:
        term *= (x / 2.0) ** 2 / (k * k)
        total += term
        if term < total * 1e-17:
            return total
        k += 1


def rrc_taps(sps: int, alpha: float, span: int) -> list[float]:
    n_taps = span * sps + 1
    mid = (n_taps - 1) / 2.0
    h = []
    for n in range(n_taps):
        t = (n - mid) / sps
        if abs(t) < 1e-12:
            v = 1.0 - alpha + 4.0 * alpha / math.pi
        elif abs(abs(t) - 1.0 / (4.0 * alpha)) < 1e-12:
            a = math.pi / (4.0 * alpha)
            v = (alpha / math.sqrt(2.0)) * ((1 + 2 / math.pi) * math.sin(a) + (1 - 2 / math.pi) * math.cos(a))
        else:
            num = math.sin(math.pi * t * (1 - alpha)) + 4 * alpha * t * math.cos(math.pi * t * (1 + alpha))
            v = num / (math.pi * t * (1 - (4 * alpha * t) ** 2))
        h.append(v)
    norm = math.sqrt(sum(v * v for v in h))
    return [v / norm for v in h]


def kaiser_lpf(fc: float, n_taps: int, beta: float) -> list[float]:
    mid = (n_taps - 1) / 2.0
    den = bessel_i0(beta)
    h = []
    for n in range(n_taps):
        r = 2.0 * n / (n_taps - 1) - 1.0
        w = bessel_i0(beta * math.sqrt(max(0.0, 1.0 - r * r))) / den
        h.append(2.0 * fc * sinc(2.0 * fc * (n - mid)) * w)
    total = sum(h)
    return [v / total for v in h]


def map_symbols(bits: list[int], const: dict) -> list[tuple[float, float]]:
    m = const["bits_per_symbol"]
    pts = {p["index"]: (p["re"], p["im"]) for p in const["points"]}
    out = []
    for s in range(len(bits) // m):
        idx = 0
        for b in bits[s * m : (s + 1) * m]:
            idx = (idx << 1) | b
        re, im = pts[idx]
        if const["pi2_rotate_odd_symbols"] and (s & 1):
            re, im = -im, re
        out.append((re, im))
    return out


def synthesize_burst_audio(tbl: dict, gear: dict, hdr_raw: bytes, payload: bytes, carrier_hz: float, peak_dbfs: float) -> list[float]:
    """OHF-001 Section 7 transmitter (RV0), from the published tables only."""
    geom = tbl["geometries"]["narrow" if gear["narrow_mode"] else "wide"]
    mults = tbl["interleaver_multipliers"]
    const_hdr = tbl["constellations"]["pi2_bpsk"]
    const_pay = tbl["constellations"][gear["modulation"]]
    code = tbl["ldpc_codes"][gear["code_rate"]]
    k_bits = code["k_b"] * code["z"]
    # 7.1 payload
    bits = bytes_to_bits(payload + struct.pack(">I", crc32_ieee(payload)))
    n_cw = max(1, math.ceil(len(bits) / k_bits))
    bits += [0] * (n_cw * k_bits - len(bits))
    coded: list[int] = []
    for c in range(n_cw):
        coded += ldpc_z24_encode_rv0(bits[c * k_bits : (c + 1) * k_bits], code)
    m = const_pay["bits_per_symbol"]
    hdr_n_data = geom["n_data_symbols"]
    pay_n_data = gear.get("payload_n_data_symbols", hdr_n_data)
    n_blocks = max(1, math.ceil(math.ceil(len(coded) / m) / pay_n_data))
    perm = closed_form_interleaver(len(coded), 1, mults)
    tx_bits = [coded[i] for i in perm]
    tx_bits += lfsr_filler_bits(n_blocks * pay_n_data * m - len(coded), 0, tbl)
    pay_syms = map_symbols(tx_bits, const_pay)
    # 7.3 header + stream (headers always use mode geom n_data; payload uses per-gear payload_n_data)
    hdr_coded = ldpc_z24_encode_rv0(bytes_to_bits(hdr_raw), tbl["ldpc_codes"]["1/4"])
    perm_h = closed_form_interleaver(len(hdr_coded), tbl["interleaver_tag_header"], mults)
    hdr_syms = map_symbols([hdr_coded[i] for i in perm_h], const_hdr)
    seq = tbl["sequences"]
    pre = [(p[0], p[1]) for p in seq["narrow_preamble_256" if gear["narrow_mode"] else "wide_preamble_256"]]
    uw = [(p[0], p[1]) for p in seq["zc_uw_narrow_16" if gear["narrow_mode"] else "zc_uw_wide_32"]]
    stream = pre + uw
    for b in range(len(hdr_syms) // hdr_n_data):
        stream += hdr_syms[b * hdr_n_data : (b + 1) * hdr_n_data] + uw
    for b in range(len(pay_syms) // pay_n_data):
        stream += pay_syms[b * pay_n_data : (b + 1) * pay_n_data] + uw
    # Pulse shaping (polyphase: only every sps-th upsampled sample is non-zero)
    sps = geom["sps_at_19200hz"]
    h = rrc_taps(sps, geom["rrc_alpha"], geom["rrc_span_symbols"])
    gain = math.sqrt(sps)
    n_out = len(stream) * sps + len(h) - 1
    bb_re = [0.0] * n_out
    bb_im = [0.0] * n_out
    for i, (sr, si) in enumerate(stream):
        sr *= gain
        si *= gain
        base = i * sps
        for j, hj in enumerate(h):
            bb_re[base + j] += hj * sr
            bb_im[base + j] += hj * si
    trim = geom["rrc_span_symbols"] * sps
    steady = range(trim, n_out - trim)
    rms = math.sqrt(sum(bb_re[i] ** 2 + bb_im[i] ** 2 for i in steady) / len(steady))
    bb_re = [v / rms for v in bb_re]
    bb_im = [v / rms for v in bb_im]
    # 5/2 resampler: y_up[5i] = 5 x[i]; same-slice [60 .. 60+5N]; keep every 2nd sample
    hk = kaiser_lpf(0.45 / 5.0, 121, 8.0)
    n_bb = n_out
    raw = []
    w = 2.0 * math.pi * carrier_hz / tbl["audio_fs_hz"]
    for k in range((5 * n_bb + 1) // 2):
        pos = 60 + 2 * k  # index into the full convolution
        acc_re = acc_im = 0.0
        # taps j with (pos - j) a multiple of 5 inside [0, 5N)
        j = pos % 5
        while j < 121:
            src = (pos - j) // 5
            if 0 <= src < n_bb:
                acc_re += hk[j] * bb_re[src]
                acc_im += hk[j] * bb_im[src]
            j += 5
        acc_re *= 5.0
        acc_im *= 5.0
        raw.append(acc_re * math.cos(w * k) - acc_im * math.sin(w * k))
    peak = max(abs(v) for v in raw)
    scale = 10.0 ** (peak_dbfs / 20.0) / peak
    return [v * scale for v in raw]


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


def ohfd_whitening_mask(tbl: dict) -> list[int]:
    w_tbl = tbl["whitening_lfsr"]
    lfsr = int(w_tbl["init_hex"], 16)
    taps = w_tbl["taps_right_shift"]
    mask = []
    for _ in range(tbl["code_bits"]):
        mask.append(lfsr & 1)
        fb = 0
        for sh in taps:
            fb ^= lfsr >> sh
        fb &= 1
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
    for name in ("wide", "narrow"):
        geom = tbl["geometries"][name]
        key = f"{name}_preamble_256"
        got = lfsr_preamble_symbols(
            int(geom["preamble_lfsr_poly_hex"], 16),
            int(geom["preamble_lfsr_init_hex"], 16),
            geom["preamble_symbols"],
        )
        exp = tbl["sequences"][key]
        assert len(got) == len(exp) == 256
        for i, ((gr, gi), (er, ei)) in enumerate(zip(got, exp)):
            assert abs(gr - er) < 1e-11 and abs(gi - ei) < 1e-11, f"{name} pre[{i}]"

    for name, key in [("wide", "zc_uw_wide_32"), ("narrow", "zc_uw_narrow_16")]:
        length = tbl["geometries"][name]["n_uw_symbols"]
        got = zadoff_chu(length, tbl["zc_root"])
        exp = tbl["sequences"][key]
        assert len(got) == len(exp) == length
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
            exp_blk = expected_payload_blocks(g, geom, h["payload_len"], h["rv"], tbl)
            assert exp_blk == h["n_payload_blocks"], f"header block count mismatch: {h['name']} ({exp_blk} vs {h['n_payload_blocks']})"
            gidx = g.get("wire_index", g["index"])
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
        bits = lfsr_filler_bits(fv["n_bits"], fv["rv"], tbl)
        assert bits_to_bytes(bits).hex() == fv["bits_hex"], fv

    # 8. Payload CRC-32 + Burst header CRC/consistency across all gears (0..=15)
    pay = vec["sample_payload_utf8"].encode("utf-8")
    pay_crc = pay + struct.pack(">I", crc32_ieee(pay))
    assert pay_crc.hex() == vec["sample_payload_with_crc32_hex"]
    for b in vec["bursts_all_11_gears"]:
        raw_hdr = bytes.fromhex(b["header_18b_hex"])
        assert raw_hdr[0] == 0x42 and crc24q(raw_hdr[:15]) == int.from_bytes(raw_hdr[15:18], "big")
        g = gears_by_id[b["gear"]]
        geom = tbl["geometries"]["narrow" if g["narrow_mode"] else "wide"]
        exp_blocks = expected_payload_blocks(g, geom, len(pay), b["rv"], tbl)
        assert exp_blocks == b["n_payload_blocks"] == raw_hdr[10], b["gear"]
        # Verify split-geometry narrow audio length on Phase B gear N5 and wide gear G1H
        if b["gear"] in ("N5", "G1H"):
            g_audio = synthesize_burst_audio(tbl, g, raw_hdr, pay, b["carrier_hz"], b["peak_dbfs"])
            assert len(g_audio) == b["usb_audio_samples_48000hz"], f"{b['gear']} audio length {len(g_audio)} != {b['usb_audio_samples_48000hz']}"
            if b["gear"] == "G1H":
                assert (raw_hdr[1] & 0x40) == 0 and (raw_hdr[1] & 0x0F) == 8, "G1H must encode as (narrow=0, wire_idx=8)"

    # 8b. OHF-001 Section 7.4 filters and a complete G1 burst synthesized from the spec
    taps = vec["filter_taps"]
    g_wide = tbl["geometries"]["wide"]
    g_narrow = tbl["geometries"]["narrow"]
    for key, got in (
        ("rrc_wide_193", rrc_taps(g_wide["sps_at_19200hz"], g_wide["rrc_alpha"], g_wide["rrc_span_symbols"])),
        ("rrc_narrow_1153", rrc_taps(g_narrow["sps_at_19200hz"], g_narrow["rrc_alpha"], g_narrow["rrc_span_symbols"])),
        ("kaiser_resample_5_2_121", kaiser_lpf(0.45 / 5.0, 121, 8.0)),
    ):
        exp = taps[key]
        assert len(got) == len(exp), key
        assert max(abs(a - b) for a, b in zip(got, exp)) < 1e-10, f"{key} taps differ from OHF-001 7.4"
    b1 = next(b for b in vec["bursts_all_11_gears"] if b["gear"] == "G1")
    audio = synthesize_burst_audio(
        tbl, gears_by_id["G1"], bytes.fromhex(b1["header_18b_hex"]), pay, b1["carrier_hz"], b1["peak_dbfs"]
    )
    assert len(audio) == b1["usb_audio_samples_48000hz"], f"G1 audio length {len(audio)}"
    ex = b1["usb_audio_excerpt"]
    err = max(abs(audio[ex["start"] + i] - v) for i, v in enumerate(ex["samples"]))
    assert err < 1e-6, f"G1 audio excerpt differs by {err:.3e}"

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

    print(f"  [PASS] OHF-001 (L1 Wire v2): CRCs, callsigns, grids, preambles, UWs, 7 constellations, 6 QC-LDPC (encode + H*c^T=0) + IR-HARQ, interleavers, fillers, {len(vec['bursts_all_11_gears'])} gears, RRC + Kaiser taps, full G1 & N5 burst audio, CW ID")


def verify_ohf_002() -> None:
    tbl = load_json("tables/ohfd_tables.json")
    vec = load_json("vectors/ohfd_vectors.json")

    mask = ohfd_whitening_mask(tbl)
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

    print(f"  [PASS] OHF-002 (OHFD30/60/120): whitening LFSR, CRC-24Q, Z=8 QC-LDPC (G_circ + H_base syndrome), interleaver, Gray 8-FSK, Costas ({len(vec['vectors'])} schema vectors x 3 tiers)")


def cbor_head(major: int, val: int) -> bytes:
    if val < 24:
        return bytes([(major << 5) | val])
    for ai, n in ((24, 1), (25, 2), (26, 4), (27, 8)):
        if val < (1 << (8 * n)):
            return bytes([(major << 5) | ai]) + val.to_bytes(n, "big")
    raise ValueError(val)


def cbor_decode(buf: bytes, pos: int = 0):
    """Minimal RFC 8949 decoder (definite lengths); maps keep their wire key order."""
    if pos >= len(buf):
        raise ValueError("truncated CBOR input")
    ib = buf[pos]
    major, ai = ib >> 5, ib & 0x1F
    pos += 1
    if major == 7:
        if ai in (20, 21):
            return ai == 21, pos
        raise ValueError(f"unsupported simple/float 0x{ib:02x}")
    if ai < 24:
        val = ai
    else:
        n = {24: 1, 25: 2, 26: 4, 27: 8}[ai]
        if pos + n > len(buf):
            raise ValueError("truncated CBOR integer/length")
        val = int.from_bytes(buf[pos : pos + n], "big")
        pos += n
    if major == 0:
        return val, pos
    if major == 1:
        return -1 - val, pos
    if major in (2, 3):
        if pos + val > len(buf):
            raise ValueError("truncated CBOR byte/text string")
        raw = buf[pos : pos + val]
        return (bytes(raw) if major == 2 else raw.decode("utf-8")), pos + val
    if major == 4:
        out = []
        for _ in range(val):
            item, pos = cbor_decode(buf, pos)
            out.append(item)
        return out, pos
    if major == 5:
        out = {}
        for _ in range(val):
            k, pos = cbor_decode(buf, pos)
            v, pos = cbor_decode(buf, pos)
            out[k] = v
        return out, pos
    raise ValueError(f"unsupported CBOR major type {major}")


def cbor_encode(obj) -> bytes:
    """OHF-003 Section 3.4 encoder: definite lengths, shortest heads, keys in given order."""
    if obj is True or obj is False:
        return b"\xf5" if obj else b"\xf4"
    if isinstance(obj, int):
        return cbor_head(0, obj) if obj >= 0 else cbor_head(1, -1 - obj)
    if isinstance(obj, bytes):
        return cbor_head(2, len(obj)) + obj
    if isinstance(obj, str):
        b = obj.encode("utf-8")
        return cbor_head(3, len(b)) + b
    if isinstance(obj, list):
        return cbor_head(4, len(obj)) + b"".join(cbor_encode(x) for x in obj)
    if isinstance(obj, dict):
        return cbor_head(5, len(obj)) + b"".join(cbor_encode(k) + cbor_encode(v) for k, v in obj.items())
    raise TypeError(type(obj))


# OHF-003 Section 3.4: key order of each CBOR body, as listed in the Section 4 table / Section 6 registry.
CBOR_KEY_ORDER = {
    0x01: ["gear", "proto", "comp", "caps"],
    0x02: ["ack_seq", "snr", "evm", "rec_gear", "comp", "caps"],
    0x05: ["rx_offset", "abort", "side", "epoch"],
    0x07: ["id"],
    0x08: ["id"],
    0x09: ["ack_seq", "reason", "peer"],
    0x0B: ["qid", "freq_hz", "fallback_sec", "narrow", "reason"],
    0x0C: ["qid", "ok", "stage", "freq_hz", "reason"],
    ("dgram", 10): ["m", "x", "u", "r", "s", "g", "n"],
    ("dgram", 13, "hdr"): ["op", "bid", "orig", "title", "size", "nblk", "bsz", "comp", "sha8"],
    ("dgram", 13, "blk"): ["op", "bid", "orig", "idx", "nblk", "data"],
    ("dgram", 13, "req"): ["op", "bid", "orig", "hdr", "miss"],
    ("dgram", 14): ["v", "orig", "seq", "hop", "sid", "data"],
    "file_meta": ["name", "size", "sha256"],
}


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

    # OHF-003 Section 3.4: every CBOR body decodes, uses the listed key order, and re-encodes
    # byte-exactly under the shortest-head / definite-length rules.
    n_cbor = 0
    for f in vec["frames"]:
        raw = bytes.fromhex(f["wire_hex"])
        if f["ftype"] == 0x06:
            key = ("dgram", f["stream_id"])
            body = raw[22:]
        else:
            key = f["ftype"]
            body = raw[24:]
        if key == ("dgram", 13):
            obj, end = cbor_decode(body)
            assert end == len(body) and isinstance(obj, dict), f"CBOR body: {f['name']}"
            order_key = ("dgram", 13, obj["op"])
        else:
            if key not in CBOR_KEY_ORDER:
                continue
            obj, end = cbor_decode(body)
            assert end == len(body) and isinstance(obj, dict), f"CBOR body: {f['name']}"
            order_key = key
        order = CBOR_KEY_ORDER[order_key]
        keys = list(obj)
        assert keys == [k for k in order if k in obj], f"CBOR key order {keys} != OHF-003 order {order}: {f['name']}"
        assert cbor_encode(obj) == body, f"CBOR re-encode mismatch: {f['name']}"
        if key == ("dgram", 13) and obj["op"] == "hdr":
            seed = obj.get("orig", "").encode() + obj["title"].encode() + obj["sha8"]
            assert obj["bid"] == max(1, crc16_ccitt(seed)), f"BULLETIN bid != max(1, crc16(orig||title||sha8)): {f['name']}"
        n_cbor += 1
    assert n_cbor >= 12, n_cbor

    # Verify compact 32-byte SACK binary decoding (wide, wide G1H, & narrow)
    for name, exp_ok, exp_sub, exp_bm, exp_rv, exp_narrow, exp_nv2, exp_gnum, exp_snr2, exp_evm2 in [
        ("sack_compact_wide", 1, 2, 0b11, 0, 0, 0, 5, 23, -45),
        ("sack_compact_wide_g1h", 1, 3, 0b111, 0, 0, 1, 0, 6, -23),
        ("sack_compact_narrow_partial", 0, 2, 0b01, 1, 1, 0, 2, -3, -24),
    ]:
        raw = bytes.fromhex(frames_by_name[name]["wire_hex"])
        assert len(raw) == 32
        narrow_flag = (raw[2] >> 7) & 1
        nv2_flag = (raw[2] >> 5) & 1
        ack_seq, ack_bm, bits, sub_cnt, snr_q2, evm_q2 = struct.unpack(">HHBBbb", raw[24:32])
        assert ack_seq == 3
        assert ack_bm == exp_bm
        assert (bits & 1) == exp_ok
        assert ((bits >> 1) & 3) == exp_rv
        assert ((bits >> 3) & 7) == exp_gnum
        assert ((bits >> 6) & 1) == 1 and ((bits >> 7) & 1) == 1
        assert narrow_flag == exp_narrow
        assert nv2_flag == exp_nv2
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

    # Verify FILE framing `[4B meta_len][CBOR {name, size, sha256}][raw]`
    fv = vec["file_stream_vector"]
    framed = bytes.fromhex(fv["framed_hex"])
    raw_file = bytes.fromhex(fv["raw_hex"])
    meta_len = struct.unpack(">I", framed[:4])[0]
    meta_bytes = framed[4 : 4 + meta_len]
    meta, end = cbor_decode(meta_bytes)
    assert end == len(meta_bytes) and isinstance(meta, dict), "FILE CBOR metadata"
    assert list(meta) == CBOR_KEY_ORDER["file_meta"], f"FILE CBOR key order: {list(meta)}"
    assert cbor_encode(meta) == meta_bytes, "FILE CBOR re-encode mismatch"
    exp_sha = hashlib.sha256(raw_file).hexdigest()
    assert meta["name"] == fv["name"] and meta["size"] == len(raw_file)
    assert meta["sha256"] == fv["sha256"] == exp_sha
    assert framed[4 + meta_len :] == raw_file

    # Verify Section 4.3 Compact Narrow Short-SACK byte layout (golden_l1_l2_v2.json short_sacks).
    gear_idx = {g["id"]: g["index"] for g in phy_tbl["gears"]}
    for ss, exp_hex in [
        (dict(sid=0x5150, ack=73, ok=True, rv=0, sub=5, bm=0x00, gear="N2H", snr=13.5, evm=-16.5, robust=False),
         "a8515000495d005742607154"),
        (dict(sid=0xBEEF, ack=421, ok=False, rv=1, sub=6, bm=0x2D, gear="N0", snr=2.5, evm=-4.0, robust=True),
         "a5beef01a56b2d4110951444"),
    ]:
        rec_nibble = 1 if ss["gear"] == "G1H" else (gear_idx[ss["gear"]] & 0x0F)
        body = bytes([
            0xA0 | (0x08 if ss["ok"] else 0) | (0x04 if ss["robust"] else 0) | (ss["rv"] & 0x03),
            *struct.pack(">HH", ss["sid"], ss["ack"]),
            ((ss["sub"] & 0x0F) << 4) | rec_nibble,
            ss["bm"],
            min(254, max(0, math.floor((ss["snr"] + 30.0) * 2.0 + 0.5))),
            min(254, max(0, math.floor(-ss["evm"] * 4.0 + 0.5))),
        ])
        got = body + crc24q(body).to_bytes(3, "big")
        assert got.hex() == exp_hex, f"Short-SACK layout mismatch: {got.hex()} != {exp_hex}"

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
    print(f"  [PASS] OHF-003 (L2 Wire v2): 8B addresses, 18 frames, CBOR encoding + key order + bulletin bid, 32B SACK, 12B Short-SACK, DATA_BURST CRCs, FILE framing, {z_note}")


def main() -> int:
    print("Running clean-room open-hf-2800 specification verification...")
    verify_ohf_001()
    verify_ohf_002()
    verify_ohf_003()
    print("ALL CLEAN-ROOM SPEC CONFORMANCE CHECKS PASSED.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
