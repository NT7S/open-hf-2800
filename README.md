# open-hf-2800

An open-source high-throughput HF data modulation architecture, specification, and simulation lab designed to maximize real-world throughput inside the **2.8 kHz** US amateur HF bandwidth limit, built and bench-tested against FCC Part 97. How compliance is measured, what is still open, and how each operator can confirm their own transmitter is in [docs/14-part97-spectrum-compliance.md](docs/14-part97-spectrum-compliance.md).

## Goals

- **Designed for Part 97 & Open:** The ideal signal's 26 dB bandwidth (§ 97.3(a)(8)) is 2,585–2,603 Hz, inside the 2.8 kHz limit of **47 CFR § 97.307(f)(3)**. On the air the transmitter's own distortion adds to that, so the modem checks it from peer reports (see [docs/14](docs/14-part97-spectrum-compliance.md)) (with a narrow 500 Hz fallback for unattended **§ 97.221(c)(2)** ACDS operation), publicly documented under **§ 97.309(a)(4)**, and no wall-clock UTC sync required.
- **Built for Real Amateur Hardware:** Designed around low-PAPR **Unique-Word Single-Carrier Frequency-Domain Equalization (UW-SC-FDE)** with **APSK** constellations so a stock 100 W Class AB SSB transceiver puts as much clean average power on the air as possible before its distortion widens the signal past 2.8 kHz.
- **Scales with SDR Hardware:** Interoperates seamlessly between **Tier 1** (standard 100 W SSB rig via soundcard/USB audio) and **Tier 2** (direct-sampling SDR with Digital Pre-Distortion, wideband pre-filter QRN blanking, <10 ms PIN-diode QSK, and optional **2×2 Dual-Polarization HF MIMO** within the same 2.8 kHz).
- **Graceful Fallback:** Smoothly downshifts via closed-loop Adaptive Coding & Modulation (ACM) + Incremental Redundancy HARQ (IR-HARQ) from **10+ kbps** on loud, clean HF bands down to **tens of bps** buried below the noise floor.

## Repository Layout

```text
open-hf-2800/
├── README.md
├── docs/
│   ├── 01-regulatory-envelope.md       # Current FCC Part 97 constraints (post-Jan 2024)
│   ├── 02-architecture-plan.md         # PHY/MAC design, hardware tiers, and phased roadmap
│   ├── 03-dsp-primer.md                # Plain-English RF & DSP concept reference
│   ├── 04-design-rationale.md          # Detailed design choices, trade-offs & discarded alternatives
│   ├── 05-average-ham-primer.md        # Approachable guide for the everyday ham operator
│   ├── 06-upper-layers-and-networking.md # L2 Link API, Native Streams, Split-TCP IP & DTN
│   ├── 07-roadmap.md                   # Consolidated master roadmap, phases & exit criteria
│   └── 08-operator-setup-guide.md      # Windows/Linux/macOS ham setup, rig settings & HF frequencies
├── pyproject.toml                  # One-command `pip install` (`ohf-daemon`, `ohf-chat`, `ohf-file`, `ohf-qso`)
├── requirements.txt                # Prebuilt wheel deps (`numpy`, `sounddevice`, `pyserial`)
├── sandbox/
│   └── hf_modulation_sandbox.html  # Interactive browser baseband DSP simulator
├── sim/
│   ├── README.md                   # Phase 1 quantitative RF/DSP simulation suite & results
│   ├── open_hf_sim/                # Modular Python/NumPy PHY, PA, Watterson/QRN & benchmark engine
│   └── tests/                      # Unit & RF physics verification suite
├── bench/
│   ├── README.md                   # Phase 2 bench RF loopback wiring guide & IC-7300 -> IC-705 results (G0-G7)
│   ├── ohf_bench.py                # CLI: 48 kHz USB-DATA WAV & .cf32 I/Q TX/RX/loopback/analyze
│   ├── ic7300_tx.py                # Linux PipeWire + CI-V PTT helper for IC-7300 bench bursts
│   ├── open_hf_bench/              # Async ZC sync, CFO/SRO tracker, blind hum canceller, micro-beacons & modem
│   └── tests/                      # Phase 2 loopback, SSB filter, CFO/SRO, hum & sync Pd/Pfa tests
└── modem/
    ├── README.md                   # Phase 3 live L2 daemon, IR-HARQ, ACM, L2 API & Profile 1 guide
    ├── ohf_daemon.py               # Live Layer 2 modem daemon (sounddevice/PipeWire/UDP + multi-slot 500 Hz RX)
    ├── ohf_chat.py                 # Profile 1: Interactive UTF-8/emoji HF chat (URGENT Stream #1 + CQ datagrams)
    ├── ohf_file.py                 # Profile 1: Resumable chunked file transfer (Stream #2, CBOR + zstd + SHA-256)
    ├── ohf_qso.py                  # Profile 1: Async rapid QSO / POTA / SOTA / Contest client + ADIF logger
    ├── open_hf_l2/                 # IR-HARQ, Wide+Narrow ACM (G0-G7/N1-N3), QSO/APRS/Beacon engine, TCP API & Winlink shim
    └── tests/                      # Phase 3 ARQ/Winlink + N1-N3/Multi-Slot/Micro-Beacon/APRS/UTF-8 test suites
```

## Quick Start — Interactive Sandbox

Try the live browser demo at **[nt7s.github.io/open-hf-2800](https://nt7s.github.io/open-hf-2800/)** (or open [`sandbox/hf_modulation_sandbox.html`](sandbox/hf_modulation_sandbox.html) locally) to experiment with:
- Real-time RF spectrum vs. the **2.8 kHz Part 97 mask** (the sandbox's −43 dBc line is a stricter illustrative target, not the rule for adjacent-channel splatter; see [docs/14](docs/14-part97-spectrum-compliance.md))
- Head-to-head **UW-SC-FDE (APSK)** vs. **W-OFDM (QAM)** through the same 100 W Class AB PA
- Live **Watterson multipath/Doppler** fading notches, **lightning QRN** crashes, **Turbo-FDE** equalization, and **Auto-Gearbox** graceful fallback
- Real-time **Web Audio USB/SSB audio simulation** (1.5 kHz USB passband, AGC-Slow, S-meter, RX 2.8 kHz / RX Wideband splatter / TX Post-PA monitor taps, and Head-to-Head SC-FDE vs. OFDM A/B auditioning)
