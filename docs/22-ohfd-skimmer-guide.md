# Headless OHFD Skimmer & Virtual Monitor Guide (`ohfd-decode`)

`ohfd-decode` is a standalone, zero-soundcard, zero-GUI Rust binary for monitoring **OHFD30**, **OHFD60**, and **OHFD120** weak-signal beacons and telemetry. It reads audio from **stdin**, **UDP / RTP** (including IPv4 multicast), or offline **WAV** files, emits canonical JSONL decode records to `stdout`, and optionally reports spots and monitor heartbeats to **PSKReporter**, **APRS-IS**, **SondeHub Amateur**, and the public **OHFD Skimmer Directory** (`https://ohfd.org`).

Prebuilt `ohfd-decode` binaries are included in the official Linux (`.tar.gz`, `.deb`, `.AppImage`), Arch (`.pkg.tar.zst`), macOS (`.app`/`.dmg`/`.tar.gz`), and Windows (`.zip`/installer) release bundles.

---

## Default OHFD Calling Frequencies (USB-DATA)

The OHFD sub-band occupies **2500–2700 Hz** (center **2600 Hz**) in the USB passband, clear of the four 500 Hz narrow QSO slots.

| Band | Narrow + OHFD Dial (USB) | OHFD Center RF |
| :--- | :--- | :--- |
| 160 m | `1.8500 MHz` | `1.8526 MHz` |
| 80 m | `3.5850 MHz` | `3.5876 MHz` |
| 60 m | `5.3540 MHz` (global) / `5.3465`, `5.3715` (US) | `+2.6 kHz` |
| 40 m | `7.0440 MHz` | `7.0466 MHz` |
| 30 m | `10.1450 MHz` | `10.1476 MHz` |
| 20 m | `14.0850 MHz` | `14.0876 MHz` |
| 17 m | `18.1062 MHz` | `18.1088 MHz` |
| 15 m | `21.0850 MHz` | `21.0876 MHz` |
| 12 m | `24.9260 MHz` | `24.9286 MHz` |
| 10 m | `28.1050 MHz` | `28.1076 MHz` |
| 6 m | `50.3350 MHz` | `50.3376 MHz` |
| 4 m (UK) | `70.2750 MHz` | `70.2776 MHz` |

> **Note:** Replace placeholder `N0CALL` / `CN85kc` in the examples below with your own station callsign and Maidenhead grid (`--pskreporter`, `--aprs`, `--sondehub`, and `--directory-url` reject placeholder `N0CALL` at startup).

---

## 1. Quick Offline Test (Decode a `.wav` from the Browser WASM Generator)

```bash
ohfd-decode --wav N0CALL_ohfd30_12000hz.wav --pretty
```

---

## 2. KiwiSDR Virtual Skimmer (`kiwirecorder.py`)

Best run against your **own KiwiSDR (`localhost:8073`)** for 24/7 monitoring, or against a remote KiwiSDR with owner permission during coordinated propagation weekends:

```bash
kiwirecorder.py -s localhost -p 8073 \
  -f 14085.0 -m usb -L 2300 -H 2900 --no_api --nc --raw \
  --stdout | \
ohfd-decode --rate 12000 --format s16le \
  --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --antenna "End-fed half-wave" --rig "KiwiSDR" \
  --pskreporter --pretty --log-dir /var/lib/ohfd/logs
```
*(Note: `--raw` omits the 44-byte WAV header on stdout; without `--raw` those 22 samples are harmlessly discarded during startup warm-up.)*

To also gate decoded OHFD weather/balloon/beacon telemetry to **APRS-IS** and **SondeHub Amateur**, pass your APRS passcode strictly via the environment (never on the command line):

```bash
export OHF_APRS_PASSCODE=12345
kiwirecorder.py -s localhost -p 8073 -f 14085.0 -m usb -L 2300 -H 2900 --stdout | \
ohfd-decode --rate 12000 --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --pskreporter --aprs --sondehub --pretty
```

---

## 3. KA9Q-radio (`radiod`) Multi-Band Broadband Skimmer (RX888 MkII / Airspy HF+)

`ohfd-decode` binds multicast sockets with `SO_REUSEADDR`/`SO_REUSEPORT` on the group address, strips RFC 3550 RTP headers (`--rtp`), ignores muxed RTCP packets, locks onto the audio SSRC (or filter explicitly with `--rtp-ssrc 0x...`), and handles big-endian L16 (`s16be`) natively—so you can run one instance per HF band simultaneously. A dedicated UDP/RTP reader thread drains the socket continuously into a bounded audio queue (`--udp-queue-sec`, default `30` s) with a `1 MiB` default `SO_RCVBUF` request (`--udp-rcvbuf`, `0` to keep the OS default) and logs effective socket sizing plus any RTP sequence/timestamp gaps or queue overruns to `stderr`:

