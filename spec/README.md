# `open-hf-2800` Public Open Specification (v1.0)

This directory contains the normative, over-the-air (OTA) protocol specifications, machine-readable FEC/constellation tables, and deterministic conformance test vectors for **`open-hf-2800`**.

> **Regulatory Public Documentation Notice (47 CFR § 97.309(a)(4) & § 97.113(a)(4)):**
> All modulation formats, framing structures, error-control codes, bit-level interleavers, callsign encodings, and lossless data-compression methods transmitted on air by `open-hf-2800` are publicly documented in this specification without restriction. All over-the-air transmissions are **100% cleartext** (no ciphers or codes intended to obscure message meaning). Link-layer compression uses unmodified standard **RFC 8878 `zstd`** (with **no custom dictionary**) and standard **RFC 1950 `zlib`**.

## Specification Index

| Document | Scope | Wire Magic / ID | Status |
| :--- | :--- | :---: | :--- |
| **[OHF-001](OHF-001-l1-phy-wire-v2.md)** | Layer 1 Wire v2 Physical Layer (`UW-SC-FDE`, `APSK`, `Z=24` QC-LDPC, Type-II IR-HARQ, Micro-Beacons, § 97.119 CW ID) | `0x42` | Frozen (`v2`) |
| **[OHF-002](OHF-002-ohfd-deep-snr.md)** | Deep-SNR Asynchronous Narrowband Beacon & Telemetry PHY (`OHFD30` / `OHFD60` / `OHFD120`, 8 Schemas, `Z=8` QC-LDPC) | Costas 8-FSK | Frozen (`v1`) |
| **[OHF-003](OHF-003-l2-link-protocol.md)** | Layer 2 Wire v2 Link Protocol (Headers, `SACK`, `DATA_BURST`, CBOR Control, Streams, MAC/NAV, QSY, `zstd`/`zlib`) | `0x32` | Frozen (`v2`) |
| **[OHF-004](OHF-004-conformance-and-vectors.md)** | Conformance Requirements, Machine-Readable Tables, Golden Vectors & Clean-Room Verification | — | Normative |

## Machine-Readable Artifacts

Every normative lookup table and golden vector is generated directly from the compiled Rust reference implementation (`ohf-phy` and `ohf-l2`) and verified bit-for-bit in CI so the specification cannot drift from on-air software:

- **`tables/ohf_phy_v2_tables.json`** — All 11 gears (`G0`, `N1`–`N3`, `G1`–`G7`), Wide/Narrow geometries, exact normalized coordinates and Gray bit labels for all 7 constellations, all 6 `Z=24` QC-LDPC `H_d` matrices, all 5 IR-HARQ `(H_ext1, H_ext2)` pairs, LFSR preambles, and Zadoff-Chu Unique Words.
- **`tables/ohfd_tables.json`** — `OHFD30`/`OHFD60`/`OHFD120` tier parameters, Base-38 & 6-bit text alphabets, 5-bit extended dBm power table, Gray 8-FSK map, Costas sync arrays, 432-bit whitening mask, and `Z=8` `QC-LDPC(432,144)` `H_base` & `G_circ` matrices.
- **`vectors/l1_v2_vectors.json`** — CRC, Base-38 callsign, Maidenhead grid, `BurstHeader` / Micro-Beacon, QC-LDPC & IR-HARQ (`RV0`–`RV2`), interleaver, filler LFSR, CW ID, reference RRC/Kaiser `filter_taps`, and all 11 gear bursts (with 64-sample `usb_audio_excerpt` references and informative digests).
- **`vectors/ohfd_vectors.json`** — End-to-end intermediate vectors (`info`, `CRC-24Q`, `LDPC`, `whitened+interleaved`, `172 symbols`) across all 8 schemas and 3 tiers.
- **`vectors/l2_v2_vectors.json`** — 8-byte L2 addresses, all 12 L2 `FrameType` wire encodings, `FILE` stream framing, and raw `zstd`/`zlib` compression vectors.
- **`verify_cleanroom.py`** — Standalone, zero-dependency Python 3 clean-room verifier implementing the normative bit-level algorithms strictly from `spec/tables/*.json` and checking every bit against `spec/vectors/*.json`.

## Related Implementation Interfaces (Informative, Non-OTA)

Local software interfaces are intentionally kept outside this over-the-air specification because they evolve independently of on-air interoperability:

- **Daemon Local TCP IPC (`:7350` JSON-lines) & Binary Telemetry (`:7351` `OHFT`):** [docs/15-daemon-ipc-and-telemetry.md](../docs/15-daemon-ipc-and-telemetry.md)
- **Embeddable C ABI Library (`libohf` + `ohf.h`):** [docs/20-c-abi-embedding.md](../docs/20-c-abi-embedding.md)
- **OHFD Operator & `ohf-igate` Gateway Guide:** [docs/21-ohfd-deep-snr-and-igate-guide.md](../docs/21-ohfd-deep-snr-and-igate-guide.md)
- **Part 97 Spectral Mask & Measurement Methodology:** [docs/14-part97-spectrum-compliance.md](../docs/14-part97-spectrum-compliance.md)

## Conventions & License

- Key words **MUST**, **MUST NOT**, **REQUIRED**, **SHOULD**, **SHOULD NOT**, and **MAY** are to be interpreted as described in RFC 2119.
- Unless stated otherwise, multi-byte integers are **big-endian (network byte order)** and byte-to-bit unpacking is **MSB-first** (bit `0` of byte `b` is `(b >> 7) & 1`).
- Hexadecimal literals use `0x` prefix; binary literals use `0b` prefix.
- **License:** MIT License (same as `open-hf-2800`), Copyright (c) 2026 Jason Milldrum (NT7S) and `open-hf-2800` contributors. Third parties are explicitly granted unrestricted permission to implement encoders, decoders, test harnesses, and derivative tools from this specification.
