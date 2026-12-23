# OHFD30 / OHFD60 / OHFD120 — Experimentation & Adoption Roadmap

A living reference plan for growing **OHFD** skimmers, homebrew transmitters, live visibility, and community experimentation across `open-hf-2800`, `Etherkit JTEncode`, hardware reference designs, and Cloudflare Pages/Workers.

---

## Core Positioning ("Why OHFD?")

Lead every post, talk, and README with the two pain points WSPR builders immediately recognize:

1. **Zero Clock. Zero GPS. Zero NTP.**
   Asynchronous Costas sync (`±110 Hz` capture, `±4.0 Hz/min` drift tolerance) means a bare microcontroller + Si5351 + solar cell wakes up at sunrise and transmits decodable frames immediately—no GPS lock wait, no drifting DS3231, no Wi-Fi NTP dropouts.
2. **Real Telemetry in One Frame — Straight to `aprs.fi`, SondeHub & PSKReporter.**
   No WSPR Type-3 hash collisions, no 2-slot U4B pseudo-callsign tables, no 10-minute cycles. One 27–110 s frame carries a real 8-char callsign, SSID, 6-char grid (or `NO_FIX`), signed TX power down to **`-30 dBm` (1 µW)**, and typed telemetry (Beacon, Balloon, Weather, APRS `T#`, Short Text/POTA, Extended Call, Precision Pos, Raw).

```mermaid
flowchart LR
    A["Zero-Friction Entry<br/>(WASM Browser TX + JTEncode v1.6.0)"] --> B["More Beacons on Air<br/>(ATtiny3226 Solar / Si5351 / POTA)"]
    C["Skimmer Seeding<br/>(IonoSpotter, ohfd-decode, KiwiSDR, KA9Q, OpenWebRX+)"] --> D["OHFD Live Hub &amp;<br/>QRSS-Plus Skimmer Directory"]
    B --> C
    D --> E["Instant Map Dopamine<br/>(PSKReporter, aprs.fi, SondeHub, Sub-mW Club)"]
    E --> A
```

---

## Completed Foundations

- [x] **`Etherkit JTEncode v1.6.0`** — merged PR #46, tagged & released on GitHub (`PROGMEM` tables, ~126 B stack, `ohfd30/60/120_encode` + `ohfd_payload_*` helpers + `examples/OHFD_Beacon_Si5351/OHFD_Beacon_Si5351.ino`), synced locally to `/home/jason/Arduino/libraries/Etherkit_JTEncode`.
- [x] **Standalone `ohfd-decode` CLI** (`feat/ohfd-decode-and-web-tx`, commit `a56488e`) — zero-ALSA/zero-GUI Rust binary in `native/crates/ohf-decode/` supporting `--wav`, `stdin` (`s16le`/`s16be`/`f32le`/`cf32`), `--udp` multicast + `--rtp` (`ka9q-radio`), PSKReporter IPFIX, APRS-IS & SondeHub (`ohf-igate`), verified end-to-end.
- [x] **WASM Browser OHFD Audio Generator** — `web/ohfd-tx/` (`5.9 KB` `ohfd_encode.wasm`, 8/8 golden schema parity, live WebAudio playback, `.wav` download with optional AWGN/drift, and live Arduino `JTEncode` code generator).
- [x] **Skimmer Recipe Guide** — `docs/22-ohfd-skimmer-guide.md` covering KiwiSDR, KA9Q-radio, OpenWebRX+/`rtl_fm`, GQRX/SDR++, and WAV testing.

---

## Workstream A: Skimmer & Monitor Network (Priority #1)

> [!IMPORTANT]
> Solve the chicken-and-egg problem first: seed 10–15 reliable monitors across NA and Europe **before** the big public TX push so every builder's very first 10 mW test lights up the map.

- [ ] **Merge & release `ohfd-decode`**
  - Open PR for `feat/ohfd-decode-and-web-tx`, verify CI, and bundle `ohfd-decode` in `open-hf-2800` Linux x86_64 / ARM64 (Raspberry Pi) / macOS / Windows release archives.
- [ ] **Dan Pech (`OK1HRA` / IonoSpotter) Collaboration** *(already supports `OHF2800`/`OHF500`/`OHFD30/60/120` at `v0.6.0-beta.3`)*
  - Send X DM thanking him, sharing `JTEncode v1.6.0`, flagging `v0.6.1-beta.3` (`N0`–`N5` narrow gears + Open Spec `spec/OHF-001` + `libohf` SDK), and suggesting opt-in APRS-IS/SondeHub forwarding.
  - Note: IonoSpotter does **not** accept unsolicited PRs (`CONTRIBUTING.md`) — contribute via issues, off-air IQ captures, and direct coordination.
  - Run a publicized **Oregon (`CN85kc`) ↔ Czechia** live 10 mW Si5351 OHFD beacon test showcasing IonoSpotter + `JTEncode`.
