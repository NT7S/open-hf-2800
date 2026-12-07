# open-hf-2800 Architecture & Engineering Plan

## 1. The Real HF Bottlenecks (Beyond Textbook AWGN)

In a usable passband of $B = 2400\text{ Hz}$, the AWGN Shannon bound ($C = B \log_2(1 + \text{SNR})$) predicts ~2.4 kbps at 0 dB, ~8.3 kbps at 10 dB, ~16.0 kbps at 20 dB, and ~23.9 kbps at 30 dB. Existing amateur/military benchmarks include PACTOR-4 (~5.5 kbps uncompressed in 2.4 kHz), VARA HF Tactical (~8.5 kbps uncompressed in 2.75 kHz), and MIL-STD-188-110B/C App C / STANAG 4539 (up to 9.6 kbps coded in 3 kHz).

Four practical constraints dominate real amateur HF links:

1. **PA Linearity & PAPR:** Typical 100 W PEP Class AB SSB rigs hit ~−30 dBc IMD3 near peak drive. In Phase 1 calibrated Rapp-PA simulations targeting a deliberately strict **−43 dBc ACPR** (a design target, stricter than Part 97 requires for adjacent-channel splatter; see [14](14-part97-spectrum-compliance.md)), multi-carrier OFDM (PAPR 8.1–8.5 dB) must back off to **~11–12 W average**, whereas low-PAPR single-carrier APSK (PAPR 4.8–5.6 dB) delivers **~18–22 W clean average power** from the same 100 W PEP Class AB rig (and **~35–44 W** with Tier 2 SDR Digital Pre-Distortion, model only, not yet measured) — a **+2.2 to +3.0 dB** (~1.8×–2.0×) real TX power advantage.
2. **Doubly-Selective Ionospheric Fading:** Under ITU-R F.1487 Watterson channels, multipath delay spreads (0.5–5 ms) carve deep moving notches across the 2.8 kHz channel, while Doppler spread (0.1–5+ Hz) causes rapid phase/amplitude variation.
3. **Impulsive Atmospheric Noise (QRN):** Real HF noise is Middleton Class A (lightning impulses + Gaussian background). Unmitigated spikes degrade standard Gaussian demappers by several dB.
4. **Half-Duplex T/R Turnaround:** Mechanical T/R relays, CAT PTT, and USB soundcard buffering add 100–250 ms per turnaround on stock rigs.

---

## 2. Candidate Waveform Comparison

| Architecture | PAPR | Multipath & Doppler | Practical Uncompressed Ceiling (2.7 kHz) | Role in `open-hf-2800` |
| :--- | :--- | :--- | :--- | :--- |
| **UW-SC-FDE (APSK)** | **Low (~3.5–5.5 dB)** | Strong multipath via FFT MMSE/Turbo-FDE; tracks Doppler via periodic Unique Words | **~10–13.5 kbps** (1×1) | **Primary baseline PHY** |
| **OTFS (Delay-Doppler)** | Medium (~5–7 dB) | **Best** under severe high-Doppler / NVIS / auroral flutter | **~8–12 kbps** (higher goodput on disturbed paths) | **Phase 2 disturbed-channel specialist** |
| **Windowed OFDM (QAM)** | High (~7–10 dB) | Simple 1-tap EQ; penalized by PA backoff & high-Doppler ICI | **~8–10 kbps** | Benchmark / comparison baseline |
| **2×2 Dual-Pol HF MIMO** | Inherits base PHY | Exploits ionospheric O-mode / X-mode polarization separation inside the same 2.8 kHz | **1.5×–1.9× base PHY (~15–22+ kbps)** | **Phase 2 Tier-2 SDR extension** |

---

## 3. Baseline Waveform Stack (`UW-SC-FDE + APSK + IR-HARQ`)

### Physical Layer (PHY)
- **Symbol Rate & Pulse Shaping:**
  - **Wide Mode:** 2,200–2,400 sym/s with Root-Raised-Cosine ($\alpha = 0.15$) → 26 dB bandwidth (§ 97.3(a)(8)) of 2,585–2,603 Hz at 2,400 sym/s for the ideal signal; transmitter distortion adds to this (bench results in [13](13-spectrum-results.md) and [14](14-part97-spectrum-compliance.md)).
  - **Narrow / ACDS Mode:** 400–480 sym/s ($\alpha = 0.18$) → about 440 Hz 26 dB bandwidth (measured) for § 97.221(c)(2) and deep below-noise fallback.
- **Block Framing (Unique Word):** Data blocks (e.g., 96 symbols) interleaved with a fixed 24–32 symbol **Zadoff-Chu Unique Word** (~10–13 ms). The UW simultaneously serves as cyclic prefix (absorbing worst-case HF multipath), live CIR channel estimator, and fine timing/CFO tracker.
- **Asynchronous Synchronization:** Zero UTC/GPS wall-clock sync required (unlike FT8/WSPR). Packet detection uses a self-synchronizing chirp/Zadoff-Chu preamble detectable down to ~−10 to −12 dB SNR.
- **Receiver DSP Enhancements:**
  - Time-domain **QRN impulse blanking / Huber LLR clipping** before equalization.
  - **Iterative Turbo-FDE** feeding soft LDPC decisions back into the frequency-domain equalizer across deep fade notches.