```bash
ohfd-decode --udp 239.1.2.3:5004 --rtp --rate 12000 \
  --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --antenna "RX888 + Active Loop" --rig "RX888 MkII" \
  --pskreporter --sondehub --log-dir /var/lib/ohfd/logs
```

Or pipe via `pcmcat`:

```bash
pcmcat -2 239.1.2.3:5004 | \
ohfd-decode --rate 12000 --format s16le --dial 14.085M --rx-call N0CALL --rx-grid CN85kc --pskreporter
```

---

## 4. OpenWebRX+ / `rtl_fm` / GQRX / SDR++

- **RTL-SDR v4 direct (`rtl_fm`):**
  ```bash
  rtl_fm -M usb -f 14085000 -s 12000 -p 0 - | \
  ohfd-decode --rate 12000 --format s16le --dial 14.085M \
    --rx-call N0CALL --rx-grid CN85kc --pskreporter --pretty
  ```
- **GQRX / SDR++ UDP Audio (`127.0.0.1:7355`, 48 kHz `s16le`):**
  ```bash
  ohfd-decode --udp 127.0.0.1:7355 --rate 48000 --format s16le \
    --dial 14.085M --rx-call N0CALL --rx-grid CN85kc --pskreporter --pretty
  ```
- **Pre-decimated 800 Hz complex IQ captures (`ohf-modemd` `ohfd_debug/*.cf32`):**
  ```bash
  ohfd-decode --rate 800 --format cf32 --pretty < capture.cf32
  ```

---

## 5. Opt-In Reporting to the Public OHFD Skimmer Directory (`ohfd.org`)

Both `ohfd-decode` and `ohf-modemd` can optionally list your monitoring station as **online** on [ohfd.org](https://ohfd.org) (sending a lightweight heartbeat every 10 minutes) and forward decoded OHFD spots and telemetry (including Sub-Milliwatt Club entries). Directory reporting is **disabled by default** and only runs when you explicitly pass `--directory-url`:

```bash
kiwirecorder.py -s localhost -p 8073 -f 14085.0 -m usb -L 2300 -H 2900 --no_api --nc --raw --stdout | \
ohfd-decode --rate 12000 --format s16le \
  --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --antenna "End-fed half-wave" --rig "KiwiSDR" \
  --pskreporter --directory-url https://ohfd.org \
  --directory-web-url https://your-websdr.example/ --pretty
```

The same flags work on `ohf-modemd` (or check **OHFD Directory (ohfd.org)** under Setup → *iGate / Fan-Out* in `ohf-gui`, or toggle it in `ohf-tui` Setup / `/igate directory on`):

```bash
ohf-modemd --callsign N0CALL --grid CN85kc --pskreporter-rig "IC-7300" --pskreporter-antenna "EFHW" \
  --pskreporter --directory-url https://ohfd.org
```

> **Narrow-frequency-only guarantee:** `ohf-modemd` (and `ohf-gui` / `ohf-tui`) only sends `ohfd.org` heartbeats while **Deep-SNR OHFD RX is enabled** *and* your dial is tuned to a canonical OHFD Narrow calling frequency (within ±200 Hz of the band's OHFD RF center, e.g. `14.0850 MHz` on 20 m). When you QSY to a Wide calling frequency (`14.1450 MHz`), FT8, SSB, or another non-OHFD frequency, directory heartbeats automatically pause so `ohfd.org` never shows you as monitoring OHFD when you aren't.

Useful options:
- `--directory-url <URL>` — Base URL of an OHFD skimmer directory (for example `https://ohfd.org`). Requires a real `--rx-call` / `--callsign` and `--dial` (or live CAT dial frequency on `ohf-modemd`).
- `--directory-web-url <URL>` — Optional public WebSDR / KiwiSDR / station page URL displayed in the directory table.
- `--directory-no-spots` — Send monitor heartbeats only (show your station's bands/status on the directory without uploading spots).
- `OHF_DIRECTORY_TOKEN` (environment variable) — Optional soft station-ownership token (sent in the JSON heartbeat body over HTTPS) to claim your callsign against unauthorized overwrites. Never pass tokens on the command line.

---

## 6. Building `ohfd-decode` & the Browser WASM Tool

```bash
# Build standalone ohfd-decode binary (no ALSA/libudev/GUI deps)
cd native && cargo build --release --locked -p ohf-decode

# Rebuild web/ohfd-tx/ohfd_encode.wasm (~6 KB, clang + wasm-ld / rust-lld)
web/ohfd-tx/build_wasm.sh
node web/ohfd-tx/test_wasm.mjs
```
