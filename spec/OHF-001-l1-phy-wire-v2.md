# OHF-001: Layer 1 Wire v2 (`0x42`) Physical Layer Specification

- **Document ID:** `OHF-001`
- **Version:** `1.0` (Wire Protocol Version `2`, Header Magic `0x42`)
- **Normative Tables:** [`tables/ohf_phy_v2_tables.json`](tables/ohf_phy_v2_tables.json)
- **Conformance Vectors:** [`vectors/l1_v2_vectors.json`](vectors/l1_v2_vectors.json)

## 1. Overview & Signal Model

`open-hf-2800` Layer 1 Wire v2 (`0x42`) is a single-carrier **Unique-Word Single-Carrier Frequency-Domain Equalization (UW-SC-FDE)** waveform designed for HF SSB audio passbands (300–3000 Hz) and SDR I/Q transceivers under 47 CFR § 97.307(f)(3) (≤ 2.8 kHz wide) and § 97.221(c)(2) (≤ 500 Hz narrow).

| Parameter | Wide Mode (`G1`–`G7`) | Narrow Mode (`G0`, `N1`–`N3`) |
| :--- | :---: | :---: |
| Audio Sample Rate (`AUDIO_FS_HZ`) | `48,000 Hz` (real) | `48,000 Hz` (real) |
| Complex Baseband Rate (`BASEBAND_FS_HZ`) | `19,200 Hz` | `19,200 Hz` |
| Symbol Rate (`baud`) | `2,400 Bd` | `400 Bd` |
| Samples per Symbol at 19.2 kHz (`sps`) | `8` | `48` |
| RRC Roll-Off (`alpha`) | `0.15` | `0.18` |
| RRC Filter Span (`RRC_SPAN_SYM`) | `24` symbols (`193` taps) | `24` symbols (`1,153` taps) |
| Nominal Occupied Bandwidth (`baud * (1 + alpha)`) | `2,760 Hz` | `472 Hz` |
| Default USB-DATA Carrier Center(s) | `1,500 Hz` | `600`, `1,150`, `1,700`, `2,250 Hz` |
| Data Symbols per UW Block (`n_data`) | `96` | `24` |
| Unique-Word Length (`n_uw`) | `32` | `16` |
| Total Symbols per Block (`n_block = n_data + n_uw`) | `128` | `40` |
| Header Blocks (`hdr_blocks`, exact `576` symbols) | `6` | `24` |
| Preamble Length (`preamble_symbols`) | `256` | `256` |

## 2. Operational Gear Table (`0..=10`)

Each burst carries a 4-bit gear index in its `BurstHeader`:

| Index | Gear | Mode | Baud | Modulation | Bits/Sym (`m`) | LDPC Rate | `K` (bits) | `N` (RV0/3) | Ext Bits (RV1/2) |
| :---: | :---: | :---: | :---: | :--- | :---: | :---: | :---: | :---: | :---: |
| `0` | `G0` | Narrow | 400 | `π/2-BPSK` | 1 | `1/3` | 192 | 576 | 288 |
| `1` | `G1` | Wide | 2400 | `π/2-BPSK` | 1 | `1/3` | 192 | 576 | 288 |
| `2` | `G2` | Wide | 2400 | `QPSK` | 2 | `1/2` | 288 | 576 | 288 |
| `3` | `G3` | Wide | 2400 | `8-PSK` | 3 | `2/3` | 384 | 576 | 288 |
| `4` | `G4` | Wide | 2400 | `16-APSK` | 4 | `3/4` | 432 | 576 | 288 |
| `5` | `G5` | Wide | 2400 | `32-APSK` | 5 | `3/4` | 432 | 576 | 288 |
| `6` | `G6` | Wide | 2400 | `64-APSK` | 6 | `5/6` | 480 | 576 | 288 |
| `7` | `G7` | Wide | 2400 | `128-APSK` | 7 | `5/6` | 480 | 576 | 288 |
| `8` | `N1` | Narrow | 400 | `QPSK` | 2 | `1/2` | 288 | 576 | 288 |
| `9` | `N2` | Narrow | 400 | `8-PSK` | 3 | `2/3` | 384 | 576 | 288 |
| `10` | `N3` | Narrow | 400 | `16-APSK` | 4 | `3/4` | 432 | 576 | 288 |

Indices `11..=15` are reserved and MUST be rejected by Wire v2 receivers.

## 3. Checksums & Primitive Encodings

