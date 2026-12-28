# OHFD Standalone Skimmer & Closed-Loop ACK Gateway Transceiver (`ESP32-S3` + `Si5351A` + Tayloe QSD + 5 W Class-E)

> **Handoff Specification for Dedicated Hardware & Firmware Design Session**
> - **Owner:** Jason Milldrum (`NT7S` / Etherkit)
> - **Status:** Architecture Locked (v1 = Constant-Envelope Class-E; v2 Linear QSE on back burner)
> - **License Goal:** Open-Source Hardware & Firmware (**MIT** firmware / **CERN-OHL-P v2** hardware)
> - **Companion Specs in this Repo:**
>   - Air Interface & Conformance Vectors: [`spec/OHF-002-ohfd-deep-snr.md`](../spec/OHF-002-ohfd-deep-snr.md), [`spec/tables/ohfd_tables.json`](../spec/tables/ohfd_tables.json), [`spec/vectors/ohfd_vectors.json`](../spec/vectors/ohfd_vectors.json)
>   - Reference C99 TX Encoder (zero-float, zero-malloc): [`native/crates/ohf-phy/c_ref/ohf_deep_encode.h`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.h), [`ohf_deep_encode.c`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.c)
>   - Reference Rust RX Decoder: [`native/crates/ohf-phy/src/deep_snr.rs`](../native/crates/ohf-phy/src/deep_snr.rs)
>   - OHFD Roadmap & Pre-v1.0 Schema Plan: [`docs/23-ohfd-promotion-roadmap.md`](23-ohfd-promotion-roadmap.md)

---

## 1. Mission & Product Vision

Build a **compact, low-cost (`~$40–$55` BOM), 100% open-source HF transceiver** purpose-built to run 24/7 as a **volunteer OHFD Skimmer + Opt-In Closed-Loop HF ACK Gateway** (and Etherkit kit / *Applied Etherics* hardware project).

### Why This Exists
- **Receive-only skimmers** (KiwiSDR, `ka9q-radio` / RX888, IonoSpotter) give wide-area reception for `OHFD30 / OHFD60 / OHFD120` (`−21.8` to `−28.2 dB` SNR, 120 info bits, zero GPS/NTP clock sync).
- To **close the loop for off-grid POTA/SOTA activators, backcountry check-ins, and EmComm SitReps** (who have zero cell service), a small continent-wide tier of opt-in TX-capable **ACK Gateways** replies with a single `27.52 s`, `50 Hz`-wide **`OHFD30` `Schema 7.0` ACK** (`SPOT_OK` / `SPOT_REJECTED` / `CHECKIN_OK` / `EMCOMM_ACK`) as soon as `ohfd.org` confirms delivery to `pota.app` / SOTAwatch / webhooks.
- While a **Hermes-Lite 2** is the ideal multi-band power-user node, this dedicated **`ESP32-S3` + `Si5351A` + Tayloe QSD + 5 W Class-E** rig gives builders a cheap, cool-running, zero-PC, Wi-Fi-connected gateway appliance that can be prototyped on a breadboard today and produced in volume via **JLCPCB PCBA**.
- Because `OHFD` is 100% constant-envelope continuous-phase 8-FSK, **Architecture A (Class-E TX)** eliminates TX DACs, TX I/Q mixers, carrier/image nulling, and linear PA heatsinks — and naturally supports **WSPR, FT8, FT4, JS8, JTTY, and CW** too.

---

## 2. Target Hardware Platform & Bench Parts Already Ordered

