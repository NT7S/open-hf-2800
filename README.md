# open-hf-2800

**An open-source (MIT), cross-platform HF data modem built from scratch for the FCC's 2.8 kHz bandwidth limit** — delivering up to **10.5 kbps PHY burst** (~6.5–7.5 kbps sustained L2) on ordinary 100 W Class AB SSB transceivers, down to **80 bps** weak-signal and **500 Hz** narrowband modes, with **zero UTC/NTP clock sync** required.

> **Try it in your browser first:** Watch and listen to `UW-SC-FDE` vs. `W-OFDM` through a 100 W Class AB amplifier, HF multipath fading, and lightning QRN in the live **[Interactive DSP Sandbox](https://nt7s.github.io/open-hf-2800/)**.
>
> **Looking for on-air beta testers (`v0.5.0-beta.1` — Native Rust Core):**
> - **Prebuilt packages (Windows x64, Linux `.deb`/`.AppImage`/`.tar.gz`, Arch/Omarchy `.pkg.tar.zst`, Raspberry Pi ARM64, macOS Apple Silicon `.dmg`):** Download directly from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)** — no Python, NumPy, or Rust toolchain needed!
> - **Build from source / developers:** Jump to [Quick Start](#quick-start--install-from-source-linux--macos--developers) or the **[Desktop GUI Operator Guide](docs/16-gui-operator-guide.md)**.

![open-hf-2800 native desktop GUI with 120 Hz GPU waterfall, 16-APSK constellation, and Chat & Files](docs/images/gui_01_overview_chat_files.png)

---

## Why `open-hf-2800`?

When the FCC lifted the 300-baud HF symbol-rate cap in January 2024 and replaced it with a **2.8 kHz bandwidth limit** (47 CFR § 97.307(f)(3)), high-speed HF data became legal on standard SSB rigs—yet the practical default for 5–10 kbps HF chat, file transfer, and Winlink email remained closed-source, proprietary, Windows-only software.

`open-hf-2800` is a fully open, documented (§ 97.309(a)(4)) alternative engineered around real amateur RF hardware:

- **Single-Carrier `UW-SC-FDE` + APSK instead of OFDM:** Multi-carrier OFDM has high Peak-to-Average Power Ratio (PAPR), forcing a stock Class AB SSB amplifier to back way down or splatter outside 2.8 kHz. Unique-Word Single-Carrier Frequency-Domain Equalization (`UW-SC-FDE`) with concentric **APSK** constellations keeps PAPR low (~2× more clean average RF watts on a 100 W Class AB rig) while still equalizing HF multipath notches in the frequency domain—plus kurtosis-gated QRN blanking and automatic blind 50/60 Hz mains-hum cancellation.
- **Closed-Loop Adaptive Gearbox + Type-II IR-HARQ:** Frozen QC-LDPC codes with incremental redundancy smoothly shift from **`G7` (10,500 bps PHY burst, 128-APSK)** down to **`G0` (80 bps in 500 Hz)** below the noise floor, plus three higher-speed 500 Hz narrowband gears (**`N1`–`N3`**, 240–720 bps) for 30 m, crowded bands, and § 97.221(c)(2) automatic control. Multi-subframe `DATA_BURST` aggregation (L2 Wire v2 `0x32`) sustains **~60–75% of PHY burst rate** on bulk transfers.
- **Built for Real Ham Workflows (Linux, macOS, Windows):**
  - **`ohf-gui` (Native Rust + `egui`/`wgpu` Desktop Client):** High-refresh **30–144 Hz GPU waterfall & spectrum scope**, live equalized constellation, `tx_check` traffic-light HUD, first-run Setup & Zero-ALC Calibration wizard, Chat & Resumable Files (with native file picker and double-click inbox), **Auto-CQ with safety timeout timer** (LBT busy deferral + auto-stop on reply/connect), **Template-Based ASCII QSL Card Studio** (auto-filled live from modem telemetry, custom drop-in `.txt`/`.qsl` templates + `AGENT_INSTRUCTIONS.md` for AI-designed cards, sent straight over HF Stream `#2`), 4-slot Rapid QSO / ADIF logging, Winlink/Pat bridge toggle, and `--profile <name>` multi-rig support—auto-launching and supervising `ohf-modemd` with zero terminal commands.
  - **`ohf-modemd` (Native Rust Modem Daemon):** Compiled zero-runtime-dependency background daemon (`cpal` native audio + `flrig`/`rigctld`/CI-V/Kenwood/RTS/DTR/VOX), mode-independent `fix11` listen-before-talk busy detector, `--unattended` Part 97 subband enforcement, `:7351` `OHFT` binary waterfall telemetry, `:8100` KISS-over-TCP, and a built-in **VARA-HF-compatible TCP TNC shim (`8300`/`8301`)** for **Pat / Winlink P2P** email (100% over-the-air compatible with the reference Python `ohf-daemon`).
  - **`ohf-chat`, `ohf-file`, `ohf-qso` & `ohf_qsl.py` (CLI clients):** Lightweight terminal clients for SSH/headless rigs, interactive UTF-8 chat (`URGENT` Stream `#1`), resumable SHA-256 file transfer, 4-slot async POTA/SOTA/contest QSOs, and template-based live ASCII QSL card generation/transmission.

---

## Bench-Verified Part 97 RF Compliance

Before inviting stations on the air, `open-hf-2800` was measured on real transceivers (**IC-7300** and **IC-705** into a dummy load via a 20 dB coupler, 40 dB of pads, a Rigol DSA815, and a stepped AGC-off IC-705 direct-sampling receiver out to ±30 kHz). Every rule citation, raw measurement table, and reproduction script is in **[docs/14-part97-spectrum-compliance.md](docs/14-part97-spectrum-compliance.md)** and **[docs/13-spectrum-results.md](docs/13-spectrum-results.md)**:

- **26 dB bandwidth (§ 97.3(a)(8) / § 97.307(f)(3)):** Ideal wide gears (`G1`–`G7`) are 2,585–2,603 Hz. Measured on real RF across **160 m, 80 m, 40 m, 20 m, and 10 m**: **2,631–2,696 Hz** on the IC-7300 and **2,592–2,593 Hz** on the IC-705 (limit: **2,800 Hz**). Narrow gears on the IC-7300 measured **446 Hz (`G0`)** and **450–454 Hz (`N3`)** at 45–100 W PEP (limit: **500 Hz**).
- **Far-out emissions & § 97.307(d) spurious domain:** At **±10 kHz** (start of the ITU-R SM.1539 spurious domain), IC-7300 `G4` drops to **−101 to −107 dBc/Hz** with worst discrete peak **−78.7 dBc** at 100 W (**−82.9 dBc** at 45 W) against the **−43 dBc** limit. Total power beyond ±5 kHz is ≤0.0034%, adding only **1–2 Hz** to the full-span 26 dB bandwidth. Harmonics on 80 m, 20 m, and 10 m are all **≥56 dB down**.
- **Built-in transmitter self-check (`tx_check`):** On real HF rigs, your transmitter's amplifier linearity—not the waveform—decides bandwidth margin. Because distortion that splatters outside the channel also adds Error Vector Magnitude (EVM) inside it, peers return your EVM in every `SACK`. Run `/status` in `ohf-chat`: a peer report of **−26 dB EVM or better** proves your transmitter is inside 2.8 kHz with margin, with no spectrum analyzer required.

---

## Prebuilt Downloads (Windows, Linux, Arch/Omarchy, Raspberry Pi, macOS)

Download the latest release from **[GitHub Releases](https://github.com/NT7S/open-hf-2800/releases)** — no Python, NumPy, or Rust installation required:

- **Windows 10/11 (x64):** `open-hf-2800-<version>-windows-x64-setup.exe` (per-user installer, no admin required, upgrades cleanly over `v0.4.x`) or `-portable.zip`. Bundles `ohf-gui.exe`, `ohf-modemd.exe`, and Hamlib 4.7.2 `rigctld.exe`. Unsigned open-source build: click **More info → Run anyway** in SmartScreen. See **[WINDOWS.md](WINDOWS.md)**.
- **Debian / Ubuntu (x86_64) & Raspberry Pi 4/5 (ARM64):** Install the `.deb` with `sudo apt install ./open-hf-2800-<version>-linux-<arch>.deb` (or run the portable `.AppImage` / `.tar.gz`). Includes `ohf-gui`, `ohf-modemd`, desktop entry, and `/usr/lib/systemd/system/ohf-modemd.service` for headless operation (`/etc/open-hf-2800/modemd.env`).
- **Arch Linux / Omarchy (x86_64):** Install the native package with `sudo pacman -U open-hf-2800-*.pkg.tar.zst` (or build locally from [`packaging/arch/PKGBUILD`](packaging/arch/PKGBUILD) with `makepkg -si`).
- **macOS Apple Silicon (ARM64):** Open `open-hf-2800-<version>-macos-arm64.dmg` and drag `open-hf-2800.app` to Applications. Ad-hoc signed: on first run right-click **open-hf-2800.app → Open** (or run `xattr -dr com.apple.quarantine /Applications/open-hf-2800.app`).

### System Requirements (`v0.5.0` Native Rust Core)

Both the desktop GUI (`ohf-gui`) and the Layer 1/Layer 2 DSP modem daemon (`ohf-modemd`) are compiled native Rust binaries:

- **Desktop / Field Laptops (Windows, Linux, macOS):** Any 64-bit x86_64 or ARM64 machine with 2+ GB RAM; hardware GPU (DirectX 12 / Vulkan / Metal) or software renderer at 30 Hz waterfall.
- **Single-Board Computers (Raspberry Pi 4 / 5, Linux ARM64):** Supported natively via the `.deb` and `.tar.gz` ARM64 builds, including headless `systemd` daemon operation (set your callsign and hardware audio devices in `/etc/open-hf-2800/modemd.env`, then `sudo systemctl enable --now ohf-modemd`; see [Standalone / Headless TNC Mode](#3-standalone--headless-tnc-mode-pat-winlink-express-bpq32-kiss)). Not yet field-tested on real Pi hardware for this beta; reports welcome.

---

## Quick Start — Build from Source (Linux / macOS / Developers)

### 1. Build & Launch Native Rust `ohf-modemd` + `ohf-gui`
Requires the standard [Rust toolchain](https://rustup.rs/) (`cargo` 1.95+; on Debian/Ubuntu install `pkg-config libasound2-dev libudev-dev libxkbcommon-dev libwayland-dev libfontconfig1-dev`; on Arch install `rust pkgconf alsa-lib fontconfig libglvnd libxkbcommon wayland`):

```bash
git clone https://github.com/NT7S/open-hf-2800.git
cd open-hf-2800/native
cargo build --release --locked -p ohf-gui -p ohf-modemd
cd ..

# Launch GUI (auto-discovers sibling native/target/release/ohf-modemd):
./native/target/release/ohf-gui          # Windows: .\native\target\release\ohf-gui.exe

# Optional second rig / profile window (independent config, inbox & logs):
./native/target/release/ohf-gui --profile ic705
```

### 2. Optional Python Reference CLI Tools (`ohf-chat`, `ohf-file`, `ohf-qso`, `ohf-daemon`)
Requires **Python 3.10+** (prebuilt binary wheels for `numpy`, `sounddevice`, and `pyserial`):

```bash
python -m venv .venv
source .venv/bin/activate   # Windows PowerShell: .\.venv\Scripts\Activate.ps1
pip install -e .
```

### 3. Standalone / Headless TNC Mode (Pat, Winlink Express, BPQ32, KISS)
`ohf-modemd` (or the Python reference `ohf-daemon`, which takes the same flags) is decoupled from `ohf-gui` and can run headless as a drop-in soundcard TNC—even when a third-party client owns CAT/PTT (`--ptt vox` emits `PTT ON`/`PTT OFF` over TCP `8300`):
- **TCP `8300` / `8301` (VARA-HF compatible control + binary data):** `MYCALL`, `LISTEN ON|OFF|CQ`, `CONNECT`, `DISCONNECT`, `ABORT`, `BW500`/`BW2300`/`BW2750`, `PING`/`PONG`, `PENDING`/`CANCELPENDING`, `IAMALIVE`, `SN`, `BITRATE`, `BUFFER`, `BUSY`, `PTT ON`/`PTT OFF`.
- **Optional TCP `8100` (KISS-over-TCP):** pass `--kiss-port 8100` (or toggle in the GUI TNC tab) for APRS / AX.25 UI / BPQ32 KISS clients (prefer `:8300/:8301` for connected bulk traffic to avoid double-ARQ).

```bash
ohf-modemd --callsign NT7S --audio-in "USB Audio" --audio-out "USB Audio" --ptt vox --tnc-ctrl-port 8300 --tnc-data-port 8301 --kiss-port 8100
```

**Running `ohf-modemd` as a `systemd` service (Linux / Raspberry Pi):** the `.deb` and Arch packages install `ohf-modemd.service`, configured from `/etc/open-hf-2800/modemd.env`. The service is not enabled on install, and it refuses to start until you set `CALLSIGN` there. It runs as its own system user (in the `audio` and serial groups), outside your desktop login, so it opens the sound card directly through ALSA and **cannot use a desktop PipeWire or PulseAudio session**:
- Pick a hardware device for `AUDIO_IN` / `AUDIO_OUT` (run `ohf-modemd --list-audio` and choose an entry such as `hw:` / `plughw:` for your USB codec), not `default` or `pipewire`.
- On a machine that also runs a desktop, the desktop's audio server may already hold the USB codec open; stop it from claiming that card (or use a headless install such as Raspberry Pi OS Lite).
- Then run `sudo systemctl enable --now ohf-modemd` and watch `journalctl -u ohf-modemd -f`.

- **Full GUI walkthrough (setup, waterfall/constellation, Chat & Files, Auto-CQ, QSL Studio, 4-Slot Rapid QSO, Winlink/Pat & KISS bridges & QSO playbooks):** **[docs/16-gui-operator-guide.md](docs/16-gui-operator-guide.md)**
- **Custom ASCII QSL templates & AI agent design guide:** **[docs/17-qsl-templates-and-agent-guide.md](docs/17-qsl-templates-and-agent-guide.md)**
- **Transceiver checklist, CLI usage & Pat P2P reference:** **[docs/08-operator-setup-guide.md](docs/08-operator-setup-guide.md)**

- **Suggested USB-D trial frequencies:** 40 m `7.088 MHz`, 20 m `14.115 MHz`, 10 m `28.110 MHz` (or 30 m `10.133 MHz` with 500 Hz Narrow Only).
- **Alpha/beta-tester feedback:** In `ohf-gui`, click **`Report`** (top-right) → **`Export Diagnostics .zip`** and either click **`Open GitHub Issue`** or **`Email Report`** (`milldrum@gmail.com` with `[open-hf-2800]` in the subject if you don't have a GitHub account). CLI users: pass `--log-dir ./ohf_logs --save-failed-wavs`. Reports from **Yaesu, Kenwood, Elecraft, FlexRadio, and Hermes-Lite 2 / ANAN (PureSignal DPD)** across Windows, macOS, and Linux are especially helpful!

---

## Interactive Browser DSP Sandbox

Try the live demo at **[nt7s.github.io/open-hf-2800](https://nt7s.github.io/open-hf-2800/)** (or open [`sandbox/hf_modulation_sandbox.html`](sandbox/hf_modulation_sandbox.html) locally) to explore:
- Real-time RF spectrum against the **2.8 kHz / 500 Hz Part 97 26 dB bandwidth** (the −43 dBc line is a stricter illustrative design target; see [docs/14](docs/14-part97-spectrum-compliance.md))
- Head-to-head **UW-SC-FDE (APSK)** vs. **W-OFDM (QAM)** through the same 100 W Class AB PA or Tier 2 SDR + DPD
- Full L1 v2 gearset (**`G0`–`G7`** up to 128-APSK + **`N1`–`N3`** 400 Bd 500 Hz narrow gears), Watterson multipath/Doppler notches, lightning QRN blanking, Turbo-FDE equalization, and Auto-Gearbox fallback
- Live **Web Audio USB/SSB audio synthesis** (1.5 kHz passband, AGC-Slow, S-meter, RX 2.8 kHz / RX Wideband splatter / TX Post-PA monitor taps, and A/B auditioning)

---

## Repository Layout

```text
open-hf-2800/
├── README.md
├── WINDOWS.md                           # Standalone Windows 10/11 x64 installer, audio/ALC, CAT/PTT & troubleshooting guide
├── pyproject.toml                       # `pip install` entry points: ohf-daemon, ohf-chat, ohf-file, ohf-qso
├── requirements.txt                     # Prebuilt wheel deps (`numpy`, `sounddevice`, `pyserial`)
├── packaging/
│   └── windows/                         # Standalone Windows x64 build scripts (PyInstaller, Hamlib 4.7.2, Inno Setup 6, smoke tests)
├── docs/
│   ├── 01-regulatory-envelope.md        # Current FCC Part 97 constraints (post-Jan 2024)
│   ├── 02-architecture-plan.md          # PHY/MAC design, hardware tiers, and phased roadmap
│   ├── 03-dsp-primer.md                 # Plain-English RF & DSP concept reference
│   ├── 04-design-rationale.md           # Detailed design choices, trade-offs & discarded alternatives
│   ├── 05-average-ham-primer.md         # Approachable guide for the everyday ham operator
│   ├── 06-upper-layers-and-networking.md # L2 Link API, Native Streams, Split-TCP IP & DTN
│   ├── 07-roadmap.md                    # Master roadmap, phases & exit criteria
│   ├── 08-operator-setup-guide.md       # Windows/Linux/macOS setup, rig checklist, Pat P2P & HF frequencies
│   ├── 09-wave2-fixes.md                # Wave 2 L2 reliability & HARQ/fade review notes
│   ├── 10-wave3-fixes.md                # Wave 3 L1 Wire Freeze v2 (narrow fading & 11-char callsigns) notes
│   ├── 11-wave4-fixes.md                # Wave 4 L2 Wire v2 (0x32 DATA_BURST & session_id) notes
│   ├── 12-spectrum-measurement.md       # DSA815 transmit spectrum measurement procedure
│   ├── 13-spectrum-results.md           # IC-7300 & IC-705 multi-band, narrow, far-skirt & EVM bench tables
│   ├── 14-part97-spectrum-compliance.md # Complete Part 97 compliance account, rules quoted & EVM self-check
│   ├── 15-daemon-ipc-and-telemetry.md   # Daemon IPC (:7350 JSON-lines) & high-refresh OHFT (:7351) binary spec
│   ├── 16-gui-operator-guide.md         # Desktop GUI (`ohf-gui`) setup, UI tour & step-by-step QSO playbooks
│   ├── 17-qsl-templates-and-agent-guide.md # Custom ASCII QSL templates (`{{TAG:width}}`) & AI agent design guide
│   ├── images/                          # Annotated `ohf-gui` operator screenshots
│   └── scripts/                         # Reproducible screenshot annotation script
├── native/                              # Phase 4 native Rust workspace (`ohf-proto`, `ohf-app`, `ohf-gui`, core stubs)
│   ├── Cargo.toml                       # Rust workspace manifest
│   ├── build_on_random.sh               # Remote build/test sync helper
│   ├── crates/                          # `ohf-proto`, `ohf-app`, `ohf-gui` (egui+wgpu), `ohf-phy`/`l2`/`rig`/`modemd`
│   └── test_vectors/                    # Frozen Python L1/L2 v2 golden parity vectors (`golden_l1_l2_v2.json`)
├── sandbox/
│   └── hf_modulation_sandbox.html       # Interactive browser baseband DSP & Web Audio simulator
├── sim/
│   ├── README.md                        # Phase 1 quantitative RF/DSP simulation suite & results
│   ├── open_hf_sim/                     # Python/NumPy PHY, PA, Watterson/QRN, OTFS & 2×2 MIMO engine
│   └── tests/                           # Unit & RF physics verification suite
├── bench/
│   ├── README.md                        # Phase 2 bench RF loopback wiring guide & IC-7300 -> IC-705 results
│   ├── ohf_bench.py                     # CLI: 48 kHz USB-DATA WAV & .cf32 I/Q TX/RX/loopback/analyze
│   ├── ic7300_tx.py                     # Linux PipeWire + CI-V PTT helper for Icom bench bursts
│   ├── spectrum_test.py                 # Matched-PEP test WAV generator & 26 dB BW / splatter trace analyzer
│   ├── dsa815_lab.py                    # Rigol DSA815 LAN-controlled multi-band & harmonic sweep driver
│   ├── ic705_far_skirt.py               # Stepped IC-705 direct-sampling RX far-out skirt (±3 to ±30 kHz) tool
│   ├── evm_rx_cal.py                    # Burst-EVM receiver calibration tool (narrow gears & multi-rig)
│   ├── open_hf_bench/                   # Async sync, CFO/SRO tracker, blind hum canceller, L1 v2 framing & modem
│   └── tests/                           # Phase 2 loopback, L1 v2 golden vectors & multipath verification
└── modem/
    ├── README.md                        # Phase 3 live L2 daemon, IR-HARQ, ACM, L2 API & Profile 1 guide
    ├── ohf_daemon.py                    # Live Layer 2 modem daemon (sounddevice/PipeWire/UDP + 4-slot 500 Hz RX)
    ├── ohf_chat.py                      # Profile 1: Interactive UTF-8/emoji HF chat (URGENT Stream #1 + CQ)
    ├── ohf_file.py                      # Profile 1: Resumable chunked file transfer (Stream #2 + SHA-256)
    ├── ohf_qso.py                       # Profile 1: Async rapid QSO / POTA / SOTA / Contest client + ADIF logger
    ├── ohf_qsl.py                       # Live-filled ASCII QSL card generator & Stream #2 HF sender (`--template`)
    ├── open_hf_l2/                      # IR-HARQ, Wide+Narrow ACM, L2 v2 engine, tx_check, TCP API & Winlink shim
    └── tests/                           # Phase 3, Wave 1–4, QSO/APRS/Beacon, busy detector & tx_check suites
```