### Graceful Fallback Gearbox (ACM + IR-HARQ)

> **PHY Burst Rate vs. Sustained L2 Throughput:** The figures below are **in-burst PHY net coded bitrates** (excluding half-duplex T/R turnaround and ARQ SACK overs). Under **L2 Wire v2 (`0x32`)** multi-subframe burst aggregation (`FrameType.DATA_BURST`, 1–6 subframes per ~3.5–5.5 s over + 32-byte 1-codeword selective-bitmap `SACK`), sustained bulk file throughput reaches roughly **60–75% of the PHY burst rate** (e.g., ~6.5–7.5 kbps in `G7`, ~3.5–4.1 kbps in `G4`, with interactive `URGENT` chat preempting bulk bursts immediately as single `DATA` frames).

| Band Condition | Typical SNR (2.5 kHz) | Gear | Burst PHY Rate (1×1) |
| :--- | :--- | :--- | :--- |
| Loud & clean | +20 to +28 dB | `G6`/`G7` 64/128-APSK (R5/6) | ~9,000–10,500 bps |
| Good HF path | +10 to +18 dB | `G4`/`G5` 16/32-APSK (R3/4) | ~5,400–7,500 bps |
| Noisy / fading | +2 to +9 dB | `G2`/`G3` QPSK / 8-PSK (R1/2–R2/3) | ~1,800–3,600 bps |
| At noise floor | −4 to +1 dB | `G1` $\pi/2$-BPSK (R1/3) | ~600 bps |
| Buried in noise | −12 to −5 dB | `G0` 500 Hz Narrow BPSK (R1/3) | ~80 bps |

#### High-SNR 500 Hz Narrowband Sub-Ladder (`N1`–`N3`, ~440 Hz 26 dB bandwidth)
For crowded contest/POTA/SOTA bands, 30m narrowband etiquette, and unattended **§ 97.221(c)(2) ACDS** links, `open-hf-2800` extends the 400-baud (~440 Hz 26 dB bandwidth) Narrow mode with three high-SNR gears (`gear_idx` 8–10) that fit **4 non-overlapping 500 Hz slots** (`600 / 1150 / 1700 / 2250 Hz`) inside a single 2.8 kHz SSB passband. L1 Wire v2 uses **100 ms blocks (`n_data=24, n_uw=16`, 60% payload efficiency)** paired with time-varying cubic/linear banded MMSE equalization and thumbtack m-sequence preambles so narrow gears stay reliable even under 3 Hz NVIS fading:

| Gear | Modulation & Rate (400 Bd) | Approx. Min SNR (2.5 kHz ref) | Burst PHY Rate | 1-CW User Payload (`DGRAM`) |
| :---: | :--- | :---: | :---: | :---: |
| **`G0`** | $\pi/2$-BPSK $R=1/3$ | −10 dB | 80 bps | 0 B *(2 CW = 22 B)* |
| **`N1`** | QPSK $R=1/2$ | −2 dB | **240 bps** | **10 B** (~4.34 s burst) |
| **`N2`** | 8-PSK $R=2/3$ | +3 dB | **480 bps** | **22 B** (~3.94 s burst) |
| **`N3`** | 16-APSK $R=3/4$ | +8 dB | **720 bps** | **28 B** (~3.74 s burst) |

- **L1 Header-Only Micro-Beacons (`n_payload_blocks = 0`):** Setting `HDR_FLAG_BEACON` inside the 18-byte rugged `R=1/4` + CRC-24Q `BurstHeader` packs a **6-char Maidenhead grid** (25 b) + precision flag (1 b) + **TX power (0–63 dBm)** (6 b) + **8-bit station capability mask** (`QRP`, `POTA`, `SOTA`, `IGATE`, `BBS`, `WINLINK`, `WIDE`, `SPOTTER`) + **8-bit beacon sequence** directly into the header with zero payload blocks — **3.14 s** in 500 Hz Narrow (−10 to −12 dB SNR) or **0.45 s** in Wide mode.
- **Channel-Quality Telemetry:** Every decoded burst exports blind UW-measured **SNR**, **post-EQ EVM**, **RMS multipath delay spread ($\tau_{\text{rms}}$ in ms)**, and **Doppler temporal coherence** for propagation spotting.
- **FEC & ARQ (L1 v2 + L2 Wire v2 `0x32`):** Frozen static-table **QC-LDPC** (`sim/open_hf_sim/l1_tables.py`, zero RNG dependence) + 24-byte L2 v2 headers (22 bytes for `DGRAM`, which has no `session_id`) carrying **16-bit `session_id`**, **8-byte 11-character callsign + SSID** addresses, and explicit **`CONN_BUSY`** rejection + multi-subframe **`DATA_BURST`** aggregation (1..16 independently CRC-32-checked subframes + CRC-16 directory) + compact **32-byte** 1-codeword binary **SACK** bursts (16-bit selective ACK bitmap + `FLAG_NARROW` for closed-loop `G0 → N1 → N2 → N3` ACDS ACM) with **Type-II Incremental Redundancy HARQ** (`RV0`..`RV3`, including connectionless Chase `RV3` repeats on `DGRAM`s).
- **8-Bit Clean UTF-8 & Compression:** All payloads are 8-bit clean (full Unicode/emoji UTF-8 support), with optional open `zstd`/`zlib` stream compression.

