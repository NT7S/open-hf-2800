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
 79..81   |  3 b  | schema    | Self-describing payload schema ID 0..=7
 82..119  | 38 b  | payload38 | Schema-specific 38-bit payload (Section 3)
```

### 2.1 Base-38 Callsign (42 Bits)
- Alphabet (`38` chars): `" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/"` (space = `0`, `'0'..'9'` = `1..10`, `'A'..'Z'` = `11..36`, `'/'` = `37`).
- Callsign MUST be 2..8 non-space characters (up to 11 via Schema 5 `call_suffix`), uppercase, right-padded with `' '` to 8 characters: `val = Σ_{i=0..7} idx(c[i]) * 38^(7-i)`. Since `38^8 = 4,347,792,138,496 < 2^42`, every valid 8-character callsign fits without hashing.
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

### Schema `1` — High-Altitude Balloon / Mobile Tracker
- `bits 37..31` (`7 b`): `grid8_suffix` (`0..=99` = 7th & 8th Maidenhead digits; `127` = N/A; `100..=126` invalid).
- `bits 30..21` (`10 b`): `altitude_m = raw * 30` (`0..=30,660 m` in 30 m steps; `1023` = N/A).
- `bits 20..14` (`7 b`): `temp_c = raw - 64` (`-64..=+62 °C`; `127` = N/A).
- `bits 13..8` (`6 b`): `voltage_mv = 1800 + raw * 60` (`1800..=5520 mV` in 60 mV steps; `63` = N/A).
- `bits 7..3` (`5 b`): `speed_kt = raw * 5` (`0..=150 kt` in 5 kt steps; `31` = N/A).
- `bit 2` (`1 b`): `gps_live` (`1` = live fix, `0` = stale/no fix).
- `bits 1..0` (`2 b`): `status_bits` (`0..=3`, application-defined).

### Schema `2` — Remote Weather / Solar Repeater Telemetry
- `bits 37..31` (`7 b`): `voltage_dv = raw * 2` (`0.0..=25.2 V` in `0.2 V` steps; `127` = N/A).
- `bits 30..24` (`7 b`): `temp_c = raw - 45` (`-45..=+81 °C`; `127` = N/A).
- `bits 23..17` (`7 b`): `pressure_hpa = 920 + raw` (`920..=1046 hPa`; `127` = N/A).
- `bits 16..11` (`6 b`): `humidity_pct = raw * 2` (`0..=100 %` in 2 % steps; `63` = N/A; `51..=62` invalid).
- `bits 10..6` (`5 b`): `wind_kt = raw * 2` (`0..=60 kt` in 2 kt steps; `31` = N/A).
- `bits 5..0` (`6 b`): `alarm_flags` (6-bit site alarm mask).

### Schema `3` — APRS `T#` 4-Channel Analog + 6-Bit Digital Telemetry
- `bits 37..30` (`8 b`): `ch[0]` (`0..=255`).
- `bits 29..22` (`8 b`): `ch[1]` (`0..=255`).
- `bits 21..14` (`8 b`): `ch[2]` (`0..=255`).
- `bits 13..6` (`8 b`): `ch[3]` (`0..=255`).
- `bits 5..0` (`6 b`): `digital_bits` (`6`-bit bitmask).

### Schema `4` — Short Cleartext Message / Park Reference
- `bits 37..36` (`2 b`): `category` (`0..=3`, e.g., `0` = general, `1` = POTA/SOTA ref).
- `bits 35..0` (`36 b`): `text` (`6` chars in `TEXT6_ALPHABET`).

### Schema `5` — Extended Compound Callsign (9–11 Characters)
- `bits 37..22` (`16 b`): `call_suffix` (`3`-char Base-38 continuation appended directly to header `callsign`, `38^3 = 54,872 < 2^16`).
- `bits 21..14` (`8 b`): `caps` bitmask.
- `bits 13..0` (`14 b`): `aux14` (user auxiliary data).

### Schema `6` — High-Precision Position & Mobile Telemetry
- `bits 37..31` (`7 b`): `lat_sub7` (`0..=127`, sub-bin within the 6-char grid's `2.5'` latitude height, ~36 m resolution).
- `bits 30..24` (`7 b`): `lon_sub7` (`0..=127`, sub-bin within the 6-char grid's `5.0'` longitude width).
- `bits 23..18` (`6 b`): `course_deg6` (`0..=63`, `course_deg = raw * 360 / 64`, `5.625°` steps).
- `bits 17..12` (`6 b`): `speed_kt` (`0..=63 kt`, `1 kt` steps).
- `bits 11..6` (`6 b`): `voltage_mv = 1800 + raw * 60` (`1800..=5580 mV`).
- `bits 5..0` (`6 b`): `temp_c = raw * 2 - 64` (`-64..=+62 °C` in `2 °C` steps).

### Schema `7` — Raw Experiment / Custom Telemetry
- `bits 37..0` (`38 b`): `bits38` (uninterpreted cleartext experimental payload; per 47 CFR § 97.113(a)(4) MUST NOT be encrypted).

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
