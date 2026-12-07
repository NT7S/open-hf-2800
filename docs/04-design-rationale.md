# `open-hf-2800` — Detailed Design Rationale & Engineering Trade-Offs

This document records the core architectural decisions behind `open-hf-2800`, the physical constraints driving each choice, the alternatives we evaluated and rejected (or deferred), and the exact trade-offs we accepted.

---

## 1. Framing the Real Optimization Problem

When FCC 23-93 (effective January 8, 2024) eliminated the legacy 300-baud HF symbol-rate limit under **47 CFR § 97.307(f)(3)** and replaced it with a **2.8 kHz maximum authorized bandwidth**, it did not change the Shannon channel capacity of a 2.8 kHz slice of HF spectrum. What it changed was the **legal waveform design space**.

For decades, US amateur high-speed HF data protocols (WINMOR, ARDOP, VARA HF) were forced into multi-carrier OFDM or multi-tone FSK architectures primarily to keep each individual carrier below 300 baud. With that artificial constraint gone, we can design directly for the true figure of merit on amateur HF:

> **Objective:** Maximize reliable net goodput (bps) per Watt of **rated transmitter PEP** (e.g., 100 W) while keeping the 26 dB bandwidth (§ 97.3(a)(8)) inside **2.8 kHz** (§ 97.307(f)(3)), splatter low enough not to interfere (§ 97.307(b)), and spurious emissions at least **43 dB** down (§ 97.307(d)); see [14](14-part97-spectrum-compliance.md) across real ionospheric channels — without requiring wall-clock synchronization or proprietary hardware.

Textbook AWGN Shannon capacity ($C = B \log_2(1 + \text{SNR})$) is a misleading north star on HF because four real-world bottlenecks dominate before you ever hit textbook AWGN limits:

1. **Transmitter PA Nonlinearity & PEP Ceiling:** Real 100 W Class AB amateur transceivers clip hard at 100 W PEP and generate ~−28 to −34 dBc IMD3 near compression. Any waveform with high Peak-to-Average Power Ratio (PAPR) must be backed off sharply to keep IMD3 shoulders inside 2.8 kHz, directly surrendering 3–5 dB of on-air average power.
2. **Doubly-Selective Ionospheric Fading (ITU-R F.1487 Watterson):** Multi-hop F2/E-layer reflections (0.5–5 ms delay spread) carve deep, sweeping notches across the 2.8 kHz passband while Doppler spread (0.1–5+ Hz) rotates channel phases mid-frame.
3. **Impulsive Atmospheric Noise (Middleton Class A QRN):** HF noise is not purely Gaussian. Lightning static crashes inject short, massive-amplitude impulses that both ring inside narrow SSB IF filters and poison standard Gaussian log-likelihood ratio (LLR) demappers.
4. **Half-Duplex T/R Turnaround & Legacy Audio Chains:** Standard SSB rigs switch T/R via mechanical relays + USB audio buffering (100–250 ms dead time per turnaround) and pass audio through analog/DSP SSB filters with non-flat group delay near band edges.

Every architectural choice below is a direct consequence of optimizing against those four realities simultaneously.

---

## 2. Primary Waveform Choice: Why `UW-SC-FDE` (and Why Not OFDM, CPM, or TD-DFE)

### Chosen Primary PHY: Unique-Word Single-Carrier Frequency-Domain Equalization (`UW-SC-FDE`)

`UW-SC-FDE` transmits a **single high-rate symbol stream** (up to 2,400 baud wide, 480 baud narrow) divided into short blocks (e.g., 96 data symbols) bounded by a deterministic **32-symbol Zadoff-Chu Unique Word (UW)**. At the receiver, each 128-symbol block is transformed into the frequency domain via a single radix-2 FFT, equalized with MMSE (or iterative Turbo-FDE), and returned to the time domain via IFFT.