### 3.1 CRC Algorithms
All CRCs process bytes MSB-first unless noted by the polynomial standard:
- **CRC-16/CCITT-FALSE** (used in L2 `DATA_BURST` directories): polynomial `0x1021`, initial value `0xFFFF`, no reflection, no final XOR. Check(`"123456789"`) = `0x29B1`.
- **CRC-24Q (CRC-24/OPENPGP)** (used in L1 `BurstHeader` and OHFD): polynomial `0x1864CFB`, initial value `0xB704CE`, no reflection, no final XOR. Check(`"123456789"`) = `0x21CF02`. *(Note: This uses the RFC 4880 CRC-24/OPENPGP seed `0xB704CE` — referred to as `crc24q` in the reference codebase — which differs from zero-seeded RTCM CRC-24Q whose check value is `0xCDE703`.)*
- **CRC-32 (IEEE 802.3)** (appended to L1 payload and L2 subframes): reflected polynomial `0xEDB88320`, initial `0xFFFFFFFF`, final XOR `0xFFFFFFFF`, serialized as **4 big-endian bytes**. Check(`"123456789"`) = `0xCBF43926`.

### 3.2 Base-38 8-Byte Callsign + SSID Encoding
The 38-character alphabet is:
```text
Index:  0  1..10       11..36                      37
Chars: ' ' '0'..'9'    'A'..'Z'                    '/'
```
Given an ASCII uppercase callsign of 1..11 characters (after stripping an optional `-SSID` suffix where `SSID ∈ 0..=15`):
1. Right-pad with `' '` (index `0`) to exactly `11` characters `c[0..11]`.
2. Compute the 58-bit unsigned integer `val = Σ_{i=0..10} idx(c[i]) * 38^(10-i)` (since `38^11 < 2^58`).
3. Pack the 64-bit big-endian word:
   ```text
   bits 63..6  (58 bits): val
   bits  5..2   (4 bits): ssid  (0..=15)
   bits  1..0   (2 bits): spare (0..=3; 0 for data bursts, upper 2 bits of beacon_seq for micro-beacons)
   ```

### 3.3 25-Bit Maidenhead Grid Encoding
A 4-character grid `F1 F2 S1 S2` is expanded to `F1 F2 S1 S2 M M` with `is_6char = false`; a 6-character grid `F1 F2 S1 S2 U1 U2` sets `is_6char = true` (fields `A..R`, squares `0..9`, subsquares `A..X`).
```text
code = ((((f1 * 18 + f2) * 10 + s1) * 10 + s2) * 24 + u1) * 24 + u2
```
Valid codes lie in `0..18,662,400`. An absent grid (`""` / `NO_FIX`) is encoded as `0x1FFFFFF` (`is_6char = false`).

## 4. 18-Byte (144-Bit) `BurstHeader` Wire Format

Every burst begins with a self-describing 18-byte header (`15` body bytes + `3`-byte big-endian `CRC-24Q`), encoded in rugged **`π/2-BPSK`, `R = 1/4` QC-LDPC(576, 144)**.

