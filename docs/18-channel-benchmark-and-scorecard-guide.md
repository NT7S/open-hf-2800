# HF Channel Benchmark & Gap-to-Capacity Scorecard Guide (`ohf-bench` / `ohf-scorecard`)

`ohf-scorecard` (built from the pure-Rust `ohf-bench` crate) answers a question that amateur HF data operators rarely get a straight answer to:

> **On this specific HF band, with these stations and tonight's ionospheric conditions, how close did our QSO get to the physical ceiling — and what caused the remaining gap?**

Instead of running slow real-time audio loopback tests that only spit out a raw *bps* number, `ohf-scorecard` combines three capabilities in one tool:

1. **Deterministic Virtual-Time QSO Simulator (`sim`)** — Runs two real `open-hf-2800` link engines (`OpenHFLinkEngine` + `HarqPhyModem`) face-to-face over continuous-time HF physics (ITU-R F.1487 Watterson multipath, Rapp Class AB / DPD / overdriven ALC amplifiers, Middleton Class A lightning QRN, slow QSB, CFO/SRO/hum, narrow SSB IF filters, and in-band CW QRM) at **100×–500× real time**.
2. **On-Air QSO Grader & Digital Twin (`score` / `twin`)** — Reads `ohf-report-*.zip` diagnostic bundles (or raw `ohf_session_*.jsonl` logs) straight from `ohf-gui` / `ohf-modemd`, grades your actual on-air QSO against a 4-rung theoretical ceiling, compares your observed SNR against an offline ITU-R P.372 / geomagnetic climatology envelope (and optional `voacapl`), and replays a fitted **Digital Twin** simulation to expose hidden shack bottlenecks (ALC clipping, AGC pumping, narrow IF filter, soundcard drops).
3. **Passive Channel Sounder (`sound`)** — Extracts real time-varying complex impulse responses $h(t,\tau)$, delay spread, Doppler spread, and off-burst HF noise directly from 16-bit PCM USB-DATA WAV recordings (local rig audio, KiwiSDR, or WebSDR) using the modem's own Zadoff–Chu Unique Words (ZC-UW), turning any on-air recording into a replayable empirical channel trace.

For the full catalog of all 26 benchmark scenarios and the deferred v0.5.1 GUI telemetry roadmap, see **[benchmark-scenarios.md](benchmark-scenarios.md)**. For complete mathematical derivations, prior-art comparison, and experimental optimization case studies, see the companion white paper **[19-gap-to-capacity-white-paper.md](19-gap-to-capacity-white-paper.md)**.

---

## 1. How the Simulator & Scorecard Pipeline Works

```mermaid
flowchart LR
    subgraph Sim["1. Virtual-Time Simulator (ohf-scorecard sim)"]
        A["Station A: OpenHFLinkEngine"] -->|"TX Burst (19.2 kHz IQ)"| CH["DuplexHfLink\n(Rapp PA -> Watterson -> QSB -> IF Filter -> QRN/CW)"]
        CH -->|"RX Burst + Ground Truth |H(t,f)|^2"| B["Station B: OpenHFLinkEngine"]
        B -->|"SACK / Reverse Burst"| CH
        CH -->|"Shared SimClock (Zero Sleep)"| A
    end

    subgraph Air["2. On-Air Diagnostics & WAV Capture"]
        Z["ohf-report-*.zip\n(or ohf_session_*.jsonl)"] --> SC["ohf-scorecard score / twin"]
        W["USB-DATA WAV\n(Local Rig / KiwiSDR)"] --> SND["ohf-scorecard sound"]
        SND -->|"EmpiricalChannelTrace JSON"| CH
    end

    CH --> CAP["4-Rung Gap-to-Capacity Engine\n(Shannon -> PPV -> Genie-PHY -> Genie-L2 -> Actual L2)"]
    SC --> CAP
    CAP --> OUT["Terminal Table + JSON + Markdown + SVG/HTML Waterfall"]
```

### The 4-Rung Gap-to-Capacity Hierarchy

