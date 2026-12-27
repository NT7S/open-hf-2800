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
- [x] **Dan Pech (`OK1HRA` / IonoSpotter) Collaboration** *(updated to `v0.18.3` with `v0.6.1-beta.3` narrow modes + APRS-IS & SondeHub forwarding)*
  - Sent X DM; Dan replied enthusiastically and offered to try an **Oregon (`CN85kc`) ↔ Czechia** live test and accept IQ recordings.
  - [ ] Run a publicized **Oregon (`CN85kc`) ↔ Czechia** live 10 mW Si5351 OHFD MEPT/beacon test showcasing IonoSpotter + `JTEncode`.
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

## Workstream B: Cloudflare "OHFD Live" Hub (`ohfd.org`) & Main Project Site (`ohf2800.org`)

Hosted on **Cloudflare Workers + D1 + Static Assets** (free tier, dedicated repos `NT7S/ohfd-org` and `NT7S/ohf2800-org`):

### Stage 1 & 2 — Live Hub, Skimmer Directory & Project Site *(Launched)*
- [x] **`ohfd.org` Live Hub & TX Generator (`/tx/`):** Deployed WASM browser OHFD audio generator, band & dial frequency cheat sheet, 10-Minute Skimmer Guide (with PR template for static listings), and links to PSKReporter / `aprs.fi` / SondeHub / `ohf2800.org`.
- [x] **QRSS-Plus Skimmer Directory & Heartbeat/Spot API (`POST /api/v1/heartbeat`, `POST /api/v1/spot`):** Live D1-backed directory with green/amber/offline status grid by band & region, high-res vector world map with subtle live day/night terminator, `--directory-url` in `ohfd-decode`/`ohf-modemd`, and GUI/TUI opt-in toggle (narrow-frequency guarded).
- [x] **`ohf2800.org` Main Project Site:** Launched public-beta landing page, downloads, frequencies, interactive live-style gallery (v0.6.1 GUI & TUI screenshots), and cross-links with `ohfd.org`.

### Stage 3 — `ohfd.org` Live Spots Map & Telemetry Hub *(In Progress)*
- [x] **PSKReporter-Style Propagation Map on the Live Spots Page (`ohfd.org/spots`):**
  - Interactive Leaflet + Esri Dark Gray Canvas map with live solar greyline terminator, geodesic great-circle arcs (antimeridian-safe), large high-contrast callsign/SNR pills, shared callsign/band/tier/time-window/≤0 dBm filters, and bi-directional table ↔ map highlighting.
