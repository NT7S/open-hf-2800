# `open-hf-2800` Phase 2 — Bench RF Loopback & Async Sync WAV/IQ Modem

Self-synchronizing offline TX/RX toolchain (`bench/ohf_bench.py`) designed to generate real **48 kHz `USB-DATA` audio** (centered at 1,500 Hz) and **19.2 kHz complex `.cf32` SDR I/Q** bursts, pass them through a real amateur HF transceiver + dummy load + attenuator into a receiver/SDR, and blindly acquire, equalize, decode, and diagnose the captured RF waveform.

Zero UTC/GPS wall-clock synchronization is required.

---

## 1. Architecture & Module Map

```text
bench/
├── ohf_bench.py                     # CLI: tx, rx, loopback, analyze, verify-sync
├── open_hf_bench/
│   ├── framing.py                   # 24-byte (192-bit) self-describing Header (CRC-16 + §97.119 Callsign) + CRC-32 Payload
│   ├── sync.py                      # Dual-chirp CAZAC ZC preamble (2D delay-freq matched filter, +-250 Hz CFO) + UW CFO/SRO tracker
│   ├── audio_io.py                  # Exact 5:2 rational resampler (19.2 kHz <-> 48 kHz), analytic Hilbert USB up/down-converter, WAV & .cf32 I/Q
│   ├── impairments.py               # Synthetic rig stress model: 6th-order IIR SSB filter (GD ripple), CFO, SRO, Rapp PA, Watterson, QRN
│   ├── modem.py                     # End-to-end BenchModem: blind async acquire -> header decode -> SRO/CFO lock -> Turbo-FDE -> CRC-32
│   └── diagnostics.py               # 4-panel Bench RF Diagnostic Report PNG plotter
└── tests/
    └── test_bench.py                # Framing, WAV/.cf32 roundtrip (G0-G6), hostile rig loopback, and weak-signal sync Pd/Pfa tests
```

---

## 2. Wire Burst Structure (Zero Out-of-Band Coordination)

```text
┌────────────────────────┬────┬─────────────────────────┬────┬──────────────────────────┬────┐
│ Dual-Chirp ZC Preamble │ UW │ Rugged Header (192-bit) │ UW │ Payload Blocks (G0..G7)  │ UW │
│ 256 sym (0 dB PAPR)    │    │ pi/2-BPSK R=1/3 QC-LDPC │    │ APSK + QC-LDPC + CRC-32  │    │
│ +24.1 dB MF gain       │    │ Gear, Len, §97.119 ID   │    │ 3-Pass Turbo-FDE         │    │
└────────────────────────┴────┴─────────────────────────┴────┴──────────────────────────┴────┘
```

- **Wide gears (`G1`–`G7`):** 2,400 baud, RRC $\alpha=0.15$ → **2,504 Hz 99% OBW** ($<2.8\text{ kHz}$), **−51 dBc** pre-PA ACPR.
- **Narrow ACDS gear (`G0`):** 400 baud, RRC $\alpha=0.18$ → **425 Hz 99% OBW** ($<500\text{ Hz}$, § 97.221(c)(2)).

---

## 3. CLI Usage & Real Transceiver Bench Loopback Procedure

### Step A — Generate Test Bursts (48 kHz `USB-DATA` WAV or `.cf32` I/Q)
```bash
# Generate a G4 (16-APSK R3/4) test burst as 48 kHz mono WAV (1500 Hz USB passband) and 19.2 kHz .cf32 I/Q:
python3 bench/ohf_bench.py tx \
  --gear G4 --callsign NT7S \
  --message "CQ CQ DE NT7S OPEN-HF-2800 BENCH TEST 73" \
  --wav bench/results/tx_g4_usb_48k.wav \
  --iq  bench/results/tx_g4_19k2.cf32
```