Every simulated or on-air QSO is graded on a strict four-rung ladder so you can separate **laws of physics**, **half-duplex protocol taxes**, and **fixable control-loop or shack-configuration issues**:

| Rung | Metric | What It Measures |
| :---: | :--- | :--- |
| **Rung 1** | **Shannon Fading Capacity (RX)** | The absolute information-theoretic ceiling $C_{\text{Shannon}}$ integrated across the actual frequency-selective fading transfer function $\|H(t,f)\|^2$ at your received average power (also tracked at rated PEP for PA backoff accounting). No waveform can exceed this in continuous AWGN/fading. |
| **Rung 2** | **Genie-PHY (IR-HARQ)** | Best-case one-way physical-layer throughput achievable by `open-hf-2800`'s frozen L1 Wire v2 gears (`G0`–`G7` or `G0`–`N3`, `N = 576` QC-LDPC, concentric APSK, UW pilots) with an omniscient gear oracle and half-length Type-II IR-HARQ repairs. *(Rung 2A also reports the Polyanskiy–Poor–Verdú finite-blocklength ceiling for reference.)* |
| **Rung 3** | **Genie-L2 (Half-Duplex)** | Best-case application goodput achievable on a real **half-duplex** HF transceiver after paying exact preamble, L1/L2 header, `DATA_BURST` framing, reverse `SACK` air time, and PTT/relay turnaround RTT — assuming zero ACM lag, zero gear hunting, and zero lost SACKs. |
| **Rung 4** | **Actual L2 Goodput** | Real net application throughput (`bytes_delivered * 8 / transfer_time_sec`) achieved end-to-end with verified SHA-256 integrity. |

From these four rungs, `ohf-scorecard` computes three headline indicators:

- **`η_GenieL2` (`Actual L2 / Genie-L2`)**: Pure control-loop and station-setup efficiency. Values of **≥ 80%** mean the ACM, HARQ, and shack are operating near the practical ceiling of the waveform and half-duplex radio.
- **`η_Shannon` (`Actual L2 / Shannon RX`)**: End-to-end efficiency against continuous Shannon capacity. Typical half-duplex HF ARQ modems achieve **10%–28%** here because of finite-blocklength coding, UW pilots, discrete APSK constellations, and half-duplex PTT/SACK turnaround.
- **`L2 Eb/N0 (dB)`**: Effective energy per delivered application bit referenced to a 2,500 Hz noise bandwidth ($\text{SNR}_{2500} + 10\log_{10}(2500 / R_{\text{L2}})$). Lower is better (Shannon's ultimate AWGN limit is **−1.59 dB**).

### Realistic Throughput Expectations: Raw vs. Compressed

> **Important:** All `ohf-scorecard sim` benchmarks intentionally transmit **incompressible pseudorandom bytes with `zstd` compression disabled** so every reported *bps* figure reflects true RF goodput rather than payload compressibility.

On real HF channels, expect roughly:
- **Typical mid-latitude skywave (`+11` to `+15 dB` RX SNR, ITU-R Moderate / NVIS):** **~1.4–2.4 kbps raw** (`G2`–`G3`).
- **Strong clean band / short hop (`+20` to `+27 dB` RX SNR, clean Class AB PA):** **~4.4–6.0 kbps raw** (`G4`–`G7`).
- **500 Hz ACDS narrowband (`OHF500`, 30m / § 97.221(c)(2)):** **~160–220 bps raw** on moderate paths (`N1`–`N3`), scaling down to **~27 bps** at −1.3 dB RX SNR (`G0`/`N1`).
- **With default `zstd` compression enabled** in normal `ohf-gui` / Winlink B2F / chat / ICS-213 traffic (typically 2.5×–6× compression), effective user-perceived throughput is proportionally higher (often **4–12+ kbps** on clean paths).

---

## 2. Building `ohf-scorecard`

Build the release binary from the `native/` Cargo workspace:

```bash
cd native
cargo build --release --locked -p ohf-bench --bin ohf-scorecard
```

The executable is written to `native/target/release/ohf-scorecard` (`.exe` on Windows).

*(Developers working on the `ghostwheel` laptop without local Cargo can run via `native/build_on_random.sh run --release -p ohf-bench --bin ohf-scorecard -- ...`.)*

---

## 3. Running Virtual-Time Simulations (`ohf-scorecard sim`)

Four tiered suites cover everything from an 8-second CI smoke check to a 26-scenario full stress audit:

```bash
# Fast smoke check (4 scenarios, ~8 s)
ohf-scorecard sim --suite fast

# Core canonical suite (12 scenarios, ~26 s — default)
ohf-scorecard sim --suite core

# Hardware, propagation & QRM stress suite (6 scenarios, ~20 s)
ohf-scorecard sim --suite stress

# Complete extended suite (all 26 scenarios, ~80 s) with all report formats
ohf-scorecard sim --suite extended \
    --md-out scorecard.md \
    --html-out scorecard.html \
    --json-out scorecard.json
```

To inspect per-burst ACM, HARQ, SNR, EVM, delay spread, and Doppler tracking on any single scenario, pass `--scenario <name> --verbose`:

```bash
ohf-scorecard sim --scenario qsb_deep_fade_survival --verbose
```

Sample per-burst trace output:

```text
=== Burst Trace: qsb_deep_fade_survival ===
  t=  1.41s CONNECT    gear=G2 rv=0 harq=1 estSNR=+15.2dB EVM=-12.8dB tau=0.49ms coh=0.985 fd=0.51Hz
  t=  5.02s DATA_BURST gear=G3 rv=0 harq=1 estSNR=+14.9dB EVM=-12.1dB tau=0.51ms coh=0.982 fd=0.56Hz
  ...
```

---

## 4. Grading Real On-Air QSOs from `ohf-gui` Diagnostic Bundles

You do **not** need to hand-edit JSONL logs to grade an on-air QSO. `ohf-scorecard score` and `ohf-scorecard twin` accept the standard **`ohf-report-*.zip`** diagnostics bundle exported directly from `ohf-gui` (as well as raw `ohf_session_*.jsonl` files).

### Step 1 — Export `ohf-report-*.zip` After Your QSO

In `ohf-gui`, complete your QSO (file transfer, chat, or Winlink session), then click **Export Diagnostics** (in the **Tools / Diagnostics** panel). This writes an `ohf-report-YYYYMMDD_HHMMSSZ.zip` file containing:
- `logs/ohf_session_*.jsonl` — Timestamped UTC burst events (including v0.5.0 P0 channel metrics: `h_profile_db`, `doppler_hz`, `delay_spread_ms`, `evm_db`, `blanked_frac`, `noise_var`).
- `report.json` — Your configured station callsign, Maidenhead grid locator, rig model, and band/power hints.

For the richest analysis, ask your QSO partner to export their `ohf-report-*.zip` too.

### Step 2 — Grade a Paired Two-Station QSO (Recommended)

Pass the file sender's bundle as `--log-a` and the receiver's bundle as `--log-b`:

```bash
ohf-scorecard score \
    --log-a ohf-report-NT7S.zip \
    --log-b ohf-report-W7AW.zip \
    --name "20m_NT7S_W7AW_14105" \
    --html-out qso_scorecard.html \
    --json-out qso_scorecard.json
```

What `ohf-scorecard` does automatically when handed `.zip` bundles:
1. Picks the newest traffic-bearing `logs/ohf_session_*.jsonl` inside each archive (skipping `logs/ohfd_decodes_*.jsonl` and empty startup-only logs).
2. Reads both `report.json` files to auto-synthesize `QsoMetadata` (Maidenhead grids, dial frequency from the session log, and power hints) if you didn't pass `--meta`.
3. Aligns both stations' bursts in UTC, computes the 4-rung Gap-to-Capacity scorecard from the receiver's observed `h_profile_db`, `snr_db`, `evm_db`, `delay_spread_ms`, and `doppler_hz`, and prints the built-in offline ITU-R P.372 / geomagnetic propagation envelope (great-circle distance, midpoint geomagnetic latitude, expected ITU-R F.1487 regime, and 10th/50th/90th percentile SNR bounds).

### Step 3 — Grade a Single-Station Bundle (One-Ended Mode)

If you only have **one** `ohf-report-*.zip` (for example, your QSO partner wasn't logging), omit `--log-b` and pass that station's bundle as `--log-a`:

- **Receiving station's bundle:** scores the forward data bursts that station decoded and infers direction (`<PEER> -> <ME>`).
- **Sending station's bundle (native `ohf-modemd` logs):** automatically reconstructs the peer's RX view from the peer's SACK SNR/EVM reports logged in `acm_step` (labeled `<ME> -> <PEER> (SACK)`). Because SACKs do not carry the peer's CIR/delay-spread/Doppler profile, Shannon/PPV ceilings for SACK-synthesized TX grades reflect a flat-channel upper bound at the peer's reported SNR/EVM. Python daemon logs do not emit `acm_step` records, so Python sender-only logs are still refused with an error asking for the receiver's log.
- **Multi-QSO & bidirectional logs:** `ohf-scorecard score` automatically splits multi-QSO daemon logs on session boundaries (`--no-split` disables splitting), emits both `_tx` and `_rx` rows for bidirectional sessions where each side transfers ≥ 500 B, emits an isolated `_file` row when a QSO mixes interactive chat (`stream_id = 1`) with a bulk file transfer (`stream_id = 2`), and excludes silent operator pauses longer than 30 s (`--max-idle-gap <sec>`, or `0` to include all idle time) while keeping real HARQ/timeout stalls fully counted.
- **JSON output:** `score --json-out` always writes a JSON array (`Vec<OnAirGradeReport>`), matching `sim --json-out`.

```bash
ohf-scorecard score \
    --log-a ohf-report-NT7S.zip \
    --meta qso_meta.toml \
    --swpc swpc_snapshot.json \
    --html-out qso_single.html
```

### Adding Station Metadata, Live Space Weather, and Optional VOACAP

For full propagation-envelope accuracy (exact ERP, antenna gain, local noise floor, and live geomagnetic conditions), pass `--meta` and `--swpc` (and optionally `--voacap` if `voacapl` is installed on your `PATH`):

```bash
ohf-scorecard score \
    --log-a ohf-report-NT7S.zip \
    --log-b ohf-report-W7AW.zip \
    --meta qso_meta.toml \
    --swpc swpc_snapshot.json \
    --voacap \
    --html-out qso_full.html
```

Example `qso_meta.toml` (also auto-generated by `scripts/capture_field_trial.py`):

```toml
grid_a = "CN85ic"
grid_b = "CN87uq"
freq_mhz = 14.105000
tx_power_a_w = 50.00
tx_power_b_w = 100.00
ant_gain_a_dbi = 0.00
ant_gain_b_dbi = 2.15
rx_noise_env = "rural"      # quiet_rural | rural | residential | city
utc_hour = 21.50
ptt_turnaround_sec = 0.300
```

> **About `--voacap`:** `voacapl` is strictly optional and **never bundled** with `open-hf-2800` (avoiding Fortran runtime / data-file packaging bloat and keeping offline operation self-contained). Remember that VOACAP predicts **monthly-median climatology**, not minute-by-minute geomagnetic storms or sporadic-E openings — always compare your on-air throughput primarily against the **instantaneous 4-rung ceiling** derived from your actual received bursts.

### Step 4 — Run a Digital Twin Replay (`ohf-scorecard twin`)

To test whether your real-world QSO behaved as HF physics predicts — or whether a hidden rig/soundcard issue dragged it down — run `ohf-scorecard twin`:

```bash
ohf-scorecard twin \
    --log-a ohf-report-NT7S.zip \
    --log-b ohf-report-W7AW.zip \
    --name "20m_NT7S_W7AW" \
    --json-out twin_cmp.json
```

`ohf-scorecard twin` fits a continuous-time Watterson channel (`tau`, `doppler_hz`), empirical SNR(t) QSB trace, PA preset (switching to `OverdrivenAlc` if flat-channel EVM hardware capping was detected), and QRN preset (if `blanked_frac >= 0.005`) from your real log, then replays the same transfer size in virtual time and prints a side-by-side comparison and diagnosis:

- **80%–125% of Digital Twin:** *Excellent agreement — on-air behavior matches simulated HF physics.*
- **< 80% of Digital Twin:** *On-air trailed Digital Twin — investigate rig AGC pumping, narrow SSB passband group delay, soundcard underruns/drops, or unlogged QRM/LBT holds.*
- **> 125% of Digital Twin:** *On-air exceeded Digital Twin — typically due to `zstd` payload compression gain on text/B2F files (the twin sends incompressible bytes) or calmer fading between bursts.*

---

## 5. One-Sided & KiwiSDR WAV Captures (`capture_field_trial.py` + `sound`)

Even without a second operator on the air, you can capture real skywave propagation — either recording your own rig's RX audio during a QSO, or transmitting brief sounding bursts to a **remote KiwiSDR / WebSDR** a few hundred kilometers away.

### Recording with `scripts/capture_field_trial.py`

`scripts/capture_field_trial.py` uses **only the Python 3 standard library** (zero extra packages). It records a 16-bit mono PCM WAV (PipeWire, ALSA, KiwiSDR via `kiwirecorder.py`, or wraps an already-downloaded browser WAV), fetches a live NOAA SWPC space-weather snapshot (`SFI`, `SSN`, `Kp`, `Dst`), and creates a timestamped trial folder containing `capture.wav`, `swpc_snapshot.json`, `qso_meta.toml`, and `manifest.json`.

**Important receiver settings for valid WAV captures:**
- Mode: **`USB`** / **`USB-DATA`**, passband **≥ 2.8 kHz** (e.g., `100–2900 Hz` or `0–3000 Hz`).
- Turn **OFF** Noise Blanker (NB), Noise Reduction (NR), Auto-Notch (ANF), and speech processing.
- Use **`AGC-SLOW`** (or manual RF gain with no clipping).
- Keep audio format uncompressed **16-bit PCM WAV** (`48 kHz` local or `12 kHz` KiwiSDR; `ohf-scorecard sound` reads any standard sample rate and resamples cleanly to 19.2 kHz baseband).

```bash
# 1. List local PipeWire / ALSA capture devices
python3 scripts/capture_field_trial.py --list-sources

# 2. Record 90 s of local RX audio alongside ohf-modemd on PipeWire (Ctrl-C stops early cleanly)
python3 scripts/capture_field_trial.py \
    --source pipewire --device alsa_input.usb-BurrBrown_from_Texas_Instruments_USB_AUDIO_CODEC-00.mono-fallback \
    --freq-mhz 14.105 --grid-a CN85ic --grid-b CN87uq --duration 90

# 3. Wrap a WAV downloaded from a KiwiSDR / WebSDR browser tab or IC-705 SD card
python3 scripts/capture_field_trial.py \
    --source import --wav ~/Downloads/kiwi_7088_usb.wav \
    --freq-mhz 7.088 --grid-a CN85ic --grid-b DN06 --power-a 50

# 4. Solo skywave sounding to a remote KiwiSDR (requires explicit --confirm-tx safety gate)
python3 scripts/capture_field_trial.py \
    --source kiwisdr --kiwi-host mykiwi.example.com:8073 \
    --freq-mhz 7.088 --grid-a CN85ic --grid-b DN06 --power-a 50 --duration 45 \
    --sound-via-api 127.0.0.1:7355 --callsign NT7S --confirm-tx
```

### Extracting and Replaying an Empirical Channel Trace (`ohf-scorecard sound`)

Once you have a WAV file containing `open-hf-2800` bursts (even just 2–3 CQ/CONNECT bursts or a partial QSO):

```bash
# Extract complex CIR snapshots h(t, tau), delay/Doppler spread, and off-burst noise pool
ohf-scorecard sound \
    --wav field_trials/20261210_211500Z_7.088MHz/capture.wav \
    --mode wide \
    --out empirical_trace.json

# Replay a full two-station QSO over that exact recorded ionospheric channel and noise floor
ohf-scorecard sim \
    --scenario itur_moderate_20db \
    --empirical empirical_trace.json \
    --html-out empirical_replay.html
```

*(For 500 Hz `OHF500` captures, pass `--mode narrow`. If your receiver dial was tuned slightly off-center, `--carrier-hz` defaults to `1500.0` Hz and `--max-cfo-hz` defaults to `250.0` Hz.)*

---

## 6. Reading the Scorecard & Fixing Bottlenecks

Open the generated `.html` file in any browser to see an interactive SVG waterfall chart breaking down each scenario (or on-air QSO) from **Rung 1 (Shannon)** down to **Rung 4 (Actual L2)**, with color-coded loss segments:

| Loss Segment / Bottleneck | Meaning | What to Check or Adjust |
| :--- | :--- | :--- |
| **`near-optimal L2 control loop`** (`η_GenieL2 >= 80%`) | The link engine and radio are operating close to the waveform's practical half-duplex ceiling. | Nothing is broken! Further gains require more ERP, better antenna/path, or lower local noise floor. |
| **`TX PA/ALC linearity ceiling`** (`flat-channel EVM ≥ 3.5 dB worse than SNR`) | Your transmitter (or the peer's) is compressing/clipping in ALC or PA saturation, capping EVM around −18 to −20 dB and locking out `G5`–`G7`. | Back off TX audio gain / rig drive until **zero ALC deflection** (see [08-operator-setup-guide.md](08-operator-setup-guide.md) and `tx_check` in `ohf-gui`). |
| **`ACM upshift lag / conservative gear cap`** | The modem stayed one or more gears below the instantaneous oracle gear (often during rapid QSB, asymmetric links, or high Doppler). | Normal during rapid fades; if it happens on a strong steady link, check `ohf-scorecard sim --verbose` or inspect `h_profile_db` for a **narrow rig IF filter** (< 2.8 kHz) rolling off band edges. |
| **`HARQ repair & burst retry overhead`** | Significant air time went to Type-II IR-HARQ `RV1`–`RV3` repairs or failed `RV0` bursts. | Expected on ITU-R Disturbed or summer QRN channels; if seen on a quiet high-SNR channel, suspect in-band QRM or impulsive noise (ensure rig NB is OFF so `open-hf-2800`'s adaptive blanker handles it cleanly). |
| **`ACK timeout & lost SACK dead air`** | One side timed out waiting for a `SACK` (common on asymmetric QRP-vs-100W paths, sub-0 dB deep fades, or >4.6 ms extreme long-path echoes). | Check reverse-path SNR and antenna symmetry; on extreme >4.5 ms multi-hop paths, `G0` survival fallback is expected. |
| **`LBT busy holds & station ID air time`** | The modem politely deferred to an occupied frequency (LBT) or paused for § 97.119 CW/L2 station ID. | Healthy regulatory/courtesy behavior — not a modem defect. |

---

## 7. Quick Reference: CLI Subcommands

| Command | Purpose | Key Options |
| :--- | :--- | :--- |
| `ohf-scorecard sim` | Virtual-time two-station HF QSO simulation | `--suite fast\|core\|stress\|extended`, `--scenario <name>`, `--empirical <trace.json>`, `--verbose`, `--md-out`, `--html-out`, `--json-out` |
| `ohf-scorecard score` | Grade on-air QSO(s) from `.zip` bundles or `.jsonl` logs | `--log-a <zip\|jsonl>`, `--log-b <zip\|jsonl>`, `--meta <toml>`, `--swpc <json>`, `--voacap`, `--name <label>`, `--no-split`, `--max-idle-gap <sec>`, `--html-out`, `--json-out` (JSON array) |
| `ohf-scorecard twin` | Fit a Digital Twin channel from on-air logs and replay it | `--log-a <zip\|jsonl>`, `--log-b <zip\|jsonl>`, `--meta <toml>`, `--name <label>`, `--seed <u64>`, `--json-out` |
| `ohf-scorecard sound` | Passive ZC-UW channel sounding from a 16-bit PCM WAV | `--wav <file.wav>`, `--mode wide\|narrow`, `--carrier-hz <hz>`, `--max-cfo-hz <hz>`, `--out <trace.json>` |
