# OHF-002: Deep-SNR Asynchronous Narrowband Mode (`OHFD30` / `OHFD60` / `OHFD120`)

- **Document ID:** `OHF-002`
- **Version:** `1.0`
- **Normative Tables:** [`tables/ohfd_tables.json`](tables/ohfd_tables.json)
- **Conformance Vectors:** [`vectors/ohfd_vectors.json`](vectors/ohfd_vectors.json)
- **Informative Reference TX Encoder:** [`../native/crates/ohf-phy/c_ref/ohf_deep_encode.h`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.h), [`ohf_deep_encode.c`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.c)

## 1. Overview & Sub-Band Allocation

`OHFD30`, `OHFD60`, and `OHFD120` form an asynchronous, continuous-phase 8-FSK weak-signal beacon and telemetry mode engineered for **−21.8 to −28.2 dB SNR** (2500 Hz noise reference) without GPS/NTP time synchronization, without callsign hash collisions, and with direct microcontroller / Si5351 transmission (`0.01 Hz` frequency resolution, zero floating-point math).

- **Default USB-DATA Sub-Band:** `2500–2700 Hz` (center `2600 Hz`, width `200 Hz`), cleanly above the four 500 Hz narrow slots (`600 / 1150 / 1700 / 2250 Hz`).
- **Complex Baseband Rate:** `800 Hz` (`48,000 Hz / 60`).
- **Modulation:** Continuous-phase 8-FSK (rectangular phase-continuous tone steps for Si5351 / direct synthesis; optional Gaussian smoothing MAY be applied on audio transmitters).
- **Synchronization:** Fully asynchronous — transmitters MAY start at any time and SHOULD randomize tone 0 within `[-80, +80 - BW]` Hz of sub-band center to avoid collisions.

### Tier Parameters

| Tier ID | Mode Name | `T_sym` | Samples @ 800 Hz | Tone Spacing `df = 1 / T_sym` | 0.01 Hz Step Formula (`tone ∈ 0..7`) | Occupied BW (`8 * df`) | Frame Duration (`172 * T_sym`) | Unique Order-7 Costas Sync Array |
| :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :--- |
| `0` | `OHFD30` | `160 ms` | `128` | `6.2500 Hz` | `tone * 625` | `50.0 Hz` | `27.52 s` | `[0, 1, 5, 3, 6, 2, 4]` |
| `1` | `OHFD60` | `320 ms` | `256` | `3.1250 Hz` | `floor((tone * 625 + 1) / 2)` | `25.0 Hz` | `55.04 s` | `[0, 1, 6, 4, 3, 5, 2]` |
| `2` | `OHFD120` | `640 ms` | `512` | `1.5625 Hz` | `floor((tone * 625 + 2) / 4)` | `12.5 Hz` | `110.08 s` | `[1, 3, 2, 5, 6, 0, 4]` |

All three tiers share identical bit-level framing, `CRC-24Q`, FEC, whitening, interleaving, and Gray 8-FSK mapping; the tier is identified solely by its symbol rate and Costas sync array.

## 2. 120-Bit (15-Byte) Information Frame Layout

Bits are packed **MSB-first** into 15 bytes (`info[0..15]`, bit `0` = MSB of `info[0]`):

```text
Bit Range | Width | Field     | Encoding
----------+-------+-----------+---------------------------------------------------------
  0..41   | 42 b  | callsign  | 8-char Base-38 (" 0-9A-Z/"), right-padded with space (0)
 42..45   |  4 b  | ssid      | Unsigned integer 0..=15
 46..70   | 25 b  | grid6     | 6-char Maidenhead (0..18,662,399) or 0x1FFFFFF (NO_FIX)
 71..75   |  5 b  | power_idx | Index 0..=27 into OHFD_POWER_TABLE_DBM, or 31 (N/A)
 76..78   |  3 b  | seq       | Rolling sequence counter 0..=7
 79..81   |  3 b  | schema    | Typed payload schema ID 0..=7
 82..119  | 38 b  | payload38 | Schema-specific 38-bit payload (Section 3)
```