- [ ] **KiwiSDR Virtual Skimmers (`kiwirecorder.py | ohfd-decode`)**
  - Recruit KiwiSDR owners to run `kiwirecorder.py` against `localhost:8073` (zero bandwidth/slot friction, `wsprdaemon` style).
  - Arrange temporary permissioned KiwiSDR slots in EU, JA, VK, and US East Coast for coordinated experiment weekends.
- [ ] **OpenWebRX+ (`luarvique/openwebrx`) Background Decoder**
  - Package a clean OpenWebRX+ decoder plugin/profile calling `ohfd-decode` so idle RTL-SDR / SDRplay / Airspy WebSDRs decode OHFD automatically.
- [ ] **KA9Q-radio (`radiod`) & `wsprdaemon` Broadband Skimmers**
  - Share the one-line multicast RTP recipe (`ohfd-decode --udp 239.x.x.x:5004 --rtp --rate 12000 ...`) with RX888 MkII / `radiod` operators for simultaneous 10-band monitoring.
- [ ] **10-Minute Raspberry Pi Skimmer Preset**
  - Document a turnkey `systemd` service + `rtl_fm` / soundcard recipe for Pi 4/5.

---

## Workstream B: Cloudflare "OHFD Live" Hub & QRSS-Plus Skimmer Directory

Host on **Cloudflare Pages** (free static tier) + optional **Cloudflare Worker + D1/KV** (free tier, zero SaaS), e.g., `ohfd.nt7s.com` or `ohfd.etherkit.com`:

### Stage 1 — Static Hub (Fast Launch)
- [ ] Deploy `web/ohfd-tx/` directly as the **"Try OHFD in 30 Seconds"** interactive WASM generator.
- [ ] Add **Band & Dial Frequency Cheat Sheet** (160m–6m, copyable by region).
- [ ] Add pre-filtered live map links: **PSKReporter** (`OHFD30`/`OHFD60`/`OHFD120`), **`aprs.fi`** OHFD stations, and **SondeHub Amateur**.
- [ ] Add quickstart links: `JTEncode v1.6.0`, ATtiny3226 solar board & DigiKey cart, and the 10-minute skimmer guide.

### Stage 2 — QRSS-Plus-Style Live Skimmer Directory & Telemetry Feed (Worker + D1/KV)
- [ ] **Opt-in Skimmer Heartbeat API (`POST /api/heartbeat`):**
  - Add `--directory-url <URL>` (off by default) to `ohfd-decode` and `ohf-modemd`, sending a lightweight 5–10 min heartbeat: `{ callsign, grid, bands[], rx_type, antenna, web_url, software, spots_24h }`.
  - Allow manual/static registration for IonoSpotter / KiwiSDR / OpenWebRX+ operators too.
- [ ] **QRSS-Plus-Style Directory View:**
  - Live green / amber / offline status grid organized by **Band** and **Region**, showing which bands currently have active ears on before someone powers up a beacon.
  - World map of online monitors + direct links to each station's IonoSpotter / PSKReporter / `aprs.fi` view.
- [ ] **Optional Live OHFD Spot Feed (`POST /api/spot`) & Leaderboards:**
  - Live cards for decoded telemetry (weather pressure/temp, solar supercap voltage curves, POTA park tags, balloon altitude).
  - **"Sub-Milliwatt Club" (`≤ 0 dBm` / down to `-30 dBm`)** & **Best km/mW** hall of fame.

---

## Workstream C: Hardware & Transmitter Builds (`JTEncode` + Reference PCB)

- [ ] **Write Detailed Engineering Spec for Local AI Agent — ATtiny3226 Solar Supercap OHFD Beacon:**
  - **MCU:** ATtiny3226 (32 KB Flash, 3 KB SRAM, unified memory for `JTEncode` `PROGMEM`, `<1 µA` Power-Down sleep with 32 kHz PIT wake-up, single-pin UPDI flashing, built-in ADC/VREF `VDD` sensing with zero external voltage-divider draw).
  - **RF:** Si5351A + 25 MHz crystal (TCXO optional footprint) + plug-in / on-board through-hole 5th-order Chebyshev LPF + SMA/BNC output.
  - **Power:** Small solar cell + supercapacitor + simple overvoltage clamp; firmware wakes every 2–5 min, checks `VDD`, sleeps if below threshold, transmits OHFD30/60/120 with Schema 2 `voltage_dv` when charged.
  - **Sensors:** Qwiic/I2C header for optional **BME280 / BMP280** (temperature, pressure, humidity → Schema 2 Weather → lands on `aprs.fi`).