- [x] **OHFD Telemetry Hub & Open Developer Data Layer (`ohfd.org`):**
  - **Per-Station Live Telemetry Dashboard (`ohfd.org/s/<CALL>`):** Dedicated station URL with live sensor readout cards (Schema 2 Weather temp/pressure/humidity/voltage/wind/alarms, Schema 1 Balloon, Schema 3 `T#` channels, Schema 0/4 tags & `caps` badges) and responsive time-series charts (Temp, Pressure, Humidity, Voltage, Altitude, Analog Ch 1–4, RX SNR over time).
  - **Flat Latest Telemetry API (`GET /api/v1/station/<CALL>/latest`):** One-call flat JSON for **Home Assistant `rest:` sensors**, **Grafana Infinity Data Source**, `jq`, and Python dashboards (with pre-filled copy-paste Home Assistant YAML & Grafana setup recipes right on the station page).
  - **CSV Export (`GET /api/v1/spots.csv`) & Atom/RSS Feed (`GET /feed/<CALL>.xml`):** Flattened sensor columns for Grafana/Pandas/Excel and zero-auth push notifications via RSS readers, `ntfy`, IFTTT, Home Assistant Feedreader, or Discord/Slack bots.
  - **Live Embeddable SVG Status Badge (`GET /badge/<CALL>.svg`):** Dark-mode dynamic SVG showing live temp/pressure/voltage/tag + latest SNR & skimmer — embeddable on QRZ.com, blogs, and GitHub READMEs.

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
- [ ] **Immediate Breadboard Build (Pre-Sundial): "\$25 Clockless HF Weather Station" (Raspberry Pi Pico 2 + Si5351A + BME280):**
  - **BOM (Amazon / junkbox, zero custom PCB):** Raspberry Pi Pico 2 (RP2350), Etherkit Si5351A breakout (or generic module), BME280 I2C temp/pressure/humidity breakout (shares the exact same I2C `SDA`/`SCL` bus — only 4 wires!), 2-resistor ADC voltage divider for supply/battery voltage, 5-component Chebyshev LPF (or QRP Labs LPF kit / junkbox toroids), wire dipole.
  - **Firmware:** Clean Arduino-Pico (`Earle Philhower` core) sketch using `Etherkit Si5351` + `Etherkit JTEncode v1.6.0` (`ohfd_payload_weather` → Schema 2 Weather) + BME280 library, also portable to Arduino Nano/Uno (`OHFD_Weather_BME280_Si5351.ino`).
  - **Zero clock / zero GPS / zero Wi-Fi:** Plug into USB power bank on the porch → sends live temp, barometric pressure, humidity, and battery voltage at 10 mW (and stepped down with SMA attenuators to 1 mW / 100 µW!) → lands on `ohfd.org/s/NT7S`, `aprs.fi`, Home Assistant, and Grafana 1,872 km away via `AA7US`.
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
- [ ] **POTA / SOTA + OHFD Crossover (Zero-Cell Activator Readiness & `pota.app` Hook):** Support two field workflows for signaling that an activator is ready on the air at a park or summit with zero cell service:
  1. **Portable rig:** transmit `OHFD30` (`27 s` frames) directly from a portable rig (advertising `QRP`/`POTA`/`SOTA` in Schema 0 `caps` + park/summit tag or operating frequency, or Schema 4 `US-xxxx`), and optionally remain right on the same Narrow USB passband (`350–2500 Hz`) to work Narrow-slot `open-hf-2800` QSOs with zero QSY.
  2. **Small dedicated beacon:** fire off a pocket 10 mW Si5351 / Sundial OHFD beacon alongside a CW/SSB/portable QRP setup to announce readiness at the park or summit.
  - Longer-term (once OHFD user base and skimmer density grow): build an opt-in **`ohfd.org` → `pota.app` (and SOTAwatch) spotter hook** so backcountry activators can self-spot onto the official POTA/SOTA activation pages over HF with no cell coverage or satellite messenger.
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

## 90-Day Sequenced Execution Plan

| Phase | Window | Goals & Milestones |
| :--- | :--- | :--- |
| **Phase 1 — Plumbing & Proof** | Weeks 1–2 | DM Dan (`OK1HRA`); merge/release `ohfd-decode`; deploy **Cloudflare OHFD Live Stage 1** (with WASM generator + frequency card); write **ATtiny3226 solar beacon spec** for local agent. |
| **Phase 2 — Seed the Ears** | Weeks 3–4 | Launch **QRSS-Plus Skimmer Directory** (Cloudflare Worker + `--directory-url` heartbeat); recruit 10–15 initial monitors (IonoSpotter, KiwiSDR, KA9Q, OpenWebRX+, early `open-hf-2800` testers); run Oregon ↔ Czechia test. |
| **Phase 3 — Hardware & Story** | Weeks 5–6 | Fab & test ATtiny3226 solar beacon prototype; run live Amity porch weather beacon → `aprs.fi`; publish *Applied Etherics* / *QRPedia* article + Hackaday tip + announce free starter PCB giveaway & DigiKey cart. |
| **Phase 4 — Community Event** | Weeks 7–10 | Host **"OHFD No-Clock & Sub-Milliwatt Experiment Weekend"** with guaranteed multi-band skimmers, live directory & Sub-Milliwatt leaderboard, and numbered QSL / Founding Skimmer certificates. |

---

## Follow-Up Notes (`v0.7.x` UX/UI Overhaul)

- [ ] **Restart-required Setup clarity (`ohf-gui` & `ohf-tui`):** Clearly distinguish live-applied settings from settings that require a modem restart (iGate/fan-out toggles including `OHFD Directory (ohfd.org)`, PSKReporter, APRS-IS, SondeHub, ML telemetry, audio/CAT, Winlink/KISS)—e.g., show an explicit "Restart required" badge/banner whenever a restart-only setting is modified and prompt/highlight **Save & Restart Modem** so operators don't assume a checkbox took effect immediately. (Part of the broader `v0.7.x` UX/UI overhaul.)
- [ ] **Deep SNR TX schema selector styling (`ohf-gui`):** Make the `Beacon` / `Short Text` (and future schemas) selector clearly read as a segmented toggle / radio group with a `"Type:"` label so operators don't mistake it for plain action pushbuttons.