### 2.1 Base-38 Callsign (42 Bits)
- Alphabet (`38` chars): `" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"` (space = `0`, `'0'..'9'` = `1..10`, `'A'..'Z'` = `11..36`, `'/'` = `37`).
- Callsign MUST be 2..8 non-space characters (up to 11 via Schema `7.2` `call_suffix`), uppercase, right-padded with `' '` to 8 characters: `val = Σ_{i=0..7} idx(c[i]) * 38^(7-i)`. Since `38^8 = 4,347,792,138,496 < 2^42`, every valid 8-character callsign fits without hashing.
- Canonical decoder validation rejects embedded spaces, values `>= 38^8`, and decoded callsigns shorter than 2 characters.

### 2.2 Maidenhead Grid (25 Bits)
Uses the exact 25-bit formula in `OHF-001` Section 3.3 (`4`-char grids expand with `MM`). `0x1FFFFFF` encodes `NO_FIX` (e.g. pre-GPS lock). Values in `18,662,400..0x1FFFFFE` are invalid and MUST be rejected.

### 2.3 Extended Signed TX Power Table (5 Bits)
`OHFD_POWER_TABLE_DBM` (`28` entries, indices `0..=27`, covering `-30 dBm` / `1 µW` through `+60 dBm` / `1 kW` in extended WSPR `0/3/7` 1-2-5 steps):
```text
Idx:   0   1   2   3   4   5   6   7  8  9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27
dBm: -30 -27 -23 -20 -17 -13 -10  -7 -3  0  3  7 10 13 17 20 23 27 30 33 37 40 43 47 50 53 57 60
```
- Index `31` (`0b11111`) denotes **N/A** (power omitted).
- Indices `28..=30` are reserved and MUST be rejected by decoders.
- Encoders quantize any signed dBm value to the nearest table entry (ties pick the lower index).

### 2.4 6-Bit Cleartext Alphabet (`TEXT6_ALPHABET`)
Used by Schema `0` (`5`-char tag, `30` bits) and Schema `4` (`6`-char text, `36` bits), right-padded with `' '` (index `0`), packed 6 bits per character MSB-first:
```text
 0..15:  ' ' '0' '1' '2' '3' '4' '5' '6' '7' '8' '9' 'A' 'B' 'C' 'D' 'E'
16..31:  'F' 'G' 'H' 'I' 'J' 'K' 'L' 'M' 'N' 'O' 'P' 'Q' 'R' 'S' 'T' 'U'
32..47:  'V' 'W' 'X' 'Y' 'Z' '/' '-' '+' '.' '?' '!' ':' '#' '@' '*' '='
48..63:  '_' '(' ')' '[' ']' '<' '>' ',' ';' '^' '$' '%' '&' ''' '"' '~'
```
*(Index `43` is `':'`, index `57` is `'^'`.)*

## 3. Payload Schemas (`0..=7`, 38 Bits Each)

Bit indices below are within `payload38` (bit `37` = MSB, bit `0` = LSB):

### Schema `0` — Propagation Beacon & Capabilities
- `bits 37..30` (`8 b`): `caps` bitmask (`0x01=QRP`, `0x02=POTA`, `0x04=SOTA`, `0x08=IGATE`, `0x10=BBS`, `0x20=WINLINK`, `0x40=WIDE`, `0x80=SPOTTER`).
- `bits 29..0` (`30 b`): `tag` (`5` chars in `TEXT6_ALPHABET`).

