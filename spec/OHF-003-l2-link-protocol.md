# OHF-003: Layer 2 Wire v2 (`0x32`) Link Protocol Specification

- **Document ID:** `OHF-003`
- **Version:** `1.0` (Wire Protocol Version `0x32`, `CONNECT` `proto = "ohf2800-l2-v3.2"`)
- **Conformance Vectors:** [`vectors/l2_v2_vectors.json`](vectors/l2_v2_vectors.json)

## 1. Overview

`open-hf-2800` Layer 2 Wire v2 (`0x32`) rides directly inside Layer 1 Wire v2 (`0x42`) payloads (`OHF-001`). It provides:
- 1-to-1 session-isolated reliable multiplexed streams with IR-HARQ, resumable byte offsets, and stream-level abort.
- Connectionless FEC-protected datagrams (`DGRAM`) for CQ, rapid QSO, APRS TNC2, KISS, `#TALKGROUP` roundtable, 1-hop skip-zone relays, and FLAMP-style multicast bulletins.
- Fail-safe 2-phase coordinated CAT QSY (`QSY_REQ` / `QSY_ACK`).
- Shared-channel Virtual Carrier Sense (NAV) + CSMA/CA backoff and centralized 47 CFR § 97.119 station identification.

All multi-byte integers are **big-endian**. Control-frame metadata uses **RFC 8949 CBOR** maps encoded as described in Section 3.4.

## 2. 8-Byte Layer 2 Address Encoding

Layer 2 `src` and `dst` addresses use the same 38-character alphabet (`" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"`) and 11-character right-space-padded Base-38 packing as `OHF-001` Section 3.2:
```text
bits 63..6  (58 bits): Base-38 callsign / talkgroup / anycast name (1..11 chars)
bits  5..2   (4 bits): ssid (0..=15)
bit   1      (1 bit) : reserved (0)
bit   0      (1 bit) : broadcast flag (1 for anycast & #TALKGROUP; 0 for unicast)
```
- **Well-Known Anycast Destinations** (`broadcast = 1, ssid = 0`): `CQ`, `APRS`, `IGATE`, `BEACON`, `ALL`, `QST`.
- **Named `#TALKGROUP` Destinations:** Any non-anycast 1..11-character name with `broadcast = 1, ssid = 0` formats with a leading `#` (e.g. `#POTA`).

## 3. Fixed Frame Headers

### 3.1 Connected / Control Header (24 Bytes — All Types Except `DGRAM`)
```text
Offset | Size | Field      | Description
-------+------+------------+--------------------------------------------------
  0    |  1   | ver        | Magic + wire version = 0x32
  1    |  1   | ftype      | FrameType (Section 4)
  2    |  1   | flags      | Bitfield (Section 3.3)
  3    |  1   | stream_id  | Application stream ID 0..=255 (Section 6)
  4..5 |  2   | seq        | u16 frame sequence number
  6..7 |  2   | session_id | u16 non-zero session isolator (0 if stateless)
  8..15|  8   | src        | 8-byte source CallsignAddress (Section 2)
 16..23|  8   | dst        | 8-byte destination CallsignAddress (Section 2)
```

### 3.2 Connectionless `DGRAM` Header (22 Bytes — `ftype = 0x06`)
Omits `session_id`:
```text
Offset | Size | Field      | Description
-------+------+------------+--------------------------------------------------
  0    |  1   | ver        | 0x32
  1    |  1   | ftype      | 0x06 (DGRAM)
  2    |  1   | flags      | Bitfield (Section 3.3)
  3    |  1   | stream_id  | Application stream ID 0..=255 (Section 6)
  4..5 |  2   | seq        | u16 sequence number
  6..13|  8   | src        | 8-byte source CallsignAddress
 14..21|  8   | dst        | 8-byte destination CallsignAddress
 22..  | var  | payload    | Stream payload bytes (optionally compressed)
```