### 2.1 Production MCU Module (JLCPCB PCBA)
- **Module:** **`ESP32-S3-WROOM-1-N16R8`** (JLCPCB/LCSC **`C2913202`**, `~26,459` in stock at `~$5.44` as of 2026-12-28)
- **Specs:** Dual-core Xtensa LX7 @ **240 MHz** with FPU + vector DSP/SIMD instructions, **16 MB Flash**, **8 MB Octal (OPI) PSRAM**, 2.4 GHz Wi-Fi 4 + BLE 5, native USB-C, I2S, I2C, built-in **FCC-certified metal RF shield**.
- **Why chosen over Pimoroni Pico Plus 2 W / RP2350:** Pimoroni Pico Plus 2 W (`PIM726`) is UK single-source (`0` stock at DigiKey, `~$22` bulk) and JLCPCB does not stock Raspberry Pi's `RM2` Wi-Fi module (`SC1169`). `ESP32-S3-WROOM-1-N16R8` is single-stop JLCPCB PCBA at ~1/4 the cost with 240 MHz dual-core DSP headroom + 8 MB PSRAM.

### 2.2 Breadboard Prototype Parts Already On Order (Amazon, arriving ~Dec 2026)
- **`ESP32-S3-DevKitC-1-N16R8`** (dual USB-C: UART bridge + native USB; exact same `ESP32-S3-WROOM-1-N16R8` module)
- **Dual side-by-side breadboards** (to accommodate the wide `DevKitC-1` footprint cleanly)
- **`PCM1808` 24-bit Stereo I2S ADC breakout boards** (`99 dB` SNR, up to `96 kHz`, single-ended 3 Vpp-ish stereo I/Q inputs, 3-wire I2S + `SCKI` master clock)
- **On-hand bench parts:** Etherkit **`Si5351A`** breakout boards (`0x60`), toroids (Jason buys from `kitsandparts.com`), `BS170`s, `74LVC`/`74ACT` logic, dummy loads, oscilloscope, spectrum analyzer / RTSA / TinySA.

> **CRITICAL ESP32-S3-N16R8 Silicon Gotchas (Do Not Violate!):**
> 1. **Octal PSRAM pins `GPIO33`–`GPIO37` are RESERVED** internally by the 8 MB OPI PSRAM on the `N16R8` module. **Never route any peripheral to `GPIO33`–`GPIO37`.**
> 2. **Boot strapping pins:** Avoid pulling `GPIO0`, `GPIO3`, `GPIO45`, `GPIO46` to conflicting levels at reset.
> 3. **Build config:** In Arduino IDE / ESP-IDF, Flash = **`16MB`**, PSRAM = **`OPI PSRAM`** (`QPI` will crash-loop at boot on `R8`!).

---

## 3. RF & Analog Hardware Architecture (v1 — Architecture A: Constant-Envelope 5 W)

```text
                                 ┌──────────────────────────────────────────┐
                                 │        ESP32-S3-WROOM-1-N16R8            │
                                 │  Wi-Fi/BT (HTTPS -> ohfd.org, Web UI)    │
                                 │  USB-C (Console / UAC2 / Firmware)       │
                                 └──┬──────┬──────┬──────────┬───────────┬──┘
                                    │I2S   │I2C   │PTT / T-R │Band Sel   │ADC (VIN/SWR)
                                    ▼      ▼      │          │           │
┌────────┐  ┌──────────┐  ┌─────┐ ┌───────┐│  ┌───▼──────────▼───┐       │
│ 50 Ω   │  │ Switched │  │ T/R │ │PCM1808││  │ Si5351A + 25 MHz │       │
│ BNC /  ├──┤ LPF Bank ├──┤ Sw  ├─┤24-bit ││  │ TCXO (<=2.5 ppm) │       │
│ SMA    │  │(40/30/20)│  │     │ │I2S ADC││  │                  │       │
└────────┘  └────┬─────┘  └──┬──┘ └───▲───┘│  │ CLK0/1: 0°/90° LO├──┐    │
                 │           │        │I/Q │  │ CLK2: 8-FSK TX   ├─┐│    │
                 │           │   ┌────┴────┴┐ └──────────────────┘ ││    │
                 │           │   │LM4562 /  │                      ││    │
                 │           └──►│INA163 +  │◄── Quadrature LO ────┼┘    │
                 │       RX      │FST3253   │                      │     │
                 │               │Tayloe QSD│                      │     │
                 │               └──────────┘                      │     │
                 │                                                 ▼     │
                 │               ┌────────────────────────────────────┐  │
                 └───────────────┤ 5 W Class-E PA (74ACT08 -> 3×BS170 │◄─┘
                          TX     │ or RD16HHF1 @ 12V) + Envelope Ramp │
                                 └────────────────────────────────────┘
```