### Schema `1` — High-Altitude Balloon / Pico-Balloon Tracker *(Pre-v1.0 SondeHub-Mergeable Layout)*
- `bits 37..33` (`5 b`): `gps_even_sec` — `0..=29` denotes a live 3D GPS fix quantized to even UTC second `raw * 2` (`0, 2, 4, …, 58 s`) for SondeHub `(payload_callsign, datetime)` multi-receiver merging (`±29 s` skew tolerance); `30` = stale/cached GPS fix; `31` = no GPS lock / N/A. Receivers MUST NOT upload frames with `raw >= 30` to SondeHub or live APRS-IS position maps.
- `bits 32..26` (`7 b`): `grid8_suffix` (`0..=99` = 7th & 8th Maidenhead digits → ~500 m precision; `127` = N/A; `100..=126` invalid).
- `bits 25..16` (`10 b`): `altitude_m` (piecewise):
  - `0..=799`: `raw * 20` (`0..=15,980 m` in `20 m` steps — full U4B pico-balloon precision);
  - `800..=1022`: `16,000 + (raw - 800) * 120` (`16,000..=42,640 m` in `120 m` steps — stratospheric latex HABs);
  - `1023`: N/A.
- `bits 15..10` (`6 b`): `temp_c = raw * 2 - 70` (`-70..=+54 °C` in `2 °C` steps; `63` = N/A).
- `bits 9..4` (`6 b`): `voltage_mv = 1800 + raw * 60` (`1,800..=5,520 mV` in `60 mV` steps; `63` = N/A).
- `bits 3..0` (`4 b`): `speed_kt = raw * 12` (`0..=168 kt` / ~`311 km/h` in `12 kt` steps; `15` = N/A).

### Schema `2` — Remote Weather / Solar Repeater Telemetry
- `bits 37..31` (`7 b`): `voltage_dv = raw * 2` (`0.0..=25.2 V` in `0.2 V` steps; `127` = N/A).
- `bits 30..23` (`8 b`): `temp_c = -45.0 + raw * 0.5` (`-45.0..=+82.0 °C` in `0.5 °C` steps; `255` = N/A).
- `bits 22..16` (`7 b`): `pressure_hpa = 930 + raw` (`930..=1056 hPa` in `1 hPa` steps; `127` = N/A).
- `bits 15..10` (`6 b`): `humidity_pct = raw * 2` (`0..=100 %` in `2 %` steps; `63` = N/A; `51..=62` invalid).
- `bits 9..5` (`5 b`): `wind_kt = raw * 2` (`0..=60 kt` in `2 kt` steps; `31` = N/A).
- `bits 4..0` (`5 b`): `alarm_flags` (5-bit site health/alarm mask).

### Schema `3` — APRS `T#` 4-Channel Analog + 6-Bit Digital Telemetry
- `bits 37..30` (`8 b`): `ch[0]` (`0..=255`).
- `bits 29..22` (`8 b`): `ch[1]` (`0..=255`).
- `bits 21..14` (`8 b`): `ch[2]` (`0..=255`).
- `bits 13..6` (`8 b`): `ch[3]` (`0..=255`).
- `bits 5..0` (`6 b`): `digital_bits` (`6`-bit bitmask).

### Schema `4` — Short Cleartext Message / Park Reference / Paired Mode Comment
- `bits 37..36` (`2 b`): `category` (`0` = general, `1` = spot/mode/comment paired with Schema `5` `mode=14`, `2` = EmComm/net, `3` = custom).
- `bits 35..0` (`36 b`): `text` (`6` chars in `TEXT6_ALPHABET`).

