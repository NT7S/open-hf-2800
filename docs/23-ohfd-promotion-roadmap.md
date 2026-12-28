# OHFD30 / OHFD60 / OHFD120 — Experimentation & Adoption Roadmap

A living reference plan for growing **OHFD** skimmers, homebrew transmitters, live visibility, and community experimentation across `open-hf-2800`, `Etherkit JTEncode`, hardware reference designs, and Cloudflare Pages/Workers.

---

## Core Positioning ("Why OHFD? — HF LoRa, Not a WSPR Clone")

Reframe immediately away from "another weak-signal propagation mode" toward **"clockless HF LoRa / off-grid telemetry that works at −26 dB"**—leading with the capabilities WSPR structurally cannot match without kludges:

1. **Zero Clock. Zero GPS. Zero NTP.**
   Asynchronous Costas sync (`±110 Hz` capture, `±4.0 Hz/min` drift tolerance) means a bare microcontroller + Si5351 + solar cell wakes up at sunrise and transmits decodable frames immediately—no GPS lock wait, no drifting DS3231, no Wi-Fi NTP dropouts.
2. **Real Typed Telemetry in One Frame — Straight to `ohfd.org`, `aprs.fi`, SondeHub, Home Assistant & Grafana.**
   No WSPR Type-3 hash collisions, no 2-slot U4B pseudo-callsign tables, no 10-minute cycles. One 27–110 s frame carries a real 8-char callsign, SSID, 6-char grid (or `NO_FIX`), signed TX power down to **`-30 dBm` (1 µW)**, and typed telemetry across 8 schemas (Beacon+Caps, Balloon, Weather/Solar Site, APRS `T#` 4-ch analog + 6 digital bits, 6-char Short Text/POTA, Extended Call, Precision Pos, Raw 38-bit).
3. **Sub-Noise Calling & Discovery Layer (Schema 0 `caps`):**
   Unlike WSPR (a dead-end one-way beacon), Schema 0's 8-bit `caps` bitmask (`QRP`, `POTA`, `SOTA`, `IGATE`, `BBS`, `WINLINK`, `WIDE`, `SPOTTER`) lets a station advertise live capabilities at −26 dB—including whether it is listening for full 2.8 kHz `open-hf-2800` ARQ QSOs, BBS mail, or Winlink relay.
4. **Doppler-Adaptive 3-Tier Cycling (`OHFD30` / `OHFD60` / `OHFD120`):**
   WSPR is permanently stuck at one fixed `1.4648 Hz` tone spacing—once twilight, 80m/40m NVIS, or polar/auroral Doppler spread exceeds `~1.5–2 Hz`, WSPR hits a hard brick wall even at high power. OHFD's 3-tier ladder (`6.25 Hz` / `3.125 Hz` / `1.5625 Hz`, all decoded simultaneously in one 200 Hz sub-band) lets beacons cycle `OHFD60 ↔ OHFD120` (or `OHFD30` on polar/disturbed paths), confirmed both in `ohf-deep-bench` Watterson sims and in our first 100 live spots (where `OHFD60` beat `OHFD120` by a median `+1.5 dB` on dusk/fading paths while `OHFD120` dug deeper to `-26.0 dB` on quiet paths).
5. **Asynchronous Timing Jitter (Anti-Collision Spectral Efficiency):**
   Because OHFD has no forced even-minute `:00` start boundary, beacons randomize **both** start time (jitter) and frequency offset inside the 200 Hz sub-band—eliminating WSPR's synchronized `:00` pileups and letting far more low-power transmitters share the band cleanly (backed by 3-pass cross-tier SIC on receive).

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

- [x] **Merge & release `ohfd-decode`**
  - Merged PR #122 (`feat/ohfd-decode-and-web-tx`) and shipped `ohfd-decode` + `--directory-url` / GUI & TUI `OHFD Directory (ohfd.org)` toggle in `v0.6.1-beta.5`.
- [x] **Dan Pech (`OK1HRA` / IonoSpotter) Collaboration** *(updated to `v0.20.3` with OHFD narrow modes, live `ohfd.org` reporting, APRS-IS & SondeHub forwarding)*
  - Sent X DM; Dan replied enthusiastically and offered to try an **Oregon (`CN85kc`) ↔ Czechia** live test and accept IQ recordings.
  - [x] **Verified Oregon (`CN85kb`) → Czechia (`OK1HRA` `JO60`) 8,579 km polar path** on 20m (`OHFD60`), with `S53M` (`JN86`) and `IZ3NVR` (`JN65ep`) also online in Europe. *(Next: repeat at 10 mW / sub-milliwatt from the Si5351 MEPT.)*
