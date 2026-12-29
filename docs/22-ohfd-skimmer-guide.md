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
  -f 14085.0 -m usb -L 2300 -H 2900 --ncomp --nc | \
ohfd-decode --rate 12000 --format s16le \
  --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --antenna "End-fed half-wave" --rig "KiwiSDR" \
  --pskreporter --pretty --log-dir /var/lib/ohfd/logs
```
*(Note: `--ncomp` disables KiwiSDR's lossy audio compression so weak signals aren't degraded, and `--nc` streams headerless raw `s16le` PCM straight to stdout. You can run one `kiwirecorder.py | ohfd-decode` pipeline per band with the same `--rx-call` — `ohfd.org` automatically merges all active bands into one skimmer entry.)*

To also gate decoded OHFD weather/balloon/beacon telemetry to **APRS-IS** and **SondeHub Amateur** (Schema 1 carries a payload-originated `gps_even_sec` UTC fix timestamp snapped within ±29 s across receivers for clean SondeHub merging, see [#169](https://github.com/NT7S/open-hf-2800/issues/169)), pass your APRS passcode strictly via the environment (never on the command line):

```bash
export OHF_APRS_PASSCODE=12345
kiwirecorder.py -s localhost -p 8073 -f 14085.0 -m usb -L 2300 -H 2900 --ncomp --nc | \
ohfd-decode --rate 12000 --format s16le --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --pskreporter --aprs --sondehub --pretty
```

---

## 3. KA9Q-radio (`radiod`) Multi-Band Broadband Skimmer

### Option A — Native `--ka9q` Multi-Band Mode (Recommended)

With a single `radiod` channel group such as:

```ini
[OHFD_USB]
disable = no
data = ohfd-pcm.local
mode = usb
freq = "7m044000 10m145000 14m085000"
```

`ohfd-decode --ka9q ohfd-pcm.local` resolves the `.local` mDNS multicast group automatically, subscribes to both RTP audio (port `5004`) and `radiod`'s TLV status stream (port `5006`), auto-discovers each SSRC's dial frequency, sample rate, and PCM encoding (`s16le`/`s16be`/`f32le`), and decodes **all bands simultaneously from a single process** (no `--dial`, `--rate`, or `--format` flags to duplicate or mismatch):

```bash
ohfd-decode --ka9q ohfd-pcm.local \
  --rx-call N0CALL --rx-grid CN85kc \
  --antenna "Broadband Monopole" --rig "RX888 MkII" \
  --pskreporter --directory-url https://ohfd.org \
  --pretty --log-dir /var/lib/ohfd/logs
```

*(Pass `--rtp-ssrc 14085` if you only want one specific SSRC from the group, or `--multicast-iface <ip>` on multi-homed hosts where `0.0.0.0` does not pick the multicast NIC. A dedicated RTP reader thread drains the socket into a bounded audio queue sized by `--udp-queue-sec`, default `30` s, with `1 MiB` default `SO_RCVBUF` via `--udp-rcvbuf`.)*

### Option B — Manual `--udp --rtp` or Piping via `pcmrecord`

If you prefer piping one SSRC via Phil Karn's `pcmrecord` (replaces deprecated `pcmcat`):

```bash
pcmrecord --ssrc 14085 --catmode --raw ohfd-pcm.local | \
ohfd-decode --rate 12000 --format s16le --dial 14.085M \
  --rx-call N0CALL --rx-grid CN85kc \
  --antenna "Broadband Monopole" --rig "RX888 MkII" \
  --pskreporter --directory-url https://ohfd.org --pretty
```

Or bind a single RTP multicast stream directly (note `radiod`'s default USB mode emits `s16le`; `--udp` also resolves `.local` hostnames and defaults to port `5004` when `--rtp` is set):

```bash
ohfd-decode --udp ohfd-pcm.local --rtp --rtp-ssrc 14085 --rate 12000 --format s16le \
  --dial 14.085M --rx-call N0CALL --rx-grid CN85kc \
  --antenna "RX888 + Active Loop" --rig "RX888 MkII" \
  --pskreporter --directory-url https://ohfd.org --log-dir /var/lib/ohfd/logs
```

### Example: Skim 40 m and 30 m together, then add 20 m

You can skim several bands at once without dedicating a receiver to each band. If beacons transmit on 40 m and 30 m at the same time, you can copy both and see which paths are open on each band.

The trick is to keep both USB dial frequencies inside one tuner's usable passband. In this example, an RSPduo centered at **8.600 MHz** with **8 MHz** of bandwidth covers both **7.044 MHz** and **10.145 MHz**. KA9Q-radio’s `radiod` tunes a separate USB channel for each band in software and sends each channel’s audio over RTP to its own `ohfd-decode` process.

**1. Set up 40 m and 30 m.** This example assumes Linux with `ohfd-decode`, KA9Q-radio (including the SDRplay driver and USB preset) and the SDRplay API service installed and working. Connect your antenna to the RSPduo's **Tuner 1 SMA** input. Make sure no other program is using the receiver.

Save the following as `duo.conf`, replacing `REPLACE_ME` with your RSPduo's serial number. The hardware `frequency` sets the center of the capture. Each channel's `freq` is the USB dial from the table above. Both channels pass the full 2500–2700 Hz OHFD sub-band as 12 kHz mono audio.

<details>
<summary>duo.conf — RSPduo, 40 m and 30 m</summary>

```ini
[global]
hardware = sdrplay
status = 239.77.0.1
data = 239.77.7.1
iface = lo
ttl = 0
advertise = no
dns = no
sap = no
rtcp = no
blocktime = 0.020
overlap = 5
fft-internal-threads = 1
fft-plan-level = measure