### Schema `5` — Universal Cross-Band Self-Spot & Rendezvous
- `bits 37..23` (`15 b`): `freq_idx` (`0..=32,321` indexing the 21-segment `spot_freq_segments` table in [`tables/ohfd_tables.json`](tables/ohfd_tables.json) — exact `100 Hz` resolution across `160m–12m`, `10m` CW/Digi/SSB, `6m` CW/SSB/Digi, and `2m` weak-signal `144.000–144.350 MHz`, plus `5/12.5 kHz` FM simplex on `10m`, `6m`, `2m`, and `70cm`; `32,767` = N/A; `32,322..=32,766` reserved/invalid).
- `bits 22..19` (`4 b`): `mode` (`0=CW`, `1=SSB`, `2=FM`, `3=AM`, `4=OHF500`, `5=OHF2800`, `6=FT8`, `7=FT4`, `8=JS8`, `9=JTTY`, `10=RTTY`, `11=PSK`, `12=OLIVIA/MFSK`, `13=RESERVED`, `14=OTHER/SEE_TEXT` paired with Schema 4 `category=1`, `15=QRT`).
- `bits 18..0` (`19 b`): `activity_ref` (hex-partitioned):
  - `0x00000..=0x0FFFF`: POTA `US` (`US-0000`..`US-65535`);
  - `0x10000..=0x3FFFF`: POTA Top-12 entities (`CA, GB, DE, AU, JP, FR, IT, ES, PL, NL, SE, NZ`, `14 b` park number `0..=16,383`);
  - `0x40000..=0x4FFFF`: POTA global (`grid6`/callsign-inferred entity or overflow `0..=65,535`);
  - `0x50000..=0x7BFFF`: SOTA global summit index (`0..=180,223`);
  - `0x7C000..=0x7EFFF`: WWFF park number (`0..=12,287`);
  - `0x7F000`: General CQ; `0x7F001..=0x7F004`: `OHF500` Slot `1..=4` rendezvous; `0x7F005`: `OHF2800` rendezvous; `0x7F006`: see paired Schema 4 text; `0x7F007..=0x7FFFE`: reserved; `0x7FFFF`: None/N/A.