### 3.3 `flags` Byte Bitfield
```text
Bits   | Mask | Name / Context-Specific Meaning
-------+------+-----------------------------------------------------------------------
  0    | 0x01 | FLAG_WIDE_G1H (CONNECT / CONN_ACK: advertises v0.7 intermediate wide gear G1H,
       |      |                2400 Bd QPSK R=1/3, 1,200 bps; unused on handshake frames because
       |      |                compression is negotiated via CBOR `meta["comp"]`)
 1..0  | 0x03 | FLAG_COMP_MASK — payload compression on DATA / SubFrame: 0=NONE, 1=ZSTD, 2=ZLIB (3 resv)
  2    | 0x04 | FLAG_FIN (DATA / SubFrame end-of-stream)
       |      | FLAG_ACK_REQ (DGRAM 1-shot ACK request)
       |      | FLAG_WIDE_N1_BRIDGE (CONNECT / CONN_ACK wide-ladder N1 bridge cap)
  3    | 0x08 | FLAG_EOT_ID (station identification / end-of-transmission marker)
  4    | 0x10 | FLAG_URGENT (DATA preemptive chat priority)
       |      | FLAG_STREAM_ABORT_CAP (CONNECT / CONN_ACK file-transfer abort cap)
  5    | 0x20 | FLAG_NARROW_V2 (CONNECT / CONN_ACK: advertises OHF500 Phase B N0..N5 gears +
       |      |                 Compact Narrow Short-SACK; SACK with FLAG_NARROW=1: selects Phase B
       |      |                 rec_gear table; SACK with FLAG_NARROW=0 & rec_gear_num=0: selects wide G1H)
  6    | 0x40 | FLAG_FAST_TURN (CONNECT / CONN_ACK: advertises trimmed TX-tail fast RX->TX
       |      |                 turnaround, progressive long-burst SRO tracking, and support for
       |      |                 the 2-bit reverse-SACK gear hint on DATA / DATA_BURST)
 6..5  | 0x60 | FLAG_RV (on DATA / DATA_BURST: HARQ RV is always authoritative in the L1
       |      |          BurstHeader, never in L2 flags. When the peer advertised FLAG_FAST_TURN,
       |      |          bits 6..5 carry a 2-bit reverse-SACK gear hint on wide RV0 bursts:
       |      |          0=none/unproven, 1=avoid G2 SACK (use G1), 2=prefer wide G1 SACK over
       |      |          narrow N1, 3=wide G2 SACK safe. Receivers ignore/clear the hint on
       |      |          rx.rv > 0 HARQ retries and on link timeouts; legacy peers send 0.)
  7    | 0x80 | FLAG_NARROW (CONNECT / CONN_ACK / CONN_BUSY / top-level DATA_BURST narrow-only
       |      |              session mode; SACK narrow rec_gear qualifier)
       |      | FLAG_TX_EPOCH (DATA / SubFrame 1-bit transfer epoch toggle)
```

### 3.4 CBOR Encoding Rules
Every CBOR body in this document (control frames, and the `QSO`, `BULLETIN`, `RELAY` and `FILE` metadata maps) is encoded as follows, so that encoders produce the byte-exact `wire_hex` vectors:
- A single top-level **map** with **definite lengths** for every map, array, byte string and text string.
- Integers, lengths and map sizes in the **shortest** RFC 8949 head form (preferred serialization, §4.2.1).
- Map keys are text strings, emitted **in the order the keys are listed** in this document for that body (Section 4 table and Section 6 registry); optional keys that are absent are simply omitted. This is *not* the RFC 8949 §4.2.1 bytewise-sorted "core deterministic" order.
- Booleans are `0xF4` / `0xF5`; byte strings (e.g. `sha8`, `data`) are major type 2.
- Integer fields MUST be encoded as CBOR integers (major types `0`/`1`). No floating-point values appear in the published vectors; receivers MUST accept half-, single- and double-precision floats (as well as integers) on dB/metric fields where floating-point values are permitted (`snr` and `evm` in `CONN_ACK` and legacy CBOR `SACK`), and MUST accept map keys in any order.

## 4. Frame Types (`ftype`) & Wire Payloads