- [ ] **KiwiSDR Virtual Skimmers (`kiwirecorder.py | ohfd-decode`)**
  - [x] Real-world KiwiSDR recipe validated and deployed by `K5KHK` (`FN13dc`, `--ncomp --nc`, multi-process 40m/30m/20m band merging live on `ohfd.org`).
  - [ ] Recruit additional KiwiSDR owners in EU, JA, VK, and US East Coast for coordinated experiment weekends.
- [ ] **OpenWebRX+ (`luarvique/openwebrx`) Background Decoder**
  - Package a clean OpenWebRX+ decoder plugin/profile calling `ohfd-decode` so idle RTL-SDR / SDRplay / Airspy WebSDRs decode OHFD automatically.
- [x] **KA9Q-radio (`radiod`) & SDRplay Broadband Skimmers**
  - Real-world multi-band 40m/30m/20m `radiod` + SDRplay (`RSPduo` / `RSP1B`) walkthrough contributed by Lee Bussy (`AA0NT`, PR #166) in `docs/22-ohfd-skimmer-guide.md`, plus `tools/soapy_ohfd.py` single-tuner bridge and `ohfd-decode` decoupled UDP/RTP queue (`v0.7.0-beta.2`).
- [ ] **10-Minute Raspberry Pi Skimmer Preset**
  - Document a turnkey `systemd` service + `rtl_fm` / soundcard recipe for Pi 4/5 (note: prebuilt ARM64 tarballs and versionless `ohfd.org/dl/` redirects are now live).

---

## Workstream B: Cloudflare "OHFD Live" Hub (`ohfd.org`) & Main Project Site (`ohf2800.org`)

Hosted on **Cloudflare Workers + D1 + Static Assets** (Workers Paid \$5/mo with edge caching, dedicated repos `NT7S/ohfd-org` and `NT7S/ohf2800-org`):

### Stage 1 & 2 — Live Hub, Skimmer Directory & Project Site *(Launched)*
- [x] **`ohfd.org` Live Hub & TX Generator (`/tx/`):** Deployed WASM browser OHFD audio generator, band & dial frequency cheat sheet, 10-Minute Skimmer Guide (with PR template for static listings), auto-hydrated latest release commands, and versionless `/dl/ohfd-decode-linux-{arm64,x86_64}.tar.gz` redirects.
- [x] **QRSS-Plus Skimmer Directory & Heartbeat/Spot API (`POST /api/v1/heartbeat`, `POST /api/v1/spot`):** Live D1-backed directory with green/amber/offline status grid by band & region, multi-process per-band merging (`band_ts_json`), high-res vector world map with subtle live day/night terminator, `--directory-url` in `ohfd-decode`/`ohf-modemd`, and GUI/TUI opt-in toggle (narrow-frequency guarded). Hit **10 simultaneous online skimmers** (7 NA, 3 EU; 15 total registered) on 2026-12-27.
- [x] **`ohf2800.org` Main Project Site:** Launched public-beta landing page, auto-updating downloads (`/api/latest-release` with `releases.atom` + `expanded_assets` fallback), frequencies, interactive live-style gallery, and cross-links with `ohfd.org`.

### Stage 3 — `ohfd.org` Live Spots Map & Telemetry Hub *(Launched)*
- [x] **PSKReporter-Style Propagation Map on the Live Spots Page (`ohfd.org/spots`):**
  - Interactive Leaflet + Esri Dark Gray Canvas map with live solar greyline terminator, full-window `map_spots` geodesic great-circle arcs (antimeridian-safe), large high-contrast callsign/SNR pills, shared callsign+SSID/band/tier/time-window/≤0 dBm filters, and bi-directional table ↔ map highlighting.
- [x] **OHFD Telemetry Hub & Open Developer Data Layer (`ohfd.org`):**
  - **Per-Station Live Telemetry Dashboard (`ohfd.org/s/<CALL>`):** Dedicated station URL with per-SSID switcher pills & badges, live sensor readout cards (Schema 2 Weather temp/pressure/humidity/voltage/wind/alarms, Schema 1 Balloon, Schema 3 `T#` channels, Schema 0/4 tags & `caps` badges) and responsive time-series charts (Temp, Pressure, Humidity, Voltage, Altitude, Analog Ch 1–4, RX SNR over time).
  - **Flat Latest Telemetry API (`GET /api/v1/station/<CALL>/latest`):** One-call flat JSON for **Home Assistant `rest:` sensors**, **Grafana Infinity Data Source**, `jq`, and Python dashboards (with pre-filled copy-paste Home Assistant YAML & Grafana setup recipes right on the station page).
  - **CSV Export (`GET /api/v1/spots.csv`) & Atom/RSS Feed (`GET /feed/<CALL>.xml`):** Flattened sensor columns for Grafana/Pandas/Excel and zero-auth push notifications via RSS readers, `ntfy`, IFTTT, Home Assistant Feedreader, or Discord/Slack bots.
  - **Live Embeddable SVG Status Badge (`GET /badge/<CALL>.svg`):** Dark-mode dynamic SVG showing live temp/pressure/voltage/tag + latest SNR & skimmer — embeddable on QRZ.com, blogs, and GitHub READMEs.

### Stage 4 — Ecosystem Bridges, Offline Field Tools & Closed-Loop HF ACK (`ohfd.org`) *(In Progress)*
- [x] **Offline PWA Mode for `ohfd.org/tx` (Phone-to-Mic Field Transmitter):** Shipped (`2026-12-28`) Service Worker (`sw.js`, stale-while-revalidate for instant load on 1-bar LTE or Airplane Mode), Web App Manifest + retina/maskable icons, mobile-responsive layout, and `localStorage` station-info persistence so activators can generate live `OHFD30` audio **100% offline with zero cell service**.
  - [ ] Add a dedicated **Quick Self-Spot** tab/preset in `/tx/` (callsign, park/summit ref, `100 Hz` cross-band frequency & mode) once the `OHF-002 v1.0` schemas land.
  - [ ] Add a lightweight **`OHFD30`-only WASM RX decoder** (`ohf-phy` → WASM) listening via phone mic / USB-C Digirig / Bluetooth audio so the offline PWA decodes closed-loop HF ACK bursts straight off the rig's speaker.
- [ ] **POTA / SOTA Self-Spotting Bridge (`ohfd.org` → `pota.app`, SOTAwatch & DXCluster):**
  - Opt-in server-side gateway in `ohfd.org` that watches incoming decoded OHFD spots carrying `Schema 5` (Self-Spot / Rendezvous) + optional paired `Schema 4` (`category=1`) mode/comment frames and posts a deduplicated self-spot to **POTA (`pota.app`)**, **SOTAwatch**, and/or DXCluster, with abuse/rate-limit safeguards.
- [ ] **Closed-Loop HF ACK Gateway Network (`ohfd.org` + `ohf-modemd --ohfd-ack-gateway`):**
  - Closes the feedback loop for off-grid activators, backcountry check-ins, and EmComm SitReps with **zero cell service**: once `ohfd.org` confirms `pota.app` / SOTAwatch / webhook delivery (`HTTP 200 OK`), it grants a single-winner lease to **one** online volunteer ACK gateway on that band (2–3 continental gateways cover all of North America at `-21.8 dB`).
  - After a mandatory BUSY check + per-callsign rate limit, the gateway replies with a single `27.5 s` **`OHFD30` `Schema 7.0` ACK** (`50 Hz` BW, echoing the activator's `seq 0..7` + unhashed 6-char target call + `SPOT_OK` / `SPOT_REJECTED` / `CHECKIN_OK` / `EMCOMM_ACK` reason, with the gateway's own callsign in the header for § 97.119 ID).
  - **Explicit Opt-In & Safety Contract (Zero Surprises):** Strictly **off by default** and completely separate from passive `ohfd.org` skimming; requires explicit `--ohfd-ack-gateway` / Setup toggle with a clear Part 97 unattended-TX notice, authenticated gateway token, operator-configured **TX band allowlist** (only antenna-resonant bands), TX drive & duty-cycle/rate caps (e.g. max 1 ACK/min, 10/hr), and mandatory BUSY + PTT watchdog + TX Hold override.
  - **FCC Part 97 compliance:** 80m (`3.585`) & 30m (`10.145`) sit inside **47 CFR § 97.221(b)**; 40m / 20m / 15m / 10m are explicitly authorized under **47 CFR § 97.221(c)** (`≤ 500 Hz` RTTY/data emission responding to interrogation from a locally or remotely controlled station; `OHFD30` is `50 Hz` — 10× below the limit).
  - **Gateway Hardware Paths:**
    - **Hermes-Lite 2 (HL2):** Ideal multi-band power-user node — simultaneous 4+ band direct-sampling RX (`38.4 MHz` DDC) + built-in 5 W TX (`160m–10m` with N2ADR LPF; run at ~2.5–3.5 W for continuous-envelope thermal margin) over pure Ethernet (`Quisk`/`SparkSDR`/`ka9q-radio` today; future lightweight native Rust OpenHPSDR Protocol-1 driver in `ohf-rig`).
    - **Dedicated Homebrew 5 W Class-E Gateway:** Open-source Etherkit / *Applied Etherics* hardware project (Si5351A + 5 W Class-E PA at ~85–90% efficiency — runs cool on 27.5 s continuous-envelope 8-FSK — paired with a compact SDR or Tayloe RX on a Raspberry Pi), plus off-the-shelf QRP rigs (QDX/QMX) or existing `ohf-modemd` shack transceivers.
  - **Unified across all field frontends:** works zero-cable on a phone (`ohfd.org/tx` PWA speaker → mic + mic ← speaker), over USB-C/Bluetooth Digirig audio in the browser or a **future native Android app** wrapping `libohf` (adding USB-Serial / Bluetooth CI-V CAT & PTT for **one-tap auto-tune → self-spot → ACK confirm → auto-QSY**), and natively inside `ohf-gui` / `ohf-tui` (`ohf-modemd`).

---

## Workstream C: Hardware & Transmitter Builds (`JTEncode` + Reference PCB)

- [x] **Write Detailed Engineering Spec for Local AI Agent — "Sundial" ATtiny3226 Solar Supercap OHFD Beacon** (`docs/24-sundial-solar-beacon-spec.md`):
  - **MCU:** ATtiny3226 (32 KB Flash, 3 KB SRAM, unified memory for `JTEncode` `PROGMEM`, `<1 µA` Power-Down sleep with 32 kHz PIT wake-up, single-pin UPDI flashing, built-in ADC/VREF `VDD` sensing with zero external voltage-divider draw).
  - **RF:** Si5351A + 25 MHz TCXO (Si5351BCBreakout JLCPCB PCBA part) + plug-in / on-board through-hole 5th-order Chebyshev LPF + SMA/BNC output, M3 mounting + PETG enclosure with M3 heat-set inserts, using both `Etherkit JTEncode` and `Si5351Arduino`.
  - **Power:** Small solar cell + supercapacitor + simple overvoltage clamp; firmware wakes every 2–5 min, checks `VDD`, sleeps if below threshold, transmits OHFD30/60/120 with Schema 2 `voltage_dv` when charged.
  - **Sensors:** Qwiic/I2C header for optional **BME280 / BMP280** (temperature, pressure, humidity → Schema 2 Weather → lands on `aprs.fi`).
- [ ] **Open-Source Reference PCB + Free Starter Board Giveaway:**
  - Publish KiCad files, Gerber/CPL/BOM, and firmware under MIT/CERN-OHL.
  - Order 25–50 PCBs with **JLCPCB PCBA** populating just the tricky SMD parts (**ATtiny3226 + Si5351A + 25 MHz xtal**), pre-flash firmware via UPDI pogo jig, mail out free to builders, and link a **1-click DigiKey cart** for the through-hole LPF toroids, connectors, solar cell, supercap, and optional BME280.
- [x] **Immediate Breadboard Build (Pre-Sundial): "\$25 Clockless HF Weather Station" (Raspberry Pi Pico 2 + Si5351A + 74LVC1G17 PA + Sensor) — ON AIR!**
  - **Built & Verified (`NT7S-2`, 2026-12-27):** Raspberry Pi Pico 2 (RP2350) + Etherkit Si5351A breakout + SN74LVC1G17DBVR Class-E PA (`C8 = 100 pF`, `2.9 Vrms` = **`168 mW` / `+22.3 dBm`** into `50 Ω`) + 5-pole Chebyshev LPF + Just OK Mini vertical (4× 16.5 ft radials), running interim DHT11 sensor until replacement BME280 arrives.
  - **First Remote Decode:** `NT7S-2` (`CN85kb`) → `KD0CQ` (`EM38hi`, Missouri, **`2,563 km`**, `OHFD60` at `-22.8 dB`, `12.8 km/mW`), decoding live Amity weather (`8 °C`, `70% RH`, `4.8 V`) straight onto `ohfd.org/s/NT7S-2`. All three tiers (`OHFD30`/`OHFD60`/`OHFD120`) verified.
  - [ ] Swap in BME280 (adds barometric pressure), update schematic (`C8 = 100 pF`) + Fritzing/build article, and step power down with SMA attenuators (`10 mW` → `1 mW` → `100 µW`) for the Sub-Milliwatt Club.
- [ ] **Dedicated 5 W Class-E OHFD ACK Gateway & Hermes-Lite 2 Reference Node** *(see [`docs/24-ohfd-esp32s3-gateway-transceiver-spec.md`](24-ohfd-esp32s3-gateway-transceiver-spec.md))*:
  - Design an open-source **`ESP32-S3-WROOM-1-N16R8` + `Si5351A` + `FST3253` Tayloe QSD (`PCM1808` 24-bit I2S ADC) + 5 W Class-E PA** standalone Wi-Fi transceiver (continuous-envelope 8-FSK runs ~85–90% efficient with minimal heatsinking; JLCPCB PCBA friendly) dedicated to 24/7 volunteer OHFD skimming + opt-in closed-loop ACK replies.
  - Publish a turnkey **Hermes-Lite 2 (HL2)** multi-band skimmer + 2.5–3.5 W ACK gateway setup guide (4+ simultaneous RX slices + on-demand band-whitelisted ACK TX over Ethernet), with an eye toward native OpenHPSDR Protocol-1 support in `ohf-rig`.
- [ ] **Additional `JTEncode` Example Sketches:**
  - `OHFD_Weather_BME280_Si5351.ino` (Raspberry Pi Pico 2 & Arduino breadboard HF weather station → `ohfd.org/s/<CALL>` & `aprs.fi`).
  - Pico-balloon Schema 1 → SondeHub proof-of-concept sketch.
  - Generic 4-channel analog + 6-bit digital (`Schema 3` APRS `T#`) remote site / repeater monitor sketch.

---

## Workstream D: Stories, Events & Channel Playbook

### Capturing Imagination (Stunts & Events)
- [ ] **"Decode the Secret Code" Skimmer Challenge (Payload Proof + NA Skimmer Recruitment):** Transmit a rotating 5–6 char secret word/code in Schema 0 `tag` or Schema 4 `ShortText` on 20m/30m at 500 mW–5 W. First 3 operators to spin up a skimmer (or decode locally with `ohfd-decode`) and report the decoded word earn a numbered QSL card + reserved Sundial PCB.
- [ ] **Pico 2 Breadboard Porch Weather → Home Assistant & Grafana Demo:** Run the Raspberry Pi Pico 2 + Si5351A + BME280 breadboard at 10 mW into 20m (then step down via SMA attenuators to 1 mW / 100 µW for the Sub-Milliwatt Telemetry Club) and showcase live Oregon-to-Arizona temperature/pressure/voltage curves in `ohfd.org/s/NT7S`, Home Assistant, and Grafana — *"No Wi-Fi, no cell, no GPS, no clock."*
- [ ] **Live QRZ.com / Blog SVG Telemetry Badge:** Embed `https://ohfd.org/badge/NT7S.svg` on QRZ.com and blog/GitHub pages so every visitor sees live HF-delivered weather/SNR stats.
- [ ] **Backyard Porch Stunt — Sundial Solar Edition (Amity, OR `CN85kc`):** Run the solar ATtiny3226 + BME280 Sundial PCB at 10 mW for a week once JLCPCB boards arrive; share live `ohfd.org/s/NT7S`, `aprs.fi`, and PSKReporter charts on X, Substack, and Hackaday.
- [ ] **"The No-Clock & Sub-Milliwatt Experiment Weekend":** Coordinated 48-hour on-air event on **20m (`14.085 MHz`)**, **30m (`10.145 MHz`)**, and **40m (`7.044 MHz`)** with 10–15 confirmed skimmers; issue custom numbered QSL cards & **"Founding Skimmer"** / **"Sub-Milliwatt Club"** certificates.
- [ ] **Phone-to-Mic Off-Grid POTA Self-Spot Demo Video (High-Impact YouTube / X / Substack Promo):**
  - Film a real Oregon park POTA activation with zero cell service (or Airplane Mode): open the offline `ohfd.org/tx` PWA on a phone, enter callsign + park + frequency + mode, hold the phone speaker to the QRP rig's mic for one 27-second `OHFD30` burst (zero cables, zero clock sync, zero pre-registration), and show the spot landing live on `ohfd.org` and `pota.app` seconds later followed by hunters answering CQ.
- [ ] **POTA / SOTA + OHFD Crossover (Zero-Cell Activator Readiness & `pota.app` Hook):** Support three zero-cell field workflows for signaling that an activator is ready on the air at a park or summit:
  1. **Zero-cable phone-to-mic (`ohfd.org/tx` offline PWA):** play a 27 s `OHFD30` Spot/Rendezvous burst from a phone speaker straight into any SSB/CW portable rig's mic to self-spot on `pota.app` / SOTAwatch.
  2. **Direct portable rig (`open-hf-2800` Narrow+OHFD):** transmit `OHFD30` directly from the rig and remain right on the same Narrow USB passband (`350–2500 Hz`) to work rapid `OHF500` QSOs with zero QSY.
  3. **Small dedicated beacon:** fire off a pocket 10 mW Si5351 / Sundial OHFD beacon alongside a CW/SSB/portable QRP setup to announce readiness at the park or summit.
- [ ] **Schema 0 Calling Layer Demo:** Showcase an `open-hf-2800` station advertising `WIDE` / `BBS` / `WINLINK` / `QRP` via Schema 0 `caps` bits at −25 dB so listeners know who is actively available for full ARQ data QSOs.

### Outreach Channels

| Channel | Angle / Deliverable |
| :--- | :--- |
| **Applied Etherics (Substack)** & **QRPedia** | 3-part feature series: (1) *Why Weak-Signal Beacons Shouldn't Need GPS*; (2) *Build a Solar ATtiny3226 10 mW HF Weather Station That Plots on aprs.fi*; (3) *Deep Dive (once proven on air): How OHFD Packs 2.4× WSPR's Payload into 110 Seconds Without Giving Up Sensitivity* (8-FSK orthogonality, QC-LDPC+OSD-3, Costas semi-coherent tracking, Doppler crossover, and live field data). |
| **X (`@NT7S_Jason` / `@Etherkit`)** | Build-in-public clips: zoomed OHFD slow waterfall pulling out a `-25 dB` signal, breadboard/ATtiny3226 TX → live `aprs.fi` weather pin, tagging `@ok1hra` & QRP/SDR builders. |
| **Direct Builder Outreach** | Dan (`OK1HRA` / IonoSpotter), Hans Summers (QRP Labs / QDX / QMX / U4B), pico-balloon groups (SF-HAB, UKHAS, Traquito), OpenWebRX+ & `wsprdaemon` / `KA9Q` communities. |
| **Podcasts / YouTube / Press** | Pitch **Ham Radio Workbench** (`JTEncode` + ATtiny3226 + telemetry), **SolderSmoke** (homebrew sub-milliwatt QRP), **Tech Minds** (SDR skimmer demo), and **Hackaday** (clockless solar 10 mW HF weather station). |
| **Forums & Lists** | `QRP-Tech`, `groups.io/g/picoballoon`, `r/amateurradio`, `r/RTLSDR`. |

---

## Pre-v1.0 Schema & Interlocking Narrow-Ecosystem Strategy (Control Plane + Data Plane)

> [!IMPORTANT]
> **The True Differentiator — An Interlocking Narrowband Ecosystem:** Rather than "another chat mode" or "another WSPR clone," pair a snappy **Narrow (`OHF500`) rapid QSO data plane** (POTA/SOTA/QRP exchanges, mobile + IC-705 Bluetooth down the road) with **OHFD as a `-26 dB` clockless HF control plane & metadata side channel** sharing the same USB passband. Finalize the 38-bit schema allocation **before `v1.0` wire freeze** (alongside `VK5QI` / `#169` Schema 1 HAB review).

### Candidate Side-Channel & Schema Use Cases to Nail Down Pre-`v1.0`

1. **Native Universal Off-Grid Self-Spotter (Frequency + Mode + Park/Summit — Zero-Kludge SOTAmāt Alternative):**
   - Unlike **SOTAmāt** (which kludges FT8 callsign suffixes + pre-registered web lookup tables + required GPS/NTP clock sync), a dedicated 38-bit **Spot / Rendezvous** payload can carry **frequency** (`14–17 bits`), **mode** (`4 bits`: `CW`, `SSB`, `OHF500`, `OHF2800`, `JS8`, `FT8`, `RTTY`, `Winlink`, etc.), and **program/park/summit or `OHF500` slot** natively in one 27 s `OHFD30` burst — zero pre-registration, zero clock sync (can even be played from a phone browser via `ohfd.org/tx` into a rig mic!).
   - Skimmers feed `ohfd.org` → `pota.app` / SOTAwatch / DXCluster for *all* portable modes, while `ohf-gui`/`ohf-tui` surfaces a one-click **"Tune & Call on Slot N"** prompt for `OHF500` stations.
2. **Free HF Check-In / Breadcrumb ("Garmin inReach" Pattern):**
   - Backcountry hikers, overlanders, remote cabins, and blue-water sailboats send periodic `OHFD30`/`OHFD60` status breadcrumbs (`6-char grid` + status enum `OK`/`CAMPED`/`MOVING`/`DELAYED`/`LOW_BATT` + battery V + weather) → `ohfd.org` Atom/RSS/`ntfy`/webhook alerts to family.
3. **Continental-Scale Off-Grid SCADA & `13.56 MHz` ISM / HiFER Agriculture Telemetry:**
   - **Amateur bands:** mountaintop repeaters, remote digipeaters, and solar shack sites (`Schema 2` / `Schema 3` → Home Assistant / Grafana).
   - **Unlicensed / Non-Ham (`13.553–13.567 MHz` ISM — FCC 47 CFR § 15.225):** global ISM band allowing **`15,848 µV/m` @ 30 m** (~**`7.5 mW` / `+8.8 dBm` EIRP** equivalent in free space, `±0.01%` stability) — legally viable *outside* amateur radio for commercial/agricultural telemetry (e.g., Willamette Valley / Amity vineyard frost & soil monitoring, rural ranches, remote cisterns) with 20m-like propagation and zero cellular SIM fees (subject to Part 15 compliance/certification for commercial hardware, or § 15.23 homebuilt experimentation).
4. **"Wake-On-HF" Paging for Narrow `OHF500` Mail, BBS & Skeds (`POCSAG` Pattern):**
   - Unattended `OHF500` stations, BBS nodes, or portable operators transmit a 27 s `OHFD30` page (*"traffic / QSO waiting for `<CALL>` on band/slot"*) into the 200 Hz sub-band; receive-only shack/Pi monitors alert the operator via `ntfy`/Home Assistant when a path opens without continuous ARQ polling.
5. **Grid-Down Emergency / Disaster "Situation Board" (Out-of-Footprint Telemetry):**
   - When regional cell/internet/VHF infrastructure fails (earthquake, wildfire, storm), battery-powered QRP rigs or pocket beacons inside the blackout zone transmit structured 38-bit status/triage codes (`POWER_OUT`, `WATER_OK`, `MED_NEED`, `NET_FREQ`, `BATT_V`) that out-of-area skimmers 1,000–2,500 km away automatically publish to a live status board.
6. **Crowd-Sourced Ionospheric Turbulence & Doppler-Spread Science (HamSCI):**
   - Because OHFD cycles `OHFD30` (`6.25 Hz`) / `OHFD60` (`3.125 Hz`) / `OHFD120` (`1.5625 Hz`) from the same beacon, the per-tier SNR delta directly proxies **ionospheric Doppler spread** (which fixed-spacing WSPR cannot separate from path loss) — ideal for HamSCI eclipse, geomagnetic storm, and greyline campaigns using low-cost clockless Sundial beacons.
7. **Schema 1 HAB / Pico-Balloon Redesign (`#169` with `VK5QI` / SondeHub):**
   - Incorporate payload-originated GPS UTC timestamp (`sec_of_min` 6-bit field for exact SondeHub multi-receiver deduplication; proposed to `VK5QI` on `#169`) and community-vetted balloon fields before freezing the v1.0 wire spec.

### Agreed Pre-`v1.0` `OHF-002` Schema Layout *(Waiting on `VK5QI` `#169` for One Clean Wire Break)*

- **Schemas `0` (Beacon), `3` (APRS `T#`), `4` (ShortText):** unchanged (100% backward-compatible with current on-air beacons; `Schema 4` `category=1` pairs with `Schema 5` `mode=14 OTHER/SEE_TEXT` for arbitrary future modes/comments).
- **Schema `1` (Balloon):** add 6-bit `sec_of_min` (`0..59`, `63=N/A`) for SondeHub UTC snapping (awaiting `VK5QI` sign-off on `#169`).
- **Schema `2` (Weather):** upgrade `temp_c` to `8 b` (`0.5 °C` steps, `-45.0..+82.0 °C`) by trading `1 b` from `alarm_flags` (`6→5 b`), and shift `pressure_hpa` to `930..1056 hPa` so winter Arctic highs don't clip.
- **Schema `5` (Universal Cross-Band Self-Spot & Rendezvous, pure bitfields — zero 64-bit division):**
  - `15 b` `freq_idx` (`32,752 / 32,768` channels): exact **`100 Hz`** across **160m–12m**, **10m CW/Digi/SSB** (`28.0–28.2`, `28.3–28.55`), **6m CW/SSB/Digi** (`50.0–50.2`, `50.25–50.35`), and **2m Weak-Signal** (`144.000–144.350 MHz`, R1/R2/R3 CW/FT8/USB), plus `5/12.5 kHz` **10m & 2m FM Simplex** channels.
  - `4 b` `mode` (`16` slots): `CW, SSB, FM, AM, OHF500, OHF2800, FT8, FT4, JS8, JTTY, RTTY, PSK, OLIVIA/MFSK, (reserved), OTHER/SEE_TEXT (pairs with Schema 4), QRT`.
  - `19 b` hex-partitioned `activity_ref`: POTA `US` (`0..65,535`), POTA Top-12 entities (`0..16,383` each), POTA Global `grid6`-inferred (`0..65,535`, also overflow), SOTA (`0..180,223`, 100% of global summits), WWFF (`0..12,287`), General CQ / `OHF500` Rendezvous / Future programs (`4,096`).
- **Schema `6` (PrecisionPos + HF Check-In):** `lat7`, `lon7`, `course(5)`, `speed(5)`, `volt(5, 0..15.0 V in 0.5 V)`, `temp(5)`, plus `4 b` `check_in_status` (`NONE, OK, CAMPED, MOVING, DELAYED, LOW_BATT, WX_HOLD, ASSIST, SOS, ...`).
- **Schema `7` (Sub-Typed Control Plane `3 b sub_id + 35 b body`):**
  - `7.0` **Wake-On-HF Direct Page & Closed-Loop ACK:** `32 b` unhashed 6-char Base-38 target call + `3 b` reason (`QSO_REQ, MAIL_WAITING, OHF500_NOW, SKED_NOW, SPOT_OK, SPOT_REJECTED, CHECKIN_OK, EMCOMM_ACK`).
  - `7.1` **EmComm / Grid-Down SitRep:** `4 b` severity + `4 b` needs + `4 b` headcount + `5 b` battery (`0–15 V`) + `15 b` local net `freq_idx` (reuses Schema 5's `160m–2m` table, incl. 2m FM simplex!) + `3 b` net mode.
  - `7.2` **ExtendedCall (9–11 chars):** `16 b` 3-char Base-38 suffix + `8 b` caps + `11 b` aux *(moved from old Schema 5)*.
  - `7.3–7.6` **Reserved** for post-`v1.0` growth; `7.7` **Raw 35-bit Experimental**.

---

## 90-Day Sequenced Execution Plan

| Phase | Window | Goals & Milestones |
| :--- | :--- | :--- |
| **Phase 1 — Plumbing & Proof** | Weeks 1–2 *(Done)* | DM Dan (`OK1HRA`); merge/release `ohfd-decode`; deploy **Cloudflare OHFD Live Stage 1** (with WASM generator + frequency card); write **ATtiny3226 solar beacon spec** for local agent. |
| **Phase 2 — Seed the Ears** | Weeks 3–4 *(Done — 2026-12-27)* | Launched **QRSS-Plus Skimmer Directory + Propagation Map + Telemetry Hub** (`ohfd.org`); reached **10 simultaneous online skimmers** (7 NA, 3 EU; 15 registered); validated KiwiSDR (`K5KHK`), KA9Q-radio + SDRplay (`AA0NT`), and IonoSpotter (`OK1HRA`, `S53M`); verified **Oregon → Czechia (8,579 km)** path; published *Applied Etherics* Part 1. |
| **Phase 3 — Hardware & Story** | Weeks 5–6 *(In Progress)* | Pico 2 breadboard weather MEPT (`NT7S-2`) live on 20m & remotely decoded (`2,563 km` → `KD0CQ` on 168 mW); swap in BME280 + step down to ≤ 0 dBm; fab & test Sundial ATtiny3226 solar PCB; run "Decode the Secret Code" challenge; publish *Applied Etherics* Part 2/3 + Hackaday tip + announce free starter PCB giveaway & DigiKey cart. |
| **Phase 4 — Community Event** | Weeks 7–10 | Host **"OHFD No-Clock & Sub-Milliwatt Experiment Weekend"** with guaranteed multi-band skimmers, live directory & Sub-Milliwatt leaderboard, and numbered QSL / Founding Skimmer certificates. |

---

## Follow-Up Notes (`v0.7.x` UX/UI Overhaul)

- [ ] **Restart-required Setup clarity (`ohf-gui` & `ohf-tui`):** Clearly distinguish live-applied settings from settings that require a modem restart (iGate/fan-out toggles including `OHFD Directory (ohfd.org)`, PSKReporter, APRS-IS, SondeHub, ML telemetry, audio/CAT, Winlink/KISS)—e.g., show an explicit "Restart required" badge/banner whenever a restart-only setting is modified and prompt/highlight **Save & Restart Modem** so operators don't assume a checkbox took effect immediately. (Part of the broader `v0.7.x` UX/UI overhaul.)
- [ ] **Deep SNR TX schema selector styling (`ohf-gui`):** Make the `Beacon` / `Short Text` (and future schemas) selector clearly read as a segmented toggle / radio group with a `"Type:"` label so operators don't mistake it for plain action pushbuttons.