### Schema `6` — High-Precision Position & HF Check-In
- `bits 37..31` (`7 b`): `lat_sub7` (`0..=127`, sub-bin within the 6-char grid's `2.5'` latitude height, ~36 m resolution).
- `bits 30..24` (`7 b`): `lon_sub7` (`0..=127`, sub-bin within the 6-char grid's `5.0'` longitude width).
- `bits 23..19` (`5 b`): `course_deg = raw * 12` (`0..=348°` in `12°` steps; `31` = N/A; `30` reserved/invalid).
- `bits 18..14` (`5 b`): `speed_kt = raw * 2` (`0..=60 kt` in `2 kt` steps; `31` = N/A).
- `bits 13..9` (`5 b`): `voltage_v = raw * 0.5` (`0.0..=15.0 V` in `0.5 V` steps; `31` = N/A).
- `bits 8..4` (`5 b`): `temp_c = raw * 4 - 40` (`-40..=+80 °C` in `4 °C` steps; `31` = N/A).
- `bits 3..0` (`4 b`): `check_in_status` (`0=NONE`, `1=OK`, `2=CAMPED`, `3=MOVING`, `4=DELAYED`, `5=LOW_BATT`, `6=WX_HOLD`, `7=ASSIST`, `8=SOS`, `9..=15` reserved).

### Schema `7` — Sub-Typed Control Plane (`3 b sub_id + 35 b body`)
- `bits 37..35` (`3 b`): `sub_id`:
  - **`7.0` (`PageAck` — Wake-On-HF Direct Page & Closed-Loop ACK):** `bits 34..3` (`32 b`) = unhashed 6-char Base-38 `target_call` (`38^6 < 2^32`, 1..6 chars); `bits 2..0` (`3 b`) = `reason` (`0=QSO_REQ`, `1=MAIL_WAITING`, `2=OHF500_NOW`, `3=SKED_NOW`, `4=SPOT_OK`, `5=SPOT_REJECTED`, `6=CHECKIN_OK`, `7=EMCOMM_ACK`).
  - **`7.1` (`EmcommSitrep` — Grid-Down Situation Report):** `bits 34..31` (`4 b`) `severity` (`0=GREEN..3=RED`); `bits 30..27` (`4 b`) `needs_mask` (`0x1=POWER_OUT`, `0x2=WATER_NEED`, `0x4=MED_NEED`, `0x8=COMMS_ONLY`); `bits 26..23` (`4 b`) `headcount_bucket`; `bits 22..18` (`5 b`) `battery_v` (`0.0..=15.0 V` in `0.5 V` steps, `31`=N/A); `bits 17..3` (`15 b`) `net_freq_idx` (same table as Schema 5); `bits 2..0` (`3 b`) `net_mode` (`0=FM, 1=SSB, 2=CW, 3=OHF500, 4=OHF2800, 5=JS8, 6=WINLINK, 7=OTHER`).
  - **`7.2` (`ExtendedCall` — 9–11 Char Compound Callsign):** `bits 34..19` (`16 b`) = 3-char Base-38 `call_suffix` appended directly to header `callsign`; `bits 18..11` (`8 b`) = `caps`; `bits 10..0` (`11 b`) = `aux11`.
  - **`7.3..=7.6` (`Reserved`):** Reserved for post-`v1.0` growth (`bits35`).
  - **`7.7` (`Raw`):** `bits 34..0` (`35 b`) cleartext experimental payload (per 47 CFR § 97.113(a)(4) MUST NOT be encrypted).

## 4. Integrity, `Z = 8` QC-LDPC(432, 144), Whitening & Symbol Framing

1. **CRC-24Q:** Compute `CRC-24Q` (`OHF-001` Section 3.1) over `info[0..15]` and append 3 big-endian bytes → `msg[0..18]` (`144` bits).
2. **Systematic `Z = 8` `QC-LDPC(432, 144)`:**
   - Exact rate `1/3`: `18` information bytes (`144` bits) + `36` parity bytes (`288` bits) = `54` codeword bytes (`432` bits).
   - The parity-check matrix `H` (`288 × 432`, girth ≥ 6, constant row weight `5`) is defined by the `36 × 5` block table `OHFD_LDPC_H_BASE` in [`tables/ohfd_tables.json`](tables/ohfd_tables.json): entry `(bc, shift)` expands to `H[rb*8 + r, bc*8 + ((r + shift) mod 8)] = 1` for `r = 0..7`.
   - The corresponding systematic `18 × 36` byte-circulant generator table `OHFD_LDPC_G_CIRC` (`648` bytes, also in `tables/ohfd_tables.json`) encodes directly on microcontrollers without floats or matrix inversion:
     ```text
     cw[0..18] = msg[0..18]
     for bj in 0..36:
       acc = 0
       for bi in 0..18:
         acc ^= circ8_mul(msg[bi], G_CIRC[bi][bj])
       cw[18 + bj] = acc

     where circ8_mul(u, g):
       acc = 0
       for r in 0..8:
         if ((u >> (7 - r)) & 1) != 0: acc ^= rotate_right_8(g, r)
       return acc
     ```
3. **16-Bit LFSR Whitening (`x^16 + x^14 + x^13 + x^11 + 1`):**
   - Initialize `lfsr = 0xACE1` (`u16`).
   - For `i = 0..431`: `mask[i] = lfsr & 1`; `fb = (lfsr ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1`; `lfsr = (lfsr >> 1) | (fb << 15)`.
   - Unpack `cw` MSB-first and XOR with `mask`: `w[i] = ((cw[i/8] >> (7 - (i % 8))) & 1) ^ mask[i]`.
4. **Coprime Bit Interleaver:**
   - `interleaved[(i * 137 + 19) mod 432] = w[i]` for `i = 0..431`.
5. **Gray-Coded 8-FSK Mapping (`144` data symbols):**
   - Group `interleaved` into `144` 3-bit integers `val = (b0 << 2) | (b1 << 1) | b2`.
   - `data_sym[k] = GRAY8_ENC[val]`, where `GRAY8_ENC = [0, 1, 3, 2, 6, 7, 5, 4]`.
6. **4 × 7 Costas Sync Insertion (`172` total channel symbols):**
   - Sync positions: `[0, 55, 110, 165]` (7 Costas symbols at each position, interleaved with three 48-symbol data blocks):
     ```text
     [Costas(7)] [Data 0..47 (48)] [Costas(7)] [Data 48..95 (48)] [Costas(7)] [Data 96..143 (48)] [Costas(7)]
     ```
7. **Continuous-Phase 8-FSK Modulation:**
   - Symbol `k` transmits constant instantaneous frequency `f_k = f_tone0 + syms[k] * df` for duration `T_sym` with continuous phase across symbol boundaries (and optional short raised-cosine leading/trailing edge ramps at the start/end of the 172-symbol burst to prevent key clicks).