| Code | Name | Body Encoding |
| :---: | :--- | :--- |
| `0x01` | `CONNECT` | CBOR map: `gear` (str), `proto` (`"ohf2800-l2-v3.2"`), `comp` (array of `"zstd"`/`"zlib"`), `caps` (array of strings, e.g. `"chat"`, `"file"`, `"stream_abort"`). Sets `FLAG_WIDE_G1H`, `FLAG_EOT_ID`, `FLAG_WIDE_N1_BRIDGE`, `FLAG_STREAM_ABORT_CAP`, `FLAG_NARROW_V2`, and `FLAG_FAST_TURN` (when backend supports fast turnaround) in `flags`. |
| `0x02` | `CONN_ACK` | CBOR map: `ack_seq` (int), `snr` (int dB), `evm` (int dB), `rec_gear` (str), `comp` (array), `caps` (array). Sets `FLAG_WIDE_G1H`, `FLAG_EOT_ID`, `FLAG_WIDE_N1_BRIDGE`, `FLAG_STREAM_ABORT_CAP`, `FLAG_NARROW_V2`, and `FLAG_FAST_TURN` (when supported). |
| `0x03` | `DATA` | `stream_offset` (`u32` big-endian, 4 bytes) followed by stream payload bytes (decompressed according to `flags & 0x03`). |
| `0x04` | `SACK` | Exact **8-byte compact binary body** (32 bytes total including 24-byte header — fits in 1 `G2`/`N1` codeword). See Section 4.1. |
| `0x05` | `STREAM_RESUME` | CBOR map: `rx_offset` (int). For mid-session stream abort (only when peer advertised `FLAG_STREAM_ABORT_CAP`), also carries `abort: true`, `side: "tx"\|"rx"`, `epoch: 0\|1`. |
| `0x06` | `DGRAM` | 22-byte header + raw/compressed stream payload. |
| `0x07` | `ID_FRAME` | CBOR map: `id` (ASCII station ID string, e.g. `"DE NT7S 73"`). Sets `FLAG_EOT_ID`. |
| `0x08` | `DISCONNECT` | CBOR map: `id` (e.g. `"DE NT7S SK"`). Sets `FLAG_EOT_ID`. |
| `0x09` | `CONN_BUSY` | CBOR map: `ack_seq` (int), `reason` (`"busy"`), `peer` (active peer callsign). Sets `FLAG_EOT_ID`. |
| `0x0A` | `DATA_BURST` | Directory (`CRC-16`) + `1..=16` independently `CRC-32`-protected subframes. See Section 4.2. |
| `0x0B` | `QSY_REQ` | CBOR map: `qid` (`u16 >= 1`), `freq_hz` (`u64` HF/6m/4m dial Hz), `fallback_sec` (`6..=60`, default `30`), `narrow` (bool), optional `reason` (≤ 48 chars). |
| `0x0C` | `QSY_ACK` | CBOR map: `qid` (`u16`), `ok` (bool), `stage` (`"accept"\|"confirm"\|"commit"\|"reject"`), `freq_hz` (`u64`), optional `reason` (≤ 48 chars). |

### 4.1 Compact 8-Byte Binary `SACK` Body (`ftype = 0x04`)
```text
Byte  0..1 : ack_seq    (u16 big-endian)
Byte  2..3 : ack_bitmap (u16 big-endian; bit i = subframe i received OK)
Byte  4    : packed_bits
               bit  0   : ok (1 = all subframes / frame acknowledged)
               bits 2..1: next_rv (0..=3, requested IR-HARQ RV on NACK)
               bits 5..3: rec_gear_num (0..=7; combined with header FLAG_NARROW and FLAG_NARROW_V2:
                            FLAG_NARROW=0, FLAG_NARROW_V2=0     -> G0..G7;
                            FLAG_NARROW=0, FLAG_NARROW_V2=1     -> 0 -> G1H (1..=7 reserved);
                            FLAG_NARROW=1, FLAG_NARROW_V2=0     -> 0 -> G0, 1..=3 -> N1..N3, 4..=7 invalid;
                            FLAG_NARROW=1, FLAG_NARROW_V2=1     -> 0 -> N0, 1 -> N1H, 2 -> N2H, 3 -> N4, 4 -> N5)
               bit  6   : has_snr
               bit  7   : has_evm
Byte  5    : sub_count  (u8, 0..=16)
Byte  6    : snr_q2     (i8, SNR in 0.5 dB steps = round_ties_even(snr_db * 2))
Byte  7    : evm_q2     (i8, EVM in 0.5 dB steps = round_ties_even(evm_db * 2))
```
If a `SACK` carries a body length other than 8 bytes, receivers MAY fall back to CBOR decoding for legacy compatibility.