### 3.1 Frequency Coverage & OHFD Calling Channels
- **Primary Target Bands (v1):**
  - **40m:** USB dial `7.0440 MHz` (OHFD center `7.0466 MHz`)
  - **30m:** USB dial `10.1450 MHz` (OHFD center `10.1476 MHz`)
  - **20m:** USB dial `14.0850 MHz` (OHFD center `14.0876 MHz`)
- **Single-band modular option for breadboard / v1a:** Start on **20m** (or **40m**) with one fixed 5-pole/7-pole LPF, then add a **3-band switched LPF bank** (40m / 30m / 20m using BS170/PIN-diode switching or small latching relays) for multi-band hopping / on-demand ACK replies.
- **OHFD Audio Sub-Band:** `2500–2700 Hz` (center `2600 Hz` above USB dial).
  - `OHFD30`: `T_sym = 160 ms`, `df = 6.2500 Hz`, `BW = 50.0 Hz`, `27.52 s` (primary ACK & self-spot tier)
  - `OHFD60`: `T_sym = 320 ms`, `df = 3.1250 Hz`, `BW = 25.0 Hz`, `55.04 s`
  - `OHFD120`: `T_sym = 640 ms`, `df = 1.5625 Hz`, `BW = 12.5 Hz`, `110.08 s`

### 3.2 Clock Generation (`Si5351A` + TCXO)
- **Reference:** `25 MHz` TCXO (`±0.5` to `±2.5 ppm`, `3.3 V` clipped sine or CMOS) — keeps `OHFD120` drift well under `±0.5 Hz/min` even with enclosure warming.
- **RX Quadrature LO (`CLK0` & `CLK1`):**
  - Use the Si5351A **direct `90°` quadrature trick** (even integer Multisynth divider `d`, `CLK0` phase `0`, `CLK1` phase `PHOFF = d`, PLL reset on band change) to drive the `FST3253` directly at `1× f_LO` across `80m–10m` (`~3.2–30 MHz`) with zero divide-by-4 Johnson counter required.
  - Tune `f_LO` slightly offset from the OHFD sub-band (e.g., `f_LO = f_dial` or `f_LO = f_dial - 3 kHz`, placing the `2500–2700 Hz` OHFD sub-band cleanly at `2.6 kHz` or `5.6 kHz` away from 1/f noise and DC offset!).
  - **During TX:** power down / mute `CLK0` and `CLK1` to prevent spurious mixing.
- **TX Direct FSK (`CLK2`):**
  - Driven directly from `ohf_deep_encode.c` (`172` channel tones in `0..7`, `0.01 Hz` integer frequency stepping via fractional PLL, continuous phase across symbol boundaries!).
  - **During RX:** `CLK2` MUST be powered down and held idle-LOW (output disable state = LOW) so zero `CLK2` leakage enters the Tayloe RX front-end.

### 3.3 Receive Chain (Tayloe QSD → Op-Amp → `PCM1808`)
- **T/R Switch:** Solid-state BS170 shunt/series switch (QDX/QMX topology) or compact low-capacitance signal relay (`G6K-2F-Y`) providing **≥ 40 dB** RX isolation during 5 W TX (`~22 Vpk` RF on `50 Ω`).
- **Front-End Matching:** Broadband `1:1` (or `1:2` impedance step-up) trifilar/bifilar transformer on `FT37-43` or `BN43-2402` feeding a **`FST3253` / `CBT3253`** dual 4:1 analog multiplexer (Tayloe QSD).
  - Sampling capacitors: `10 nF`–`47 nF` **C0G/NP0** (sets baseband RF bandwidth to ~12–24 kHz cleanly around the LO).