[sdrplay]
device = sdrplay
serial = REPLACE_ME
rspduo-mode = single-tuner
antenna = tuner1-50ohm
frequency = 8600000
samprate = 10000000
bandwidth = 8000
if-agc = yes
bias-t = no

[ohfd30]
mode = usb
freq = 10145000
low = 2200
high = 3000
samprate = 12000
mono = yes
encoding = s16be
data = 239.77.1.30
ttl = 0
advertise = no
dns = no
update = 50

[ohfd40]
mode = usb
freq = 7044000
low = 2200
high = 3000
samprate = 12000
mono = yes
encoding = s16be
data = 239.77.1.40
ttl = 0
advertise = no
dns = no
update = 50
```

</details>

Run these commands in the directory containing `duo.conf`. The multicast groups use the Linux loopback interface so the decoders can run on the same machine:

```bash
sudo ip link set lo multicast on
radiod -v "$PWD/duo.conf"
```

Leave `radiod` running. The commands below report spots to **PSKReporter**, forward eligible telemetry to **SondeHub Amateur** and log decodes by band. Replace `N0CALL`, `CN85kc` and the antenna description with your own details. For local reception only, omit `--pskreporter --sondehub`.

In a **second terminal**, start the 40 m decoder:

```bash
ohfd-decode --udp 239.77.1.40:5004 --rtp --multicast-iface 127.0.0.1 \
  --rate 12000 --format s16be --dial 7044000 \
  --rx-call N0CALL --rx-grid CN85kc --antenna "HF dipole" --rig "RSPduo" \
  --pskreporter --sondehub --pretty --log-dir "$HOME/ohfd/logs/40m"
```

In a **third terminal**, start the 30 m decoder:

```bash
ohfd-decode --udp 239.77.1.30:5004 --rtp --multicast-iface 127.0.0.1 \
  --rate 12000 --format s16be --dial 10145000 \
  --rx-call N0CALL --rx-grid CN85kc --antenna "HF dipole" --rig "RSPduo" \
  --pskreporter --sondehub --pretty --log-dir "$HOME/ohfd/logs/30m"
```

**2. Check both streams.** Look for `locked onto RTP SSRC` in **each** decoder terminal. That confirms packets are arriving even on a quiet band. RTP lock alone doesn’t confirm that an OHFD signal is present. If one decoder stays silent, check that its `--udp` address matches the channel's `data` group on port 5004. If neither locks, check the receiver and preset startup messages in the `radiod` terminal.

**3. Add 20 m (optional).** The 8 MHz capture centered at 8.600 MHz extends up to about **12.600 MHz**, well below the **14.085 MHz** dial on 20 m. You could shift the center to fit all three bands, but the [RSPduo datasheet (p. 2)](https://sdrplay.com/wp-content/uploads/2026/06/RSPduo_Datasheet.pdf#page=2) lists separate **2–12 MHz** and **12–30 MHz** band-pass filters for the coax inputs. That puts 20 m across the filter boundary from 40 m and 30 m, so 20 m may be weak.

In a conducted sweep on Tuner 1 (50 Ω), a fixed `14.087600 MHz` tone was stronger at a center frequency of `12.1 MHz` than at `11.9 MHz` in both directions. The level at `11.9 MHz` was still changing and the IF offset also changed, so the test doesn't establish a fixed filter loss.

This example uses a separate RSP1B centered at **14.0376 MHz** so you can tune 20 m independently and leave the RSPduo on 40 m and 30 m. Feed both receivers from an antenna splitter or use separate antennas. Save `one.conf` alongside `duo.conf` and replace `REPLACE_ME` with the **RSP1B** serial number.

<details>
<summary>one.conf — RSP1B, 20 m</summary>

```ini
[global]
hardware = sdrplay
status = 239.77.0.2
data = 239.77.7.2
iface = lo
ttl = 0
advertise = no
dns = no
sap = no
rtcp = no
blocktime = 0.020
overlap = 5
fft-internal-threads = 1
fft-plan-level = measure

[sdrplay]
device = sdrplay
serial = REPLACE_ME
frequency = 14037600
samprate = 2000000
bandwidth = 200
if-agc = yes
bias-t = no

[ohfd20]
mode = usb
freq = 14085000
low = 2200
high = 3000
samprate = 12000
mono = yes
encoding = s16be
data = 239.77.1.20
ttl = 0
advertise = no
dns = no
update = 50
```

</details>

Start a second `radiod` in a new terminal from the same directory:

```bash
radiod -v "$PWD/one.conf"
```

In another terminal, start the 20 m decoder and check for the same RTP lock message:

```bash
ohfd-decode --udp 239.77.1.20:5004 --rtp --multicast-iface 127.0.0.1 \
  --rate 12000 --format s16be --dial 14085000 \
  --rx-call N0CALL --rx-grid CN85kc --antenna "HF dipole" --rig "RSP1B" \
  --pskreporter --sondehub --pretty --log-dir "$HOME/ohfd/logs/20m"
```

Press **Ctrl+C** in each terminal to stop.

> **Multi-band reporting:** To also list a decoder in the OHFD Skimmer Directory and upload its spots, add `--directory-url https://ohfd.org` (see Section 5). You can use the same `--rx-call` on all three decoders — the directory merges active per-band heartbeats into a single listing and ages a band out after 15 minutes if you stop its process. If you prefer separate listings per receiver or antenna, you can still append a numeric suffix to `--rx-call` (e.g. `-1` for 40 m, `-2` for 30 m and `-3` for 20 m).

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
kiwirecorder.py -s localhost -p 8073 -f 14085.0 -m usb -L 2300 -H 2900 --ncomp --nc | \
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