---

## 4. Hardware Tiers (Interoperable Capability Ladder)

### Tier 1 — Standard 100 W Amateur SSB Transceiver (`USB-DATA` Audio)
- Runs on a PC / Raspberry Pi / ARM DSP board via standard USB audio interface (~300–2700 Hz baseband).
- Zero-ALC drive (**~18–22 W avg** at the −43 dBc ACPR design target in the Phase 1 Rapp-PA simulation; on the bench an IC-7300 stayed inside 2.8 kHz up to 100 W, see [13](13-spectrum-results.md)), AGC-Slow, multi-second adaptive bursts to amortize 100–250 ms mechanical relay T/R turnaround.
- RX FDE automatically compensates analog/DSP SSB filter group delay.
- **Expected Tier 1 ↔ Tier 1 PHY burst ceiling:** ~80 bps up to **~9–10.5 kbps PHY burst rate** (sustained ARQ throughput depends on burst aggregation & T/R turnaround).

### Tier 2 — Purpose-Tuned Direct-Sampling SDR Transceiver
Fully interoperable with Tier 1, while unlocking six hardware gains:
1. **Direct Complex I/Q Linear-Phase Filtering:** Full ~2.75 kHz usable passband with zero group-delay ripple and >60 dB stopband skirts.
2. **Digital Pre-Distortion (DPD / PureSignal):** −55 to −65 dBc IMD3, enabling clean 64/128-APSK near full rated PEP (**12–15 kbps uncompressed** 1×1).
3. **Wideband Pre-Filter QRN Blanking:** Blanks 50 µs lightning impulses *before* the narrow 2.7 kHz filter can ring and smear them across symbols.
4. **PIN-Diode QSK (<10 ms T/R):** Enables snappy interactive ARQ and tighter channel tracking.
5. **Low-Jitter Master Clock (OCXO/GPSDO):** Minimizes close-in phase noise for dense constellations.
6. **1×2 Diversity RX & 2×2 Dual-Pol MIMO:** Dual coherent RX improves even Tier 1 transmitters via Maximal Ratio Combining + RFI nulling; Tier 2 ↔ Tier 2 2×2 MIMO pushes clean skywave throughput toward **15–22+ kbps uncompressed** inside 2.8 kHz.

---

## 5. Phased Implementation & Validation Roadmap

1. **Phase 0 — Interactive Exploration (Done):** Browser baseband DSP sandbox ([`sandbox/hf_modulation_sandbox.html`](../sandbox/hf_modulation_sandbox.html)).
2. **Phase 1 — Quantitative Python/NumPy Simulation (`sim/`):** Head-to-head BER/FER/goodput sweeps of UW-SC-FDE vs. W-OFDM vs. OTFS over ITU-R F.1487 Watterson + Middleton Class A QRN + Rapp PA models (evaluating throughput vs. fixed PEP at −43 dBc ACPR).
3. **Phase 2 — Bench RF Loopback:** Run simulated audio/IQ through a real amateur HF transceiver + dummy load + attenuator into a test receiver/SDR; verify the 26 dB bandwidth < 2.8 kHz, real IMD3 skirts, SSB filter group delay, and T/R latency.
4. **Phase 3 — Live On-Air Prototype:** Add real QC-LDPC + IR-HARQ + ACM + § 97.119 ID framing; benchmark NVIS (80m/40m) and skywave (20m/15m/10m) goodput on air.
5. **Phase 4 — Compiled Native Core, GUI/TUI Clients & Gateway Services:** Once Phase 3 confirms the baseline code on air, port the PHY/L2 core to a compiled native SIMD binary and ship full-featured, snappy cross-platform GUI/TUI operator clients, headless gateway services, and single-binary releases.
6. **Phase 5 — Open Spec Publication, IP/DTN & Frontier Modes:** Publish full RFC + reference decoder, add Profile 2 (`ohf-ipd`) and Profile 3 (Cleartext DTN), and bring OTFS high-Doppler mode and 2×2 dual-pol MIMO onto coherent SDR hardware.