- **Baseband Preamp (I & Q channels):**
  - Differential-to-single-ended low-noise op-amp stage (`LM4562`, `OPA2134`, `NE5532`, or `INA163`), biased cleanly at `VREF = V_analog / 2` with low-noise bypass, ~`26–34 dB` voltage gain, and simple 1st/2nd-order anti-aliasing RC LPF (`f_c ≈ 10–18 kHz`).
  - AC-couple into **`PCM1808`** (`AINL` = I, `AINR` = Q; `PCM1808` internally biases `VIN` to `VREF ≈ 2.5 V` on its `5 V` analog rail; full-scale input ≈ `3.0 Vpp`, `0.6 × VCC`).
  - Add clamping protection (`BAT54S` Schottky diodes to `5 V` / GND or series limiting resistors) so nearby strong signals never latch `PCM1808`.
- **`PCM1808` I2S Clocking:**
  - `PCM1808` requires a synchronous **`SCKI` master clock** (`256×`, `384×`, or `512× fs`, e.g., `12.288 MHz` for `48 kHz` or `6.144 MHz` for `24 kHz`).
  - The **`ESP32-S3` I2S peripheral generates `MCLK` (`SCKI`) directly on a GPIO** — zero external audio crystal required!
  - Set `MD0=0, MD1=0` (slave mode), `FMT=0` (standard 24-bit I2S).
- **Target RX Metrics:**
  - MDS ≤ `−125 dBm` (aim for `−130 dBm` in `500 Hz` BW)
  - Image rejection ≥ `45–55 dB` after software I/Q gain/phase calibration
  - Zero Wi-Fi-induced spurs inside `2400–2800 Hz` OHFD passband

### 3.4 Transmit Chain (5 W Class-E PA + LPF)
- **Target Output:** **`3–5 W` (`+35` to `+37 dBm`)** into `50 Ω` from a **`12 V` DC** supply (adjustable/deratable in firmware or drain supply).
- **Topology:**
  - `CLK2` (`3.3 V` square wave) → **`74ACT08`** (or `74LVC1G17` / `TC4420`) gate driver → **3× parallel `BS170`** (proven QDX/QMX topology, cheap, JLCPCB-friendly) **OR** single **`RD16HHF1` / `IRFZ24N`** in Class-E.
  - Expected efficiency: **`80–90%`** → at `5 W` RF out, total PA dissipation is only **`~0.6–1.2 W`**, easily handled by PCB copper pour + small heatsink even during a `27.52 s` (or `110 s`) continuous-envelope burst.
- **Key-Click Shaping:** Smooth `~5–10 ms` drain-supply ramp (P-channel MOSFET soft-start on PA `VDD` controlled by MCU `TX_EN`) at burst start/end so switching transients stay clean while FSK phase remains continuous.
- **Harmonic Filtering (47 CFR § 97.307(d)):**
  - 5-pole or 7-pole Chebyshev LPF per band (`kitsandparts.com` T37-6 / T50-6 / T50-2 powdered-iron toroids + `100 V+` C0G/NP0 capacitors) achieving **≥ 43 dB** (target **≥ 50 dB**) harmonic suppression across all TX bands.
- **Protection & Watchdogs:**
  - Independent **hardware RC/monostable or MCU hardware watchdog TOT** (`35 s` default for `OHFD30` ACK duty, hard cap `120 s`) so a hung MCU can **never** leave the PA keyed.
  - Optional simple resistive/tandem-match SWR detector or PA drain-current shunt sense into an ESP32-S3 ADC pin for open/short antenna fault protection.