### 4.1 Byte Layout — Standard Data Burst (`HDR_FLAG_BEACON = 0`)
```text
Byte  0     : magic_ver = 0x42  (high nibble 0x4, low nibble wire version 2)
Byte  1     : gear_flags
                bit 7   : 0 (data burst)
                bit 6   : narrow_mode (1 = Narrow 400 Bd, 0 = Wide 2400 Bd)
                bits 5..4: rv (redundancy version 0..=3)
                bits 3..0: gear_id (0..=10)
Bytes 2..9  : src callsign (8 bytes, Section 3.2, spare = 0)
Byte  10    : n_payload_blocks (1..=255)
Bytes 11..12: payload_len (u16 big-endian, uncompressed/L2 byte length BEFORE 4-byte CRC-32)
Bytes 13..14: seq_num (u16 big-endian, HARQ combining key)
Bytes 15..17: CRC-24Q over bytes 0..=14 (3 bytes big-endian)
```
Receivers MUST verify that `gear_spec(gear_id).narrow_mode == narrow_mode` (matching the burst's operational mode) and that `n_payload_blocks` equals the exact block count implied by `(gear_id, payload_len, rv)` (Section 7), rejecting inconsistent headers even if `CRC-24Q` passes.

### 4.2 Byte Layout — Header-Only Micro-Beacon (`HDR_FLAG_BEACON = 1`)
A Micro-Beacon carries zero payload blocks (`n_payload_blocks = 0`) and packs a 48-bit propagation payload (`word48`) across header bytes `1`, `2..9` (`spare`), and `10..14`:
```text
word48 layout (48 bits):
  bits 24..0  (25 bits): grid_code (Section 3.3, 0x1FFFFFF = none)
  bit  25      (1 bit) : is_6char
  bits 31..26  (6 bits): pwr_dbm (0..=63 dBm)
  bits 39..32  (8 bits): caps bitmask (0x01=QRP, 0x02=POTA, 0x04=SOTA, 0x08=IGATE,
                                       0x10=BBS, 0x20=WINLINK, 0x40=WIDE, 0x80=SPOTTER)
  bits 47..40  (8 bits): beacon_seq (0..=255)

Header byte mapping:
  Byte  0     : 0x42
  Byte  1     : 0x80 | (narrow_mode << 6) | (beacon_seq & 0x3F)
  Bytes 2..9  : src callsign (8 bytes, spare = beacon_seq >> 6)
  Byte  10    : caps
  Bytes 11..12: (word48 >> 16) & 0xFFFF (big-endian)
  Bytes 13..14: word48 & 0xFFFF         (big-endian)
  Bytes 15..17: CRC-24Q over bytes 0..=14 (3 bytes big-endian)
```

## 5. `Z = 24` QC-LDPC & Type-II IR-HARQ (`RV0`–`RV3`)

All L1 Wire v2 FEC codes are **Quasi-Cyclic Irregular Repeat-Accumulate (QC-IRA) LDPC** codes with lifting factor `Z = 24` and base codeword length `N = 24 * Z = 576` bits.

### 5.1 Base Parity-Check Matrix `H = [H_d | H_p]`
For rate `k_b / 24` (`m_b = 24 - k_b`, `K = k_b * 24`, `M = m_b * 24`, `r_mid = floor(m_b / 2)`):
- `H_d` (`m_b × k_b`) is the frozen shift matrix in [`tables/ohf_phy_v2_tables.json`](tables/ohf_phy_v2_tables.json). Each entry `s >= 0` expands to a `24 × 24` cyclic left-shift permutation `P^s` where check row `i` connects to variable `bc * 24 + (i + s) mod 24`; `-1` denotes the `24 × 24` zero block.
- `H_p` (`m_b × m_b`) is the fixed dual-diagonal IRA structure:
  - Column `0`: `H_p[0, 0] = P^1`, `H_p[r_mid, 0] = P^0`, `H_p[m_b - 1, 0] = P^1`, all other entries `-1`.
  - Columns `j = 1..m_b - 1`: `H_p[j - 1, j] = P^0`, `H_p[j, j] = P^0`, all other entries `-1`.

### 5.2 Linear-Time Systematic Encoding (`RV0` / `RV3`)
Given `K` information bits `u` split into `k_b` 24-bit blocks `u_0..u_{k_b-1}`:
1. Compute syndrome blocks `s_r[i] = XOR_{c: H_d[r,c] >= 0} u_c[(i + H_d[r,c]) mod 24]` for `r = 0..m_b-1`, `i = 0..23`.
2. Solve parity blocks `p_0..p_{m_b-1}`:
   - `p_0[i] = XOR_{r=0..m_b-1} s_r[i]`
   - `p_1[i] = s_0[i] XOR p_0[(i + 1) mod 24]`
   - For `row = 1..m_b - 2`: `p_{row+1}[i] = s_row[i] XOR p_row[i] XOR (p_0[i] if row == r_mid else 0)`
3. Output `576`-bit codeword `c = [u | p_0 | p_1 | ... | p_{m_b-1}]`.

### 5.3 Incremental Redundancy Extension (`RV1` / `RV2`)
For payload rates `1/3`, `1/2`, `2/3`, `3/4`, and `5/6`, two frozen `12 × k_b` base matrices `H_ext1` and `H_ext2` define `IR_EXT_BITS = 12 * 24 = 288` additional parity bits per codeword:
- `RV0` (initial TX) and `RV3` (self-decodable Chase refresh): transmit the `576`-bit base codeword.
- `RV1`: transmit `288` bits `p_ext1[r*24 + i] = XOR_{c: H_ext1[r,c] >= 0} u_c[(i + H_ext1[r,c]) mod 24]` (joint code `N = 864`).
- `RV2`: transmit `288` bits `p_ext2` from `H_ext2` (joint code `N = 1,152`).

## 6. Interleaving, Filler Bits & Constellation Mapping

### 6.1 Closed-Form Coprime Affine Interleaver
For bit count `N` and `tag` (`0` = header, `(rv & 3) + 1` = payload `RV0..RV3`):
1. `mult = [383, 383, 293, 417, 239][tag mod 5]`.
2. `stride = max(1, floor(N * mult / 1000))`; increment `stride` by `1` until `gcd(stride, N) == 1`.
3. `offset = floor(N * tag * 73 / 256)`.
4. `perm[i] = (stride * i + offset) mod N` for `i = 0..N-1`.
5. Transmitter outputs `tx_bits[i] = coded_bits[perm[i]]`.

### 6.2 Deterministic Filler Bits
When `slot_bits = n_payload_blocks * n_data * m` exceeds `total_coded_bits`, the remaining `slot_bits - total_coded_bits` bits are filled from a 15-bit Fibonacci LFSR (`x^15 + x^14 + 1`):
- `state = (0x4A80 ^ ((rv & 3) * 0x1357)) & 0x7FFF` (if `0`, set `0x4A80`).
- Per bit: `bit = ((state >> 14) ^ (state >> 13)) & 1`; `state = ((state << 1) | bit) & 0x7FFF`.

### 6.3 Constellations & Bit-to-Symbol Mapping
Bits are grouped MSB-first into `m`-bit indices `idx ∈ 0..2^m - 1` and mapped to unit-average-energy complex symbols `points[idx]`:
- **`π/2-BPSK` (`m = 1`):** `points = [+1, -1]`; odd symbol indices `((s + start_index) & 1) == 1` are rotated by `+j` (`(re, im) -> (-im, re)`).
- **`QPSK` (`m = 2`):** Gray-coded square QAM (`00 -> (-1-j)/√2`, `01 -> (-1+j)/√2`, `10 -> (+1-j)/√2`, `11 -> (+1+j)/√2`).
- **`8-PSK` (`m = 3`):** `points[k ^ (k >> 1)] = exp(j * (2πk/8 + π/8))` for `k = 0..7`.
- **`16/32/64/128-APSK` (`m = 4..7`):** Concentric rings (`[4,12]` radii `[1.0, 2.85]`; `[4,12,16]` `[1.0, 2.72, 4.87]`; `[4,12,20,28]` `[1.0, 2.65, 4.35, 6.10]`; `[8,16,24,32,48]` `[1.0, 2.15, 3.35, 4.65, 6.20]`) with quadrant symmetry (`00` Q1, `01` Q2, `11` Q3, `10` Q4) and frozen 2-opt bit labels published verbatim in [`tables/ohf_phy_v2_tables.json`](tables/ohf_phy_v2_tables.json).

## 7. Burst Assembly, Pulse Shaping & USB Upconversion

### 7.1 Payload Packing & Block Count
1. Append 4-byte big-endian IEEE `CRC-32` to the `payload_len`-byte L2 payload (`pay_crc`).
2. Unpack `pay_crc` MSB-first into bits; zero-pad to `n_cw = max(1, ceil(len_bits / K))` LDPC codewords.
3. Encode all `n_cw` codewords for `rv ∈ 0..=3` → `total_coded_bits = n_cw * rv_bit_len`.
4. `n_payload_blocks = max(1, ceil(ceil(total_coded_bits / m) / n_data))` (MUST be `<= 255`).
5. Interleave `total_coded_bits` with `tag = (rv & 3) + 1`, append LFSR filler to `n_payload_blocks * n_data * m`, and map to `pay_syms` starting at `start_index = 0`.

### 7.2 Preamble & Unique Word Sequences
- **256-Symbol `π/2-BPSK` LFSR Preamble:** 8-bit register `reg` initialized to `0xA5` (Wide, mask `0x1D`) or `0x5A` (Narrow, mask `0x71`). For `i = 0..255`: `bit = reg & 1`, `fb = popcount(reg & mask) & 1`, `reg = (reg >> 1) | (fb << 7)`, `pre[i] = j^(i mod 4) * (1 - 2 * bit)`.
- **Zadoff-Chu Unique Word (`ZC_ROOT = 5`):** For even length `N ∈ {32 (Wide), 16 (Narrow)}` and `n = 0..N-1`:
  `uw[n] = exp(-j * π * 5 * n^2 / N)`.

### 7.3 Symbol Stream & Audio Synthesis
1. Encode the 18-byte `BurstHeader` with `R=1/4` QC-LDPC (`576` bits), interleave with `tag = 0`, and map with `π/2-BPSK` (`start_index = 0`) → `576` header symbols (`hdr_blocks * n_data`).
2. Concatenate `all_data = [hdr_syms | pay_syms]` (`n_total_blocks = hdr_blocks + n_payload_blocks`).
3. Assemble symbol stream:
   ```text
   stream = [pre (256)] [uw] [blk_0] [uw] [blk_1] [uw] ... [blk_(n_total_blocks-1)] [uw]
   ```
4. Upsample `stream` into an array of length `stream.len() * sps` (placing `stream[i] * √sps` at index `i * sps`, leaving `sps - 1` trailing zeros after the last symbol) and perform full linear convolution with unit-energy RRC taps `h` (Section 7.4, `len = 24 * sps + 1`, `sum(h^2) = 1.0`).
5. Normalize `tx_bb` by the RMS of the steady-state interior `tx_bb[24*sps .. len - 24*sps]`.
6. Resample `tx_bb` (`N` samples at `19,200 Hz`) by exact rational factor `5 / 2` to `48,000 Hz`:
   - Zero-insert into length `5 * N` placing `tx_bb[i] * 5.0` at index `5 * i`.
   - Perform full linear convolution with the `121`-tap (`24 * 5 + 1`) Kaiser-windowed sinc LPF of Section 7.4 (`cutoff = 0.45 / 5 = 0.09`, `beta = 8.0`, DC-normalized to `sum(h) = 1.0`), take the centered `'same'` slice `[60 .. 60 + 5*N]`, and decimate by `2` (`step_by(2)`).
7. Mix to real USB passband at `carrier_hz`:
   `raw[i] = Re(x_48[i] * exp(+j * 2π * carrier_hz * i / 48000))`
   and normalize to target `peak_dbfs` (default `-3.0 dBFS` in conformance vectors): if `max(|raw|) > 1e-12`, `audio[i] = raw[i] * 10^(peak_dbfs / 20) / max(|raw|)`.

### 7.4 Filter Definitions
Both filters are linear-phase with an odd tap count `L` and center `mid = (L - 1) / 2`. `sinc(x) = sin(πx) / (πx)` with `sinc(0) = 1`, and `I0` is the zeroth-order modified Bessel function of the first kind. Reference taps are published in `vectors/l1_v2_vectors.json` (`filter_taps`).

- **Root-raised-cosine** (`sps`, roll-off `α`, `L = 24 * sps + 1`): for tap `n = 0..L-1` let `t = (n - mid) / sps` (in symbols) and
  ```text
  t == 0              : h[n] = 1 - α + 4α/π
  |t| == 1 / (4α)     : h[n] = (α / √2) * ((1 + 2/π) * sin(π / (4α)) + (1 - 2/π) * cos(π / (4α)))
  otherwise           : h[n] = (sin(π t (1 - α)) + 4 α t cos(π t (1 + α))) / (π t (1 - (4 α t)^2))
  ```
  then scale so that `sum(h^2) = 1`.
- **Kaiser-windowed sinc lowpass** (`L = 121`, `cutoff fc = 0.09` cycles/sample, `β = 8.0`): for tap `n = 0..L-1` let `k = n - mid` and `r = 2n / (L - 1) - 1`, then
  ```text
  w[n] = I0(β * sqrt(1 - r^2)) / I0(β)
  h[n] = 2 fc * sinc(2 fc * k) * w[n]
  ```
  then scale so that `sum(h) = 1`.

Floating-point audio is not bit-reproducible across implementations (summation order, fused multiply-add and libm differences change the last bits), so waveform conformance is judged by tolerance (`OHF-004` Section 1).

## 8. § 97.119(b)(1) Raised-Cosine CW Station ID

When sending an audio Morse station ID:
- Speed MUST be clamped to `5..=20 WPM` (default `18 WPM`); `dot_sec = 1.2 / wpm`, dash = `3` dots, intra-character gap = `1` dot, inter-character gap = `3` dots, word gap = `7` dots.
- Default audio tone `750 Hz` (`300..=2400 Hz`), amplitude `0.35`, raised-cosine edge ramp `6.0 ms`, `40 ms` lead/tail silence.
- Numeric `-SSID` suffixes are stripped from callsigns (`NT7S-7` → `DE NT7S`).
