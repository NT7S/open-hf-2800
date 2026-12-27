# OHF-004: Conformance, Machine-Readable Tables & Verification Guide

- **Document ID:** `OHF-004`
- **Version:** `1.0`
- **Verifier Script:** [`verify_cleanroom.py`](verify_cleanroom.py)

## 1. Conformance Profiles

Independent third-party implementations MAY claim conformance to any subset of the following profiles:

| Profile | Normative Spec | Mandatory Test Vectors |
| :--- | :--- | :--- |
| **OHF-L1-TX / RX** | [OHF-001](OHF-001-l1-phy-wire-v2.md) | `tables/ohf_phy_v2_tables.json` + `vectors/l1_v2_vectors.json` |
| **OHF-OHFD-TX / RX** | [OHF-002](OHF-002-ohfd-deep-snr.md) | `tables/ohfd_tables.json` + `vectors/ohfd_vectors.json` |
| **OHF-L2-CORE** | [OHF-003](OHF-003-l2-link-protocol.md) | `vectors/l2_v2_vectors.json` |

### Mandatory Interoperability Requirements
1. **Bit-Exact Encoding:** An encoder claiming conformance to a profile MUST reproduce every bit-level hex vector (`header_18b_hex`, `ldpc_576b_hex`, `interleaved_576b_hex`, `rv0/1/2`, `symbols_172`, `wire_hex`) identically. CBOR bodies inside `wire_hex` follow the `OHF-003` Section 3.4 encoding rules. Compressed bytes (`zstd_hex`, `zlib_hex`) are decode-only vectors: an encoder is conformant if any RFC 8878 / RFC 1950 decoder restores the input, since compressor output varies between library versions.
2. **Waveform Tolerance:** Audio/baseband encoders (`OHF-001`) MUST produce bursts of exactly the published `usb_audio_samples_48000hz` length whose USB audio (synthesized per `OHF-001` Section 7.3 with `peak_dbfs = -3.0`) matches every published `usb_audio_excerpt` sample within `1e-6` (IEEE-754 double precision) or achieves EVM ≤ `-35 dB` against a reference receiver (single-precision / fixed-point DSP). Filter taps SHOULD match `filter_taps` within `1e-10`. The `usb_audio_q1e9_sha256` digest (`SHA-256` over the little-endian `i64` stream `round_half_away_from_zero(sample * 1e9)`) is **informative only**: it pins the Rust reference implementation against drift, and an independent implementation is not expected to reproduce it, because floating-point summation order, fused multiply-add and libm differences change the last bits.
3. **Header Consistency & Bounded Decompression:** Decoders MUST verify `n_payload_blocks == expected_payload_blocks(gear_id, payload_len, rv)` on `OHF-001` headers, MUST reject reserved OHFD power indices (`28..=30`) / out-of-range grid codes (`18,662,400..0x1FFFFFE`), and MUST enforce bounded decompression (`<= 16 KiB` per L2 subframe, `<= 64 KiB` per bulletin, `<= 16 MiB` per file).
4. **Regulatory Invariants:** Transmitters MUST NOT obscure or encrypt payloads (47 CFR § 97.113(a)(4)) and MUST provide periodic and end-of-transmission station identification (§ 97.119).

## 2. Machine-Readable Tables (`spec/tables/`)

### `tables/ohf_phy_v2_tables.json`
Contains all frozen Layer 1 Wire v2 (`0x42`) constants and matrices:
- `geometries.wide` / `geometries.narrow` — baud rates, RRC roll-off/span, UW & data block lengths, preamble LFSR polynomials/seeds, default carrier frequencies.
- `gears` — all 17 operational gears (`G0`–`G7`, wide `G1H`, narrow `N0`, `N1`–`N5`, `N1H`, `N2H`).
- `constellations` — exact unit-average-energy `[re, im]` points (rounded to 12 decimal places) and MSB-first bit strings for `pi2_bpsk`, `qpsk`, `8psk`, `16apsk`, `32apsk`, `64apsk`, and `128apsk`.
- `ldpc_codes` — all 6 `Z = 24` QC-LDPC base matrices (`1/4`..`5/6`, `r_mid`, `base_hd`), plus `harq_ext1` and `harq_ext2` (`12 × k_b`) for payload rates `1/3`..`5/6`.
- `sequences` — closed-form 256-symbol LFSR preambles (Wide & Narrow) and Zadoff-Chu UWs (`32` & `16` symbols).