### 3.5 Power Architecture & Wi-Fi RF Isolation (Critical!)
- **Input Power:** `12 V` DC barrel jack / Powerpole (or USB-C PD `12 V` trigger) feeding the PA directly, plus a clean buck converter to `5.0 V` (switching frequency > `500 kHz`–`2 MHz`, well away from baseband audio, LC-filtered).
- **Separate Analog Rail:** Dedicated ultra-low-noise linear LDO (`5.0 V → 3.3 V`, e.g., `LP5907` / `TPS7A20` / `MIC5219` + ferrite bead & LC pi filter) powering **ONLY** `Si5351A`, `FST3253`, and op-amp bias — **never shared** with the `ESP32-S3`'s `3.3 V` Wi-Fi rail (`~355 mA` peak TX bursts).
- **PCB Layout Rules:**
  - Keep `ESP32-S3-WROOM-1` antenna overhanging the **opposite edge** of the PCB from the BNC/SMA RF connector and Tayloe QSD.
  - Continuous Layer-2 ground plane (4-layer JLCPCB PCB is cheap and dramatically reduces noise floor & Wi-Fi coupling).
  - Add `100 pF` C0G RF-bypass shunt caps + small ferrite beads on the Tayloe op-amp inputs to prevent 2.4 GHz Wi-Fi envelope rectification in the audio preamp.
  - Note: Jason prefers **blue solder mask** for Etherkit PCBs and 3D renders.

---

## 4. Suggested ESP32-S3-N16R8 Pin Allocation (Breadboard & PCB)

*(Avoids `GPIO33–37` OPI PSRAM and boot-strapping traps `GPIO0/3/45/46`)*

| Function | Suggested GPIOs | Notes |
| :--- | :--- | :--- |
| **I2S `PCM1808` RX** | `MCLK=GPIO4`, `BCK=GPIO5`, `LRCK=GPIO6`, `DOUT=GPIO7` | Standard 24-bit I2S slave mode, `48 kHz` or `24 kHz` stereo I/Q |
| **I2C (`Si5351A` + opt. BME280/OLED)** | `SDA=GPIO8`, `SCL=GPIO9` | `400 kHz` Fast Mode; `4.7 kΩ` pull-ups to `3.3 V` |
| **TX Control & T/R Switch** | `TX_EN=GPIO10`, `TR_SW=GPIO11` | Active-HIGH `TX_EN` with `10 kΩ` pull-down so reset = RX/OFF! |
| **Band-Select (LPF Bank)** | `BAND0=GPIO12`, `BAND1=GPIO13`, `BAND2=GPIO14` | 3-band select (`40m / 30m / 20m`), pull-down safe default |
| **Analog Telemetry (ADC1)** | `VIN_MON=GPIO1`, `PA_CUR/SWR=GPIO2` | ADC1 works alongside Wi-Fi (never use ADC2 with Wi-Fi!) |
| **Status LEDs / User Button** | `LED_RX=GPIO15`, `LED_TX=GPIO16`, `BTN=GPIO17` | Visual RX/Wi-Fi/TX-Inhibit state |
| **Native USB-C** | `GPIO19 (D−)`, `GPIO20 (D+)` | Reserved for USB-CDC / UAC2 |

*(Note: Verify `ADC1` vs `ADC2` — on ESP32-S3, `GPIO1–GPIO10` are `ADC1`, which operates cleanly while Wi-Fi is active; `ADC2` conflicts with Wi-Fi.)*

---

## 5. Two-Stage Firmware Roadmap

