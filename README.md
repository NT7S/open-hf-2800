# open-hf-2800

An open-source, FCC Part 97–compliant high-throughput HF data modulation architecture, specification, and simulation lab designed to maximize real-world throughput inside the **2.8 kHz** US amateur HF bandwidth limit.

## Goals

- **100% Part 97 Legal & Open:** Strictly inside the 2.8 kHz occupied bandwidth limit of **47 CFR § 97.307(f)(3)** (with a narrow 500 Hz fallback for unattended **§ 97.221(c)(2)** ACDS operation), publicly documented under **§ 97.309(a)(4)**, and no wall-clock UTC sync required.
- **Built for Real Amateur Hardware:** Designed around low-PAPR **Unique-Word Single-Carrier Frequency-Domain Equalization (UW-SC-FDE)** with **APSK** constellations so a stock 100 W Class AB SSB transceiver puts maximum clean average power on the air without splattering IMD3 outside 2.8 kHz.
- **Scales with SDR Hardware:** Interoperates seamlessly between **Tier 1** (standard 100 W SSB rig via soundcard/USB audio) and **Tier 2** (direct-sampling SDR with Digital Pre-Distortion, wideband pre-filter QRN blanking, <10 ms PIN-diode QSK, and optional **2×2 Dual-Polarization HF MIMO** within the same 2.8 kHz).
- **Graceful Fallback:** Smoothly downshifts via closed-loop Adaptive Coding & Modulation (ACM) + Incremental Redundancy HARQ (IR-HARQ) from **10+ kbps** on loud, clean HF bands down to **tens of bps** buried below the noise floor.

## Repository Layout

```text
open-hf-2800/
├── README.md
├── docs/
│   ├── 01-regulatory-envelope.md   # Current FCC Part 97 constraints (post-Jan 2024)
│   ├── 02-architecture-plan.md     # PHY/MAC design, hardware tiers, and phased roadmap
│   └── 03-dsp-primer.md            # Plain-English RF & DSP concept reference
├── sandbox/
│   └── hf_modulation_sandbox.html  # Interactive browser baseband DSP simulator
└── sim/
    └── README.md                   # Roadmap for Phase 1 Python/NumPy batch simulations
```

## Quick Start — Interactive Sandbox

Open [`sandbox/hf_modulation_sandbox.html`](sandbox/hf_modulation_sandbox.html) directly in any modern browser to experiment with:
- Real-time RF spectrum vs. the **2.8 kHz Part 97 mask** and **−43 dBc** spurious threshold
- Head-to-head **UW-SC-FDE (APSK)** vs. **W-OFDM (QAM)** through the same 100 W Class AB PA
- Live **Watterson multipath/Doppler** fading notches, **lightning QRN** crashes, **Turbo-FDE** equalization, and **Auto-Gearbox** graceful fallback