### `tables/ohfd_tables.json`
Contains all frozen Deep-SNR (`OHFD30`/`OHFD60`/`OHFD120`) constants and matrices:
- `tiers` — exact symbol durations, tone spacings, occupied bandwidths, frame durations, and Costas arrays.
- `call_alphabet`, `text6_alphabet`, `power_table_dbm`, `gray8_enc`, `gray8_dec`, `sync_positions`.
- `whitening_lfsr` — polynomial, seed `0xace1`, and pre-expanded 432-bit `mask_432b_hex`.
- `ldpc_h_base` (`36 × 5` block-col/shift pairs) and `ldpc_g_circ_hex` (`18 × 36` byte-circulant generator rows).

## 3. Golden Conformance Vectors (`spec/vectors/`)

- **`vectors/l1_v2_vectors.json`:** CRC-16/24Q/32 check values, 8-byte L1 header callsigns, 25-bit Maidenhead grids, 3 full `BurstHeader` vectors (including narrow micro-beacon with 48-bit beacon words, `LDPC(576,144)`, and interleaved bits), all 6 QC-LDPC codes + IR-HARQ `RV1`/`RV2`, interleaver & LFSR filler samples, CW ID timing, reference RRC and Kaiser `filter_taps`, and all 17 operational gear bursts (each with a 64-sample `usb_audio_excerpt` tolerance reference and informative `usb_audio_q1e9_sha256`).
- **`vectors/ohfd_vectors.json`:** All 8 payload schemas (`0..=7`) across all 3 tiers (`OHFD30`/`60`/`120`) with intermediate hex outputs (`info_15b_hex`, `crc24q_3b_hex`, `msg_18b_hex`, `codeword_54b_hex`, `whitened_interleaved_54b_hex`, and final `symbols_172`).
- **`vectors/l2_v2_vectors.json`:** 8-byte L2 unicast/anycast/`#TALKGROUP` addresses, wire hex for all 12 L2 `FrameType`s (including 32-byte compact wide, `G1H`, and narrow `SACK`, 2-subframe `DATA_BURST`, `STREAM_RESUME` abort, `QSY_REQ`/`QSY_ACK`, `QSO`, `APRS`, `BULLETIN`, `RELAY`), `FILE` framing, and raw `zstd` / `zlib` compression vectors.

## 4. Automated Drift Detection & Clean-Room Verification

Two independent checks keep this specification permanently synchronized with the live modem:

1. **Rust CI Drift Guard (`cargo test --test spec_conformance`):**
   - `native/crates/ohf-phy/tests/spec_conformance.rs` and `native/crates/ohf-l2/tests/spec_conformance.rs` re-derive every table and vector from the compiled crates and assert exact equality against `spec/tables/*.json` and `spec/vectors/*.json` on every CI run.
   - To intentionally regenerate artifacts after a spec revision (run from `native/`, or pass `--manifest-path native/Cargo.toml`): `OHF_REGENERATE_SPEC=1 cargo test -p ohf-phy -p ohf-l2 --test spec_conformance --release`.
2. **Independent Zero-Dependency Clean-Room Verifier (`python3 spec/verify_cleanroom.py`):**
   - Imports **only** the Python 3 standard library (`hashlib`, `json`, `math`, `pathlib`, `struct`, `sys`, `zlib`, plus optional `zstd`/`zstandard`). Never imports `modem/` or `native/`.
   - Re-implements the `OHF-001` Section 7.4 RRC and Kaiser filters and synthesizes the complete `G1` burst audio from the published header, payload and tables, checking its length and `usb_audio_excerpt` within `1e-6`. It also re-implements CRC-16/24Q/32, Base-38 callsigns, Maidenhead grid packing, `BurstHeader` & Micro-Beacon framing, `Z=24` QC-LDPC & IR-HARQ (`RV0`–`RV2`), affine interleavers, filler & preamble LFSRs, Zadoff-Chu UWs, `OHFD` 15-byte packing + `Z=8` QC-LDPC + LFSR whitening + 172-symbol 8-FSK generation, and L2 Wire v2 header / `SACK` / `DATA_BURST` / `zlib` decoding strictly from `spec/tables/*.json`, asserting bit-exact parity with every vector in `spec/vectors/*.json`.