### Stage 1 — Breadboard Bring-Up & Wireless/USB SDR Bridge *(First Milestone)*
Get the RF hardware verified against the existing battle-tested Rust `ohfd-decode` / `ohf-modemd` before porting DSP:
1. **Core 0 — I2S DMA + I/Q USB Demod:** Read `48 kHz` (or `24 kHz`) stereo I/Q from `PCM1808`, apply software I/Q gain/phase balance + Hilbert/Weaver USB demod, decimate to `12 kHz` `s16le` mono audio.
2. **Audio Output (Wi-Fi UDP &/or USB-C UAC2):** Stream `12 kHz` `s16le` UDP packets straight to `ohfd-decode --udp <ip>:<port> --rate 12000 --format s16le --dial <freq>` on `random` or a Pi.
3. **Si5351A TX Engine:** Drop in [`native/crates/ohf-phy/c_ref/ohf_deep_encode.c`](../native/crates/ohf-phy/c_ref/ohf_deep_encode.c) verbatim; expose a tiny serial + Wi-Fi HTTP/TCP control API (`SET_BAND`, `SET_FREQ`, `TX_OHFD`, `TX_CW_TEST`, `GET_STATUS`, `TX_HOLD`).
4. **Hardware Verification Gate:** Prove real-world `OHFD30/60/120` reception off an antenna via `ohfd-decode`, verify `−125+ dBm` MDS, `≥ 45 dB` image rejection, zero Wi-Fi noise degradation, `5 W` Class-E efficiency, and `≥ 43 dB` LPF harmonic suppression.

### Stage 2 — 100% Standalone Zero-PC OHFD Skimmer + Opt-In ACK Gateway
Eliminate the external PC/Pi completely using the ESP32-S3's dual 240 MHz cores + 8 MB OPI PSRAM:
1. **Core 0 (Real-Time RF + Network):**
   - `PCM1808` I2S DMA → I/Q USB demod → `800 Hz` complex baseband decimator → ring buffer in **8 MB OPI PSRAM** (`130 s × 800 Hz × 8 B = 832 KB`, or `416 KB` in `i16` — <10% of PSRAM!).
   - Wi-Fi HTTPS client posting heartbeats (`POST https://ohfd.org/api/v1/heartbeat`) and spots (`POST https://ohfd.org/api/v1/spot`) directly to `ohfd.org`.
   - Lightweight captive-portal / local Web UI (`http://ohfd-gw.local`) for Wi-Fi credentials, callsign, 6-char grid, band schedule, TX allowlist, opt-in ACK gateway toggle, `OHF_DIRECTORY_TOKEN`, and live noise-floor/decode log.
2. **Core 1 (On-Chip `OHFD30 / OHFD60 / OHFD120` Decoder):**
   - Port `ohf-phy`'s `decode_ohfd_baseband()` (`Costas` sync search + `Z=8 QC-LDPC(432, 144)` Belief Propagation + `OSD-1/2` + Hann-windowed `estimate_snr_2500_db()`) in C++/ESP-IDF or `no_std` Rust.
   - Validate bit-for-bit against [`spec/vectors/ohfd_vectors.json`](../spec/vectors/ohfd_vectors.json) and recorded `ohfd-decode` WAV fixtures.