**Why it wins on amateur HF:**
- **~2.2–3.0 dB (1.8×–2.0×) real TX power advantage over OFDM:** Because symbols are transmitted sequentially on one carrier rather than summed across 50+ independent subcarriers, the amplitude envelope stays dramatically smoother (~4.8–5.6 dB 99.9% PAPR vs. 8.1–8.5 dB for W-OFDM). In Phase 1 calibrated Rapp-PA simulations from the exact same 100 W PEP Class AB transceiver at the same −43 dBc adjacent-channel design target (stricter than the rule; see [14](14-part97-spectrum-compliance.md)), SC-FDE puts **~18–22 W average** on the air (and, in the model, **~35–44 W** with Tier 2 SDR DPD) where W-OFDM is backed off to **~11–12 W average** (**~18–19 W** with DPD).
- **OFDM-grade multipath immunity at $O(N \log N)$ complexity:** Multipath echoes up to the Unique Word duration (~13.3 ms at 2,400 baud — far exceeding ITU-R Disturbed HF's ~2–5 ms delay spread) are converted into clean circular convolution inside the FFT block and inverted in one step.
- **Four-in-one Unique Word efficiency:** Unlike classic Cyclic-Prefix SC-FDE (which copies unknown random data into the guard interval), a fixed Zadoff-Chu sequence has **constant amplitude** (0 dB PAPR, zero PA stress) and **ideal periodic autocorrelation** (CAZAC). Every ~53 ms, the UW simultaneously provides:
  1. Cyclic guard absorbing multipath ISI between blocks,
  2. Live Channel Impulse Response (CIR) / frequency response $H(f)$ estimation across the 2.8 kHz channel,
  3. Fine symbol timing, carrier frequency offset (CFO), and soundcard sample-rate-offset tracking,
  4. Known deterministic boundary symbols that anchor iterative Turbo-FDE without error propagation.
- **Frequency diversity built into every symbol:** In uncoded OFDM, a deep ionospheric fade notch obliterates whichever subcarriers sit inside the notch. In SC-FDE, every single time-domain symbol's energy is spread across the entire 2.8 kHz bandwidth, so a narrow fade notch only gently attenuates *all* symbols rather than erasing a burst of subcarriers.

**Trade-offs accepted:**
- **~25% UW overhead in baseline wide framing** (32 UW + 96 data = 128 symbols). On benign quiet channels with <1 ms delay spread, a shorter UW (e.g., 16–24 symbols, ~15–18% overhead) can be negotiated via ACM to reclaim ~8–10% throughput.
- **No per-subcarrier bit-loading:** Unlike OFDM, SC-FDE cannot assign 64-QAM to strong subcarriers and BPSK to faded subcarriers. On HF, however, fade notches move continuously (Doppler), making closed-loop per-tone bit-loading stale over half-duplex HF T/R turnarounds anyway.

---

### Deferred Phase 2 Specialist: `OTFS` (Orthogonal Time Frequency Space)

**Why we did not make OTFS the Phase 1 baseline:**
- **Higher PAPR (~5–7 dB):** Better than OFDM, worse than single-carrier APSK on nonlinear Class AB rigs.
- **Higher receiver complexity & frame latency:** Resolving Doppler bins cleanly requires longer 2D Delay-Doppler frames (~200–500 ms) and iterative message-passing / 2D LMMSE equalization.
- **Unnecessary on 80% of HF paths:** On quiet, moderate, and typical skywave paths ($f_d < 2\text{ Hz}$), UW-SC-FDE with ~53 ms blocks tracks channel evolution cleanly with far simpler math and better PA efficiency.

**Why we keep OTFS in the Phase 2 roadmap:**
- Under severe **disturbed NVIS, trans-polar, or auroral flutter** ($f_d = 3\text{–}10\text{ Hz}$ combined with 3–5 ms delay spread), the channel decorrelates *within* a single block. Time-frequency waveforms (both OFDM and short-block SC-FDE) hit a floor. In Delay-Doppler space, however, even a violently fluttering ionosphere collapses to 2–3 sparse, nearly stationary scatterers. OTFS turns severe Doppler from destructive inter-carrier interference into resolvable full-diversity gain.

---

### Waveform Alternatives Evaluated & Discarded

| Alternative | Strengths | Why Discarded as Primary PHY |
| :--- | :--- | :--- |
| **Windowed / CP-OFDM** (VARA HF, DRM, Wi-Fi style) | Simple 1-tap per-tone EQ; natural MIMO; historically legal under 300-baud cap | **Severe PAPR penalty (7–11 dB)** cuts clean average TX power by 3–5 dB on 100 W Class AB rigs; narrow tone spacing (~25–40 Hz) suffers **Inter-Carrier Interference (ICI)** under Doppler flutter; retained strictly as a benchmark in `sandbox/` and `sim/`. |
| **FBMC / UFMC** (Filter-Bank Multi-Carrier) | Cleaner spectral skirts than CP-OFDM without cyclic prefix | Still inherits high multi-carrier PAPR; intrinsic imaginary interference complicates pilot estimation under HF multipath and makes 2×2 MIMO messy. |
| **CPM / GMSK / Multi-h CPM** | **0 dB PAPR** (constant envelope; runs cleanly in nonlinear Class C/E PAs) | Hard spectral-efficiency ceiling (~1–2 bps/Hz → ~2–4 kbps max in 2.8 kHz); MLSE/Trellis equalization complexity explodes exponentially with HF multipath delay spread (10–15 symbol taps). |
| **Time-Domain DFE** (MIL-STD-188-110A/B/C serial tone) | Proven on HF, low PAPR, continuous tracking | Adaptive RLS/Kalman TD-DFE scales poorly ($O(L^2)$ to $O(L^3)$) with long multipath taps, suffers **decision-feedback error propagation** during deep fades, and produces harder-to-calibrate soft outputs than FFT-based Turbo-FDE. |
| **Spread Spectrum (DSSS / LoRa CSS)** as primary data PHY | Ultra-rugged below noise floor | Poor spectral efficiency at moderate/high SNR; very little spreading gain available inside a 2.8 kHz channel. We capture the acquisition advantage using a **chirp/ZC preamble** while using **500 Hz narrow BPSK + LDPC + IR-HARQ** for deep-noise data. |
| **Faster-than-Nyquist (FTN) Signaling** | +10–20% theoretical capacity inside fixed bandwidth | Deliberately injects severe ISI on top of ionospheric multipath and PA distortion — poor engineering return on complexity for real HF links. |

---

## 3. Pulse Shaping & Bandwidth Geometry

### Wide Mode: `2,200–2,400 baud` with Root-Raised-Cosine (`α = 0.15`)

- **Bandwidth budget:** $B = R_s (1 + \alpha)$. At $R_s = 2400\text{ sym/s}$ and $\alpha = 0.15$, the spectrum's outer edge is **$2760\text{ Hz}$** and the ideal signal's 26 dB bandwidth (§ 97.3(a)(8)) is 2,585–2,603 Hz, under the 2.8 kHz FCC limit. Transmitter distortion adds to this; the bench results and the per-station check are in [13](13-spectrum-results.md) and [14](14-part97-spectrum-compliance.md).
- **Tier 1 SSB practical rate (`2,100–2,200 baud`):** Many analog/crystal SSB filters roll off below ~250–300 Hz and above ~2700–2800 Hz with steep group-delay ripple at the edges. Allowing Tier 1 stations to negotiate a slightly narrower 2,100–2,200 baud (~2.42–2.53 kHz) wide profile keeps symbols clear of filter-edge phase distortion while Tier 2 direct-sampling SDRs use the full 2,400 baud (~2.76 kHz).
- **Why $\alpha = 0.15$ (instead of $\alpha = 0.05$ or $\alpha = 0.25$):**
  - *Too tight ($\alpha = 0.05$):* Buys ~8% more baud, but the sinc tails decay slowly, increasing inter-symbol overshoot (**+1–2 dB worse PAPR**), demanding very long FIR filters, and increasing timing-jitter sensitivity.
  - *Too loose ($\alpha = 0.25$):* Slightly gentler PAPR (~0.3–0.4 dB lower), but forces baud down to 2,200 max (~8% lost peak capacity on clean bands).
  - $\alpha = 0.15$ sits right at the knee of the PAPR-vs-bandwidth curve (validated extensively in DVB-S2 and STANAG 4539).

### Narrow / ACDS Mode: `~480 baud` (`α = 0.18`, `<500 Hz` OBW)

Rather than designing a separate weak-signal waveform, `open-hf-2800` scales the exact same UW-SC-FDE framing down to ~480 baud (<500 Hz occupied bandwidth). This single design decision solves two distinct problems:
1. **Regulatory:** Complies directly with **47 CFR § 97.221(c)(2)** for unattended/automatically controlled stations operating outside § 97.221(b) subbands.
2. **Physical (+7 dB SNR concentration):** When channel SNR (referenced to 2.5 kHz) drops below ~−4 dB, transmitting 2.76 kHz wide spreads finite TX Watts thinly across noise. Collapsing bandwidth 5× concentrates all transmitter power into 500 Hz — yielding an immediate **+7 dB in-band SNR boost** so `open-hf-2800` stays connected down to **−10 to −12 dB SNR** (2.5 kHz ref) with no protocol break.

---

## 4. Constellation Design: Why `π/2-BPSK` + Concentric `APSK` Over Square `QAM`

| Gear | Modulation | Why This Exact Constellation |
| :--- | :--- | :--- |
| G0–G1 | **$\pi/2$-BPSK** | Plain BPSK passes directly through $(0,0)$ on every 180° flip, causing 100% envelope dips and ~1.5 dB higher filtered PAPR. Rotating alternate symbols by $90^\circ$ keeps trajectories off the origin for near-constant envelope on weak-signal links. |
| G2–G3 | **QPSK / 8-PSK** | Pure constant-modulus rings (all symbols on unit circle); immune to PA AM/AM compression and AM/PM phase warp. |
| G4–G6+ | **16 / 32 / 64 / 128-APSK** | Concentric rings (DVB-S2 geometry) replace square QAM corners. |

**Why APSK beats Square QAM on HF:**
- **Lower PAPR & outer-corner stress:** Square 16-QAM and 64-QAM put four high-energy corner points far outside the average power circle. Those corners hit PA saturation first, warping in phase (AM/PM) and generating out-of-band IMD3 splatter. Concentric APSK rings keep peak radius significantly lower (**~0.6–1.2 dB lower PAPR** at identical bits/symbol) and pack slightly closer to a circular Gaussian distribution (~0.3–0.5 dB shaping gain).
- **Natural PA pre-distortion hook:** Because all outer symbols share one exact radius, even a simple Tier 1 transmitter (without full wideband DPD) can apply lightweight ring-ratio/phase pre-compensation if desired.

**Alternative discarded: Probabilistic Constellation Shaping (PCS):**
- Used in optical fiber and DVB-S2X to squeeze the final ~0.5–0.8 dB of shaping gap at high SNR. Discarded for Phase 1 because distribution matchers incur noticeable framing overhead on short HF ARQ bursts and add decoder complexity disproportionate to the gain on fading HF links.

---

## 5. Error Correction, Equalization & ARQ Stack

### Forward Error Correction: `QC-LDPC` (Data) + `CA-Polar` (Short Control)

- **Why Quasi-Cyclic LDPC (QC-LDPC) for data blocks:**
  - Approaches within ~0.5–0.8 dB of finite-blocklength capacity across code rates from R 1/3 up to R 5/6+.
  - Naturally supports **rate-compatible puncturing and parity extension** required for Type-II IR-HARQ.
  - Layered normalized min-sum decoding runs in microseconds on a Raspberry Pi or modest laptop CPU.
- **Why CRC-Aided Polar (CA-Polar) for short ACKs / CSI / Link-Control bursts:**
  - Below ~256 bits, LDPC parity matrices lose waterfall sharpness. CA-Polar delivers best-in-class BLER at short blocklengths, ensuring that return-channel ACKs and SNR/gear reports survive deeper fades than the data payload itself.
- **FEC alternatives discarded:**
  - *Convolutional + Viterbi / Reed-Solomon:* Leaves 1.5–3 dB of coding gain unused compared to modern graph codes.
  - *Turbo Convolutional Codes:* Competitive at medium rates, but exhibit higher error floors at high rates (R 4/5, R 5/6) and serial BCJR decoding is heavier than layered QC-LDPC.

### ARQ: `Type-II Incremental Redundancy HARQ (IR-HARQ)`

- **Why not classic Stop-and-Wait / Selective Repeat ARQ:** Throwing away a packet that failed CRC by 3 bit errors forces a full retransmission — causing abrupt throughput cliffs on fading HF channels.
- **Why not Chase Combining (Type-I HARQ):** Retransmitting the exact same coded bits and averaging soft samples only yields +3 dB SNR combining gain per repeat.
- **Why Type-II IR-HARQ wins:** Corrupted soft LLRs stay in the receiver buffer; the transmitter sends *fresh incremental parity bits* from the mother LDPC code. Each retry yields **both coding gain and time diversity across ionospheric fades**, creating a smooth, cliff-free throughput curve even when ACM lags behind a sudden fade.

### Receiver DSP: Pre-FFT QRN Blanking + Iterative `Turbo-FDE`

- **Why time-domain QRN blanking / Huber LLR clipping must happen *before* the FFT:**
  - A crucial mathematical trap of any FFT-based receiver (both OFDM and SC-FDE) is that **an impulse in time spreads across every single bin in frequency**. One unmitigated 50 µs lightning spike corrupts an entire 128-symbol block and feeds wildly overconfident bogus LLRs into LDPC.
  - Clipping/blanking impulses in the time domain *before* the equalizer (and capping extreme LLR magnitudes with a Huber/Cauchy metric) neutralizes QRN crashes for almost zero compute cost.
  - *Hardware nuance:* On Tier 1 SSB rigs, the narrow 2.7 kHz crystal/DSP IF filter rings for 1–3 ms when hit by a lightning spike, smearing it across several symbols before the soundcard ever sees it. On Tier 2 direct-sampling SDRs, wideband pre-filter blanking snips the raw 50 µs spike cleanly *before* channel filtering.
- **Why Iterative Turbo-FDE:**
  - Single-pass linear MMSE FDE leaves residual inter-symbol interference whenever a deep (−15 to −25 dB) fade notch sits inside the passband (inverting the notch too hard blows up noise; regularizing it leaves ISI).
  - Running 2–4 Turbo-FDE passes — feeding soft extrinsic symbol estimates from the LDPC decoder back into the frequency-domain equalizer to subtract reconstructed ISI — recovers **1.5–3.0 dB** on severe multipath channels.

---

## 6. Synchronization: Why Asynchronous Self-Sync Instead of Wall-Clock UTC Sync

Protocols like FT8, FT4, and WSPR rely on strict ±1 s UTC clock synchronization. We **explicitly rejected** wall-clock synchronization for `open-hf-2800`:

1. **Field & EmComm resilience:** HF data links must work off-grid with zero internet, zero NTP, and zero GPS lock.
2. **Interactive ARQ latency:** Waiting for 15-second or 2-minute wall-clock slots destroys interactive messaging, fast ACM gear shifts, and nimble IR-HARQ retries.
3. **Engineering reality:** Wall-clock sync is only needed when blindly detecting non-interactive signals at −20 to −28 dB SNR. Down to our −10 to −12 dB operating floor, a short **Zadoff-Chu / linear-chirp preamble** matched filter detects bursts asynchronously with low false-alarm rate, and the periodic Unique Words continuously lock symbol timing and sample-rate drift thereafter.

---

## 7. Hardware Strategy: Why a Two-Tier Interoperable Ladder

We considered two simpler single-target strategies and rejected both:

- **Rejected — "SDR-Only" Architecture:** Designing exclusively for direct-sampling I/Q SDRs with DPD and PIN QSK would yield maximum headline throughput, *but* would exclude the vast majority of amateur HF stations operating IC-7300, FT-710, FT-891, TS-590SG, or Elecraft rigs over USB audio. A ham protocol without broad hardware accessibility fails to build a network.
- **Rejected — "Lowest-Common-Denominator Soundcard-Only":** Freezing the architecture around 1990s analog SSB constraints would needlessly cap the protocol forever, throwing away DPD (−60 dBc IMD3), wideband pre-filter QRN blanking, <10 ms PIN QSK, and 2×2 dual-polarization MIMO.

**Chosen Strategy — Single Interoperable PHY, Negotiated Hardware Capabilities:**
- **Tier 1 (100 W SSB Rig via USB-DATA):** Adaptive 1–4 s bursts amortize 150 ms relay turnaround; FDE automatically equalizes analog SSB filter group-delay ripple; delivers **~50 bps to ~8–10 kbps uncompressed**.
- **Tier 2 (Direct-Sampling SDR):** Speaks the exact same baseline PHY to Tier 1 stations (in fact, Tier 2's DPD cleaner TX and dual-antenna diversity RX improve the link *for* the Tier 1 peer!), while Tier 2 ↔ Tier 2 automatically negotiates **64/128-APSK**, **<10 ms QSK**, and optional **2×2 dual-polarization (O-mode / X-mode) HF MIMO** inside the exact same 2.8 kHz bandwidth (**~15–22+ kbps uncompressed**).

---

## 8. Link Compression & Licensing Philosophy

- **Optional Open `zstd` Framing:** Real HF payloads (Winlink email, JSON telemetry, weather bulletins, HTML/text) typically compress 2×–4× cleanly. Rather than hiding compression inside a closed binary or claiming compressed speeds as "raw modem rate," `open-hf-2800` reports **uncompressed PHY goodput** cleanly and offers an optional, publicly documented **open `zstd` framing layer** with a published dictionary — 100% compliant with **§ 97.309(a)(4)** (publicly documented) and **§ 97.113(a)(4)** (zero encryption/obscurity).
- **Fully Open Specification & Reference Implementation:** Closed commercial HF modems (PACTOR-4 TNCs, VARA closed binaries) create single-vendor lock-in, prevent community regulatory audits, and block native porting to embedded ARM/SDR hardware. Publishing both the wire specification and reference DSP openly ensures long-term amateur ownership.

---

## 9. Summary Decision Matrix

| Layer / Topic | Chosen Design | Key Alternatives Rejected / Deferred | Decisive Factor |
| :--- | :--- | :--- | :--- |
| **Primary Waveform** | **UW-SC-FDE** | W-OFDM, CPM, TD-DFE, FBMC, FTN | 3–5 dB lower PAPR than OFDM on 100 W Class AB PAs + $O(N\log N)$ multipath EQ |
| **Disturbed Specialist** | **OTFS** (Phase 2) | Pure SC-FDE / OFDM on auroral paths | Resolves severe Doppler + multipath cleanly in Delay-Doppler space |
| **Guard / Pilots** | **Zadoff-Chu Unique Word** | Random CP, comb pilots | Constant amplitude (0 dB PAPR); simultaneous guard, CIR, CFO, & Turbo anchor |
| **Pulse Shaping** | **RRC ($\alpha = 0.15$)** | $\alpha = 0.05$ (high PAPR), $\alpha = 0.25$ (lower baud) | Sweet spot between 2.76 kHz fit (<2.8 kHz) and low baseband PAPR |
| **Deep Weak / ACDS** | **500 Hz Narrow BPSK** | Separate weak-signal mode; UTC-locked slots | Satisfies § 97.221(c)(2) *and* gives +7 dB SNR boost below −4 dB |
| **Constellations** | **$\pi/2$-BPSK + APSK** | Plain BPSK, Square QAM, PCS (deferred) | Eliminates zero-crossings & QAM corner clipping on nonlinear PAs |
| **Data / Control FEC** | **QC-LDPC** / **CA-Polar** | Viterbi+RS, Turbo codes | Near-Shannon gain, low error floor at R 5/6, clean IR-HARQ + strong short ACKs |
| **Retransmission** | **Type-II IR-HARQ** | Stop-and-Wait ARQ, Chase Combining | Incremental parity prevents fade cliffs and adds coding + time diversity |
| **Equalizer / QRN** | **Pre-FFT Blanker + Turbo-FDE** | Linear 1-tap EQ, unblanked Gaussian LLRs | Stops lightning spikes smearing across FFT bins; cancels deep notch ISI |
| **Synchronization** | **Async ZC/Chirp Preamble** | FT8/WSPR UTC wall-clock sync | Works off-grid (no GPS/NTP) with sub-second interactive ARQ turnaround |
| **Hardware Scope** | **Tier 1 SSB + Tier 2 SDR** | SDR-only; Soundcard-only | Universal adoption today + clean upgrade path to DPD, QSK, & 2×2 MIMO |
| **Compression** | **Optional open `zstd`** | Proprietary compression; mandatory compression | 2×–4× text boost while remaining transparent & § 97.309(a)(4) compliant |

---

## 10. L1 Wire Freeze v2 Specification (§ 97.309(a)(4) Public Determinism)

To guarantee bit-identical interoperability across Python/NumPy versions and independent C/Rust implementations under **47 CFR § 97.309(a)(4)** (and reliable narrowband performance under 1–3 Hz HF Watterson fading), L1 Wire v2 (`PROTOCOL_VERSION = 2`) freezes every wire-format primitive with **zero PRNG dependence** in [`sim/open_hf_sim/l1_tables.py`](../sim/open_hf_sim/l1_tables.py):

- **Static QC-LDPC & IR-HARQ Tables:** All 6 girth $\ge 6$ (`0` four-cycles, $Z=24, N=576$) base matrices $H_d$ ($R \in \{1/4, 1/3, 1/2, 2/3, 3/4, 5/6\}$) and all 10 Type-II IR-HARQ extension matrices ($H_{\text{ext1}}, H_{\text{ext2}}$, 288 bits each) are committed verbatim as static integer tuples.
- **Closed-Form Coprime Affine Interleaver:** For length $N$ and tag $t \in \{0=\text{header}, 1..4=\text{RV0..RV3}\}$, choose the smallest integer stride $S \ge \max(1, \lfloor N \cdot M_t / 1000 \rfloor)$ coprime to $N$ with $M = (383, 383, 293, 417, 239)$, offset $B = \lfloor 73 \cdot N \cdot t / 256 \rfloor$, and $\pi(i) = (S \cdot i + B) \bmod N$.
- **Closed-Form LFSR Padding Filler:** Degree-15 ITU-T O.150 / DVB-S2 Fibonacci LFSR ($x^{15} + x^{14} + 1$), initial state `0x4A80 ^ ((rv & 3) * 0x1357)`.
- **Thumbtack $\pi/2$-BPSK LFSR Preambles (256 symbols):** Replaces dual-chirp ZC preambles (which suffered single-half $\pm 22\text{ Hz}$ delay-Doppler ambiguity ridges when one half faded under 3 Hz NVIS) with degree-8 primitive m-sequences (`0x11D` / `0xA5` Wide; `0x171` / `0x5A` Narrow) plus automatic 4-segment non-coherent fallback in narrow mode.
- **Rugged 18-Byte $R=1/4$ Header (`BurstHeader`):** 144 info bits (`magic_ver=0x42`, `gear_flags`, 8 B callsign = 58-bit base-38 of up to 11 characters + 4-bit SSID + 2 spare bits, then `n_blocks`, 2 B `payload_len`, 2 B `seq_num`, 3 B CRC-24Q `0x1864CFB`; micro-beacons reuse the fields they don't need for their 48-bit beacon data, see `framing.py`) encoded into 576 coded bits ($R=1/4$, strictly stronger than `G0` $R=1/3$).
- **Narrow Mode Block Geometry & Adaptive TV-MMSE Equalizer:** 400 Bd narrow mode uses `n_data=24, n_uw=16` (`100 ms/block`, `hdr_blocks=24`, `l_pre=2, l_post=3`), paired with UW earliest-path re-centering and Catmull-Rom time-varying banded LMMSE + Wang-Poor Turbo-MMSE Soft-IC.
- **Golden Test Vectors:** Machine-verifiable bit- and symbol-level vectors are committed in [`bench/tests/golden_l1_v2_vectors.json`](../bench/tests/golden_l1_v2_vectors.json) and verified by [`bench/tests/test_wave3_l1_v2.py`](../bench/tests/test_wave3_l1_v2.py).