### 4.2 Multi-Subframe `DATA_BURST` Layout (`ftype = 0x0A`)
Enables partial-burst salvage even when the outer L1 `CRC-32` fails:
```text
[24B L2 Header]
[1B sub_count (1..=16)]
[2B * sub_count: big-endian u16 payload_len for each subframe]
[2B dir_crc16: CRC-16/CCITT-FALSE over bytes 0 .. (24 + 1 + 2 * sub_count)]
For each subframe i = 0 .. sub_count - 1:
  [1B sf_stream_id]
  [1B sf_flags (COMP_MASK, FIN, URGENT, TX_EPOCH)]
  [4B sf_stream_offset (u32 big-endian)]
  [payload_len bytes: subframe payload]
  [4B sf_crc32: big-endian IEEE CRC-32 over (sf_stream_id || sf_flags || sf_stream_offset || payload)]
```

### 4.3 Compact Narrow Short-SACK (OHF500 Phase B, `OHF-001` Section 7.5)
When a connected 500 Hz narrow session has negotiated `FLAG_NARROW_V2` on both `CONNECT` and `CONN_ACK` (and `session_id != 0`, `sub_count <= 8`, `ack_bitmap <= 0xFF`), the receiver MAY replace a 32-byte L2 `SACK` with a 12-byte headerless Short-SACK transmitted directly at L1:
```text
Byte  0    : 0xA0 | ok << 3 | robust_bpsk << 2 | (next_rv & 0x03)
               bits 7..4: magic nibble 0xA
               bit  3   : ok (1 = all subframes acknowledged)
               bit  2   : robust_bpsk (1 = sent as Robust π/2-BPSK, OHF-001 Section 7.5)
               bits 1..0: next_rv (0..=3)
Bytes 1..2 : session_id (u16 big-endian, non-zero)
Bytes 3..4 : ack_seq    (u16 big-endian)
Byte  5    : (sub_count & 0x0F) << 4 | (rec_gear_idx & 0x0F)
               bits 7..4: sub_count (0..=8)
               bits 3..0: rec_gear_idx (4-bit L1 GearId 0..=15)
Byte  6    : ack_bitmap (u8; bit i = subframe i received OK, 0..=7)
Byte  7    : snr_u8 (u8 = round_half_away((snr_db + 30) * 2), clamped 0..=254; SNR = snr_u8 / 2 - 30,
             0.5 dB steps; 0xFF = no SNR report)
Byte  8    : evm_u8 (u8 = round_half_away(-evm_db * 4), clamped 0..=254, only for evm_db <= 0;
             EVM = -evm_u8 / 4, 0.25 dB steps; 0xFF = no EVM report)
Bytes 9..11: CRC-24Q over bytes 0..=8 (3 bytes big-endian)
```
**Normative Binding & Step-Down Rules:**
- Receivers MUST only accept a Short-SACK for the active session when `state == CONNECTED`, `session_id != 0` matches, and the received carrier matches `session_carrier_hz` within `±150 Hz`. Because only a `FLAG_NARROW_V2` 500 Hz peer can emit a session-bound Short-SACK, a bound Short-SACK is accepted even if `CONN_ACK` was missed (implicit promotion, including when the caller initially promoted as wide on an ambiguous `N1` `DATA` frame); its arrival switches the session to 500 Hz `narrow_only` and marks the peer as `peer_narrow_v2`. Any other decoded Short-SACK MUST be ignored for session ACK state (and, on shared-channel MAC implementations, sets a `2.5 s` third-party NAV).
- Senders MUST step down lost Short-SACKs on repeated duplicate frames: `Fast QPSK (8 blocks) → Robust π/2-BPSK (12 blocks) → Legacy G0 full L2 SACK`, while keeping `DGRAM` (`session_id = 0`) and `sub_count > 8` ACKs on standard L2 `SACK`. Normal positive Short-SACKs use 2.0 dB SNR hysteresis between Fast QPSK and Robust `π/2-BPSK`: drop to Robust `π/2-BPSK` below `6.5 dB` narrow SNR, and once on Robust `π/2-BPSK` require `≥ 8.5 dB` narrow SNR before stepping back up to Fast QPSK.