### Step B — Hardware Wiring (100 W Amateur Rig + Dummy Load + SDR)
1. Connect the HF transceiver RF output to a **50 Ω dummy load** via a **−40 to −60 dB RF sampler / tap + inline attenuators** (verify total attenuation so peak power into the test SDR is $\le -20\text{ dBm}$!).
2. Configure the transceiver for **`USB-DATA`**, **2.7–3.0 kHz filter width**, **NB/NR OFF**, **Speech Processor OFF**, and adjust USB audio drive for **zero ALC deflection** (~20–35 W average clean output on a 100 W Class AB rig).
3. Play `tx_g4_usb_48k.wav` into the rig's USB audio input while recording either:
   - The off-air receiver's **48 kHz mono WAV** audio (`USB-DATA`, AGC-Slow), **or**
   - A **19.2 kHz complex `.cf32` baseband capture** from an SDR (Gqrx / SDR++ / GNU Radio) centered on `f_dial + 1500 Hz`.

### Step C — Blindly Decode & Generate 4-Panel Bench Diagnostic Report
```bash
# Decode a captured 48 kHz USB WAV and render Spectrum/Mask, Sync Peak, |H(f)|+Group Delay, and Constellation:
python3 bench/ohf_bench.py rx \
  --wav captured_rx_48k.wav \
  --plot bench/results/rig_loopback_report.png

# Inspect real PA spectral purity (PAPR, 99% OBW, and ACPR outside 2.8 kHz):
python3 bench/ohf_bench.py analyze --iq captured_tx_monitor_19k2.cf32
```

### Step D — Synthetic Hostile Bench Stress Test (No Hardware Needed)
```bash
# Simulate 48 kHz WAV -> 6th-order IIR SSB filter (GD ripple) -> Rapp Class AB PA -> Watterson -> +115 Hz CFO + 55 ppm SRO -> Blind RX:
python3 bench/ohf_bench.py loopback \
  --gear G4 --channel moderate --pa-tier tier1_class_ab \
  --snr 24 --cfo 115 --sro 55 \
  --plot bench/results/bench_loopback_g4_moderate.png

# Run unit & verification suite:
python3 bench/tests/test_bench.py
```

---

## 4. Synthetic Bench & Async Sync Validation Results

### Async Preamble Acquisition (`verify-sync`, random ±200 Hz CFO, zero UTC sync)

| Mode | Noise-Only $P_{fa}$ (Z=19.5) | $P_d$ @ −12 dB | $P_d$ @ −10 dB | $P_d$ @ −8 dB | $P_d$ @ −6 dB | CFO RMSE @ −6 dB | Timing RMSE @ −6 dB |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **Wide (2400 Bd)** | `0/50` (0.0%) | 16.7% | 63.3% | **100.0%** | **100.0%** | 0.50 Hz | 0.04 sym |
| **Narrow (400 Bd)** | `0/50` (0.0%) | **100.0%** | **100.0%** | **100.0%** | **100.0%** | **0.04 Hz** | **0.02 sym** |

### Hostile Tier 1 SSB Rig Loopback (`G4` 16-APSK R3/4, `bench_loopback_g4_moderate.png`)
- **Injected impairments:** Dual 6th-order IIR SSB filters (250–2750 Hz with ~2.5 ms band-edge group-delay ripple), Tier 1 Class AB Rapp PA (19.6 W avg, −43.2 dBc ACPR), ITU-R Moderate Watterson fading, **+115.0 Hz CFO**, **+55.0 ppm SRO**, 0.37 fractional sample offset, 240 ms random silence lead-in.
- **Measured blind RX:** Sync **$Z = 247.5$**, CFO **`+114.91 Hz`** (−0.09 Hz error), SRO **`+44.5 ppm`**, Post-EQ EVM **`−14.2 dB`**, **Header CRC-16 PASS (`NT7S`)**, **Payload CRC-32 PASS** (bit-exact).

---

## 5. First Real Hardware Bench RF Loopback (IC-7300 → Dummy Load → IC-705, 14.100 MHz `USB-D`)

On December 1, 2026, five bursts spanning **`G0` through `G7` (100 bps to 10,500 bps uncompressed)** were transmitted via CI-V (`bench/ic7300_tx.py`, 19200 baud, zero ALC at 5% RF power into a dummy load, 40% PipeWire TX drive) from an **Icom IC-7300** (`14.100 MHz USB-D`) and recorded off-air on an **Icom IC-705** built-in **8 kHz mono microSD WAV** recorder. All five gears were blindly acquired and decoded **100% bit-exact (`CRC-32 PASS`)**:

| Gear | Modulation & Rate | Net PHY Rate | Sync $Z$ | Measured CFO | Measured SRO | Est. SNR | Post-EQ EVM | OBW99 (RX) | Result |
| :---: | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **G0** | Narrow 400 Bd $\pi/2$-BPSK $R=1/3$ | 100 bps | `385.2` | `−12.40 Hz` | `−22.0 ppm` | `+21.1 dB` | **`−14.1 dB`** | 465 Hz | **CRC-32 PASS (61 B)** |
| **G2** | Wide 2400 Bd QPSK $R=1/2$ | 1,800 bps | `118.6` | `−12.57 Hz` | `−0.2 ppm` | `+18.8 dB` | **`−19.2 dB`** | 2,303 Hz | **CRC-32 PASS (270 B)** |
| **G4** | Wide 2400 Bd 16-APSK $R=3/4$ | 5,400 bps | `194.2` | `−12.68 Hz` | `+10.0 ppm` | `+24.3 dB` | **`−22.6 dB`** | 2,335 Hz | **CRC-32 PASS (465 B)** |
| **G6** | Wide 2400 Bd 64-APSK $R=5/6$ | **9,000 bps** | `214.9` | `−12.77 Hz` | `+4.6 ppm` | `+24.9 dB` | **`−21.8 dB`** | 2,335 Hz | **CRC-32 PASS (744 B)** |
| **G7** | Wide 2400 Bd **128-APSK $R=5/6$** | **10,500 bps** | `204.5` | `−11.18 Hz` | `+15.8 ppm` | `+26.3 dB` | **`−23.0 dB`** | 2,367 Hz | **CRC-32 PASS (1,050 B, 18/18 LDPC)** |

*(A 3-step TX drive sweep on `G7` at 40% / 55% / 65% PipeWire volume also mapped the IC-7300 Class AB linear knee: `40%` → `+26.3 dB` SNR / `−23.0 dB` EVM / `18/18` LDPC PASS; `55%` → `−21.6 dB` EVM / `8/18` LDPC; `65%` → `−20.8 dB` EVM / `0/18` LDPC as low-power Class AB AM/AM+AM/PM expansion and ALC grew.)*

### Real-Hardware DSP Lessons Learned & Baked Into `modem.py`
1. **Linear-phase DSP SSB filter pre-cursor taps:** Measuring the real IC-7300 → IC-705 CIR via the 256-symbol preamble revealed significant symmetric pre-cursor energy at `lag = -2` (−20 dB) and `lag = -1` (−6.1 dB). Expanding the blind UW CIR window to `l_pre=3, l_post=11` plus coherence-adaptive UW smoothing improved equalized EVM by **+10 to +14 dB**.
2. **Active-burst-window QRN blanking:** Running a global-median kurtosis blanker over a capture containing several seconds of quiet background before/after a short burst treats the burst itself as a high-kurtosis impulse and clips it. Restricting `apply_qrn_blanker()` to the acquired active burst window completely eliminated burst clipping while keeping full Middleton Class A protection.
3. **Blind UW-only 50/60 Hz mains PSU hum cancellation:** Spectral forensics on the real IC-7300 → IC-705 `G7` capture uncovered **`±120 Hz` (`−27.0 dBc`) and `±240 Hz` (`−36.0 dBc`) multiplicative full-wave rectifier hum** (`4.7°` peak PM + `1.1%` AM) that pushed outer-ring 128-APSK symbols across decision boundaries and capped raw SNR at `20.8 dB`. Because our 32-symbol ZC UWs span 13.3 ms (1.6 cycles of 120 Hz) every 53.3 ms, an F-test-gated (`F >= 8.0`, `coh >= 0.94`) blind UW-only harmonic estimator in `BenchModem._cancel_uw_mains_hum()` cancels 100/120 Hz PSU ripple with zero oracle knowledge, lifting `G7` from `0/18` to **`18/18` LDPC (`CRC-32 PASS`, 10,500 bps)** and improving `G4`/`G6` by `+1` to `+2 dB` EVM while never false-triggering on clean AWGN or fast Watterson fading.