- [ ] **Open-Source Reference PCB + Free Starter Board Giveaway:**
  - Publish KiCad files, Gerber/CPL/BOM, and firmware under MIT/CERN-OHL.
  - Order 25–50 PCBs with **JLCPCB PCBA** populating just the tricky SMD parts (**ATtiny3226 + Si5351A + 25 MHz xtal**), pre-flash firmware via UPDI pogo jig, mail out free to builders, and link a **1-click DigiKey cart** for the through-hole LPF toroids, connectors, solar cell, supercap, and optional BME280.
- [ ] **Additional `JTEncode` Example Sketches:**
  - `OHFD_Weather_BME280_Si5351.ino` (Rung 2 backyard HF weather station → `aprs.fi`).
  - Pico-balloon Schema 1 → SondeHub proof-of-concept sketch.

---

## Workstream D: Stories, Events & Channel Playbook

### Capturing Imagination (Stunts & Events)
- [ ] **Backyard Porch Stunt (Amity, OR `CN85kc`):** Run the solar ATtiny3226 + BME280 OHFD beacon at 10 mW for a week; share live `aprs.fi` pins and PSKReporter maps on X and Substack.
- [ ] **"The No-Clock & Sub-Milliwatt Experiment Weekend":** Coordinated 48-hour on-air event on **20m (`14.085 MHz`)**, **30m (`10.145 MHz`)**, and **40m (`7.044 MHz`)** with 10–15 confirmed skimmers; issue custom numbered QSL cards & **"Founding Skimmer"** / **"Sub-Milliwatt Club"** certificates.
- [ ] **POTA + OHFD Crossover:** Run a pocket 10 mW Si5351 OHFD30 Schema 4 beacon (`US-xxxx` park tag) alongside a POTA activation and publish the reach results.

### Outreach Channels

| Channel | Angle / Deliverable |
| :--- | :--- |
| **Applied Etherics (Substack)** & **QRPedia** | 2-part feature: (1) *Why Weak-Signal Beacons Shouldn't Need GPS*; (2) *Build a Solar ATtiny3226 10 mW HF Weather Station That Plots on aprs.fi*. |
| **X (`@NT7S_Jason` / `@Etherkit`)** | Build-in-public clips: zoomed OHFD slow waterfall pulling out a `-25 dB` signal, breadboard/ATtiny3226 TX → live `aprs.fi` weather pin, tagging `@ok1hra` & QRP/SDR builders. |
| **Direct Builder Outreach** | Dan (`OK1HRA` / IonoSpotter), Hans Summers (QRP Labs / QDX / QMX / U4B), pico-balloon groups (SF-HAB, UKHAS, Traquito), OpenWebRX+ & `wsprdaemon` / `KA9Q` communities. |
| **Podcasts / YouTube / Press** | Pitch **Ham Radio Workbench** (`JTEncode` + ATtiny3226 + telemetry), **SolderSmoke** (homebrew sub-milliwatt QRP), **Tech Minds** (SDR skimmer demo), and **Hackaday** (clockless solar 10 mW HF weather station). |
| **Forums & Lists** | `QRP-Tech`, `groups.io/g/picoballoon`, `r/amateurradio`, `r/RTLSDR`. |

---

## 90-Day Sequenced Execution Plan

| Phase | Window | Goals & Milestones |
| :--- | :--- | :--- |
| **Phase 1 — Plumbing & Proof** | Weeks 1–2 | DM Dan (`OK1HRA`); merge/release `ohfd-decode`; deploy **Cloudflare OHFD Live Stage 1** (with WASM generator + frequency card); write **ATtiny3226 solar beacon spec** for local agent. |
| **Phase 2 — Seed the Ears** | Weeks 3–4 | Launch **QRSS-Plus Skimmer Directory** (Cloudflare Worker + `--directory-url` heartbeat); recruit 10–15 initial monitors (IonoSpotter, KiwiSDR, KA9Q, OpenWebRX+, early `open-hf-2800` testers); run Oregon ↔ Czechia test. |
| **Phase 3 — Hardware & Story** | Weeks 5–6 | Fab & test ATtiny3226 solar beacon prototype; run live Amity porch weather beacon → `aprs.fi`; publish *Applied Etherics* / *QRPedia* article + Hackaday tip + announce free starter PCB giveaway & DigiKey cart. |
| **Phase 4 — Community Event** | Weeks 7–10 | Host **"OHFD No-Clock & Sub-Milliwatt Experiment Weekend"** with guaranteed multi-band skimmers, live directory & Sub-Milliwatt leaderboard, and numbered QSL / Founding Skimmer certificates. |