### 4.4 ACKed Connectionless `DGRAM` Turn-Retry & Deduplication (`FLAG_ACK_REQ`)
When a sender transmits a unicast `DGRAM` with `FLAG_ACK_REQ = 1` and opt-in automatic retries (`max_retries ∈ 1..=3`):
- If no matching `SACK(ack_seq = seq)` arrives within `retry_timeout_sec` (default `6.0 s` wide / `10.0 s` narrow, clamped `2.0..=60.0 s`), the sender retransmits the **bit-identical** L2 `DGRAM` bytes with L1 `BurstHeader.rv = 3` (self-decodable Chase combining with the receiver's soft buffer, +3 dB SNR gain).
- If the receiver already decoded `(src, seq)` within its deduplication window (`300 s`, bounded to at most `256` entries with oldest-first eviction), it suppresses duplicate upper-layer delivery while re-transmitting a `SACK(ack_seq = seq, ok = true)` stepped down (`force_robust = true`) so a lost initial SACK recovers cleanly. If more than `256` distinct live `(src, seq)` tuples arrive within the `300 s` window, oldest-first eviction bounds memory usage and a later retry of an evicted tuple may be delivered again to the upper layer.
- If all retries expire without a matching `SACK`, the sender emits a timeout failure event (`ok = false`) and clears pending retry state.

## 5. Open Lossless Compression (47 CFR § 97.309(a)(4))

Compression is signaled per `DATA` frame or `SubFrame` in `flags & 0x03`:
- **`0` (`COMP_NONE`):** Raw uncompressed bytes.
- **`1` (`COMP_ZSTD`):** Standard **RFC 8878 Zstandard** (`zstd`, default encoder level `3`), with **no custom dictionary**.
- **`2` (`COMP_ZLIB`):** Standard **RFC 1950 `zlib`** (`DEFLATE`, default encoder level `6`).

**Normative Safety Caps:**
- Encoders MUST NOT compress payloads shorter than 24 bytes or when compression yields fewer than `4` bytes of savings.
- Receivers MUST enforce a bounded decompression cap of **`16,384` bytes (`16 KiB`) per subframe** (and `64 KiB` for bulletins, `16 MiB` for `FILE` streams) to prevent decompression-bomb DoS, and MUST reject truncated streams.

## 6. Canonical `stream_id` Registry (`0..=255`)

| `stream_id` | Name | Transport | Wire Payload Format |
| :---: | :--- | :--- | :--- |
| `0` | `RAW_CQ` | `DGRAM` | UTF-8 text |
| `1` | `CHAT` | Urgent `DATA` / `DGRAM` | UTF-8 text (1-to-1 DM or `#TALKGROUP` broadcast) |
| `2` | `FILE` | Bulk `DATA` / `DATA_BURST` | `[4B big-endian meta_len][CBOR {name, size, sha256}][raw file bytes]` (`size <= 16 MiB`, `meta_len <= 16,384`; `sha256` is a 64-char lowercase hex CBOR `tstr`, compared case-sensitively) |
| `3` | `BBS` | Reliable CBOR | Remote mailbox / file-request RPC |
| `4` | `IMAGE` | Bulk / `DGRAM` | Binary image data (subject to § 97.3(c)(2)-(3) definitions and § 97.305(c) / § 97.307(f) subband/bandwidth rules) |
| `5` | `WINLINK` | Bulk Reliable | Raw Winlink B2F byte stream |
| `6` | `VOICE` | `DGRAM` | Reserved for digital voice (phone emission — blocked in HF data segments per § 97.305(c)) |
| `7` | `TELEMETRY` | `DGRAM` | Compact CBOR telemetry |
| `8` | `IP_GATEWAY` | Reliable / `DGRAM` | Reserved for Profile 2 (`ohf-ipd`) |
| `9` | `DTN` | Bulk Reliable | Reserved for Profile 3 (cleartext BPv7 DTN) |
| `10` | `QSO` | `DGRAM` | CBOR map: `m` (`0=CQ, 1=CALL, 2=EXCH, 3=REXCH, 4=TU, 5=TUNEXT, 6=AGN, 7=QRL`), optional `x` (exchange), `u` (tu_call), `r` (park/summit ref), `s` (snr_db), `g` (rec_gear), `n` (note) |
| `11` | `APRS` | `DGRAM` | Verbatim APRS TNC2 info field (zero CBOR overhead) |
| `12` | `KISS` | `DGRAM` | Raw KISS/AX.25 UI frame payload |
| `13` | `BULLETIN` | `DGRAM` | CBOR map (`op = "hdr"\|"blk"\|"req"`): `hdr` carries `{op, bid, orig?, title (≤64 Unicode chars), size (uncompressed, ≤64 KiB), nblk (≤256), bsz (RX 16..=1024, TX 64..=768), comp, sha8 (8B bstr prefix of uncompressed SHA-256)}`; `blk` carries `{op, bid, orig?, idx, nblk, data (compressed slice)}`; `req` carries `{op, bid, orig, hdr (bool), miss (≤64 indices)}`. `bid = max(1, crc16_ccitt(orig \|\| title \|\| sha8))`; `hdr`/`blk` omit empty `orig` while `req` always emits `orig`. |
| `14` | `RELAY` | `DGRAM` | CBOR `RelayEnvelope` `{v: 1, orig, seq, hop: 1, sid, data (≤2048B)}`. Relayer puts its own callsign in L1/L2 `src` (§ 97.119); `hop` MUST equal `1`; receivers MUST NEVER re-relay `StreamId::Relay`; MUST be blocked in unattended mode |
| `15..127` | *(Reserved)* | — | Future standard `open-hf-2800` profiles |
| `128..254` | *(Experimental)* | Any | Open cleartext user-defined sandbox |
| `255` | `EXTENDED` | Any | Reserved sub-protocol escape |

## 7. Session Isolation, MAC & Regulatory Normative Requirements

1. **Session Isolation:** Every connected session negotiates a non-zero 16-bit `session_id`. If simultaneous `CONNECT` frames cross between two peers, both select `min(local_sid, remote_sid)`. All in-session frames (`DATA`, `DATA_BURST`, `SACK`, `STREAM_RESUME`, `QSY_REQ`, `QSY_ACK`, `DISCONNECT`) MUST match the active `session_id`.
2. **Coordinated QSY Rollback:** On `QSY_REQ`, both stations verify legal/regulatory eligibility for the target frequency; after `QSY_ACK(stage="accept")` on the old frequency, both retune via CAT and verify contact on the target frequency (`confirm` → `commit`), rolling back atomically to the original frequency and narrow/wide mode if unconfirmed within `fallback_sec` (`6..=60 s`, default `30 s`).
3. **Shared-Channel MAC (NAV + CSMA/CA):** Overhearing third-party non-beacon frames expecting a reply sets a Virtual Carrier Sense (NAV) hold (`1.5–4.0 s`, hard-capped at `8.0 s`). Shared-channel transmissions wait for physical BUSY + NAV clear plus `DIFS = 0.25 s` and slotted random backoff (`slot = 0.25 s`, `CW ∈ [4, 16]`).
4. **Station ID & Regulatory Compliance:** Transmitters MUST identify with their callsign at least every 10 minutes (default 540 s timer) and at end of communication (`ID_FRAME` / `DISCONNECT` / CW ID) per 47 CFR § 97.119, MUST NOT transmit encrypted or obscured payloads (§ 97.113(a)(4)), and in unattended operation MUST enforce live-CAT frequency verification and subband bandwidth caps (§ 97.221, § 97.203(d)).