3. **Opt-In Closed-Loop HF ACK Gateway Engine:**
   - Polls (or subscribes via SSE/WebSocket to) `ohfd.org` for single-winner ACK leases on operator-whitelisted TX bands.
   - Before every ACK transmission:
     1. Confirm `ack_gateway_enabled == true` (default **`false`**), `tx_hold == false`, band is in `allowed_tx_bands`, and per-callsign + global rate limits (`≤ 1 ACK/min`, `≤ 10/hr`) pass.
     2. Run a short **channel BUSY check** (energy/spectral-flatness check across the `2500–2700 Hz` OHFD window) and randomize `tone0` inside `[2520, 2630] Hz` to avoid collisions.
     3. Transmit one `27.52 s` **`OHFD30` `Schema 7.0` ACK** (`50 Hz` BW, gateway callsign in header, echoing activator's `seq 0..7`, carrying unhashed 6-char target callsign + `SPOT_OK` / `SPOT_REJECTED` / `CHECKIN_OK` / `EMCOMM_ACK`).
     4. Return immediately to RX and log the ACK locally + report completion to `ohfd.org`.

---

## 6. Regulatory & Safety Invariants (Non-Negotiable)

- **Explicit Opt-In Consent:** ACK TX mode MUST ship **disabled by default**, completely separate from passive skimmer reporting, requiring explicit operator opt-in + band allowlist + authenticated `OHF_DIRECTORY_TOKEN`.
- **US FCC Part 97 Compliance:**
  - **47 CFR § 97.307(d):** Spurious/harmonic emissions `≥ 43 dB` below fundamental on all TX bands.
  - **47 CFR § 97.119:** Gateway's own callsign transmitted in every `OHFD` frame header.
  - **47 CFR § 97.221(b)/(c):** 80m (`3.585`) & 30m (`10.145`) fall inside § 97.221(b); 40m (`7.044`), 20m (`14.085`), 15m (`21.085`), and 10m (`28.105`) are authorized under **§ 97.221(c)** (`≤ 500 Hz` RTTY/data emission strictly in response to interrogation by a locally or remotely controlled station; `OHFD30` is `50 Hz`).
- **Fail-Safe Hardware Defaults:** Pull-downs on `TX_EN` and `TR_SW` ensure boot/reset/crash defaults to RX with PA unpowered; hardware + firmware TOT watchdog prevents stuck-key conditions.
- **No Secrets in Firmware Repo:** Wi-Fi passwords and `OHF_DIRECTORY_TOKEN` stored strictly in ESP32 NVS (configured at runtime via Web UI / serial), never compiled into tracked source.

---

## 7. Bench Bring-Up & Verification Plan (Close the Loop!)

Execute in strict incremental stages before designing the PCB:
1. **MCU & I2S Bring-Up:** Flash `ESP32-S3-DevKitC-1-N16R8` (`16MB` + **`OPI PSRAM`**), verify 8 MB PSRAM allocation, generate `SCKI`/`BCK`/`LRCK` to `PCM1808`, inject a known `1 kHz` sine wave into `AINL`/`AINR`, and verify clean 24-bit FFT noise floor (`>90 dB` dynamic range).
2. **Si5351A Quadrature & FSK Check:** Measure `CLK0` vs `CLK1` `90°` phase shift on oscilloscope at `7.044`, `10.145`, and `14.085 MHz`; verify `CLK2` generates exact `OHFD30` tones (`6.25 Hz` spacing) and stays cleanly muted during RX.
3. **Tayloe QSD RX Bench Proof:** Breadboard `FST3253` + `LM4562` + `PCM1808` → stream UDP audio to `ohfd-decode` → measure MDS, calibrate software I/Q image rejection (`≥ 45 dB`), and compare RX noise floor with **Wi-Fi idle vs actively transmitting HTTP packets** to verify zero Wi-Fi interference.
4. **5 W Class-E PA + LPF Proof:** Tune Class-E drain network into `50 Ω` dummy load at `12 V` (`3–5 W` out, verify clean Class-E zero-voltage-switching drain waveform and `>80%` efficiency), verify `≥ 43 dB` harmonic suppression on TinySA/spectrum analyzer, and run a `27.52 s` thermal check.
5. **Closed-Loop On-Air Proof:** Receive a real `OHFD30` frame off an antenna, decode it, trigger an ACK reply into a dummy load / second rig, and verify `ohfd-decode` (and `ohfd.org/tx` PWA) decodes the `Schema 7.0` ACK cleanly.

---

## 8. Future Back-Burner Track (v2 — Architecture B1: Full Linear Transceiver)

Once v1 (Class-E OHFD Gateway) is proven on air, a **v2** revision on the same `ESP32-S3-WROOM-1-N16R8` + `Si5351A` + `FST3253` platform can add:
- One stereo I2S DAC (`PCM5102A`, `~$1.50`), bidirectional `FST3253` QSD/QSE switching, and a **5 W linear Class-AB PA** (`RD16HHF1` push-pull + modest heatsink) with software TX I/Q gain/phase nulling.
- Unlocks **every linear waveform** (`OHF500`, `OHF2800` up to `G7` 32-APSK, SSB, Winlink) in addition to `OHFD` — turning the board into an open-source `~$65` pocket HF data transceiver. Keep v1 strictly focused on **Architecture A (Class-E)** so it ships fast, cool, and simple!
