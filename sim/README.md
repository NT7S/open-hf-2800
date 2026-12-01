# Phase 1 Simulation Suite (Planned)

This directory will hold reproducible Python/NumPy/SciPy (or Rust/C++ on a build host) simulation scripts for quantitative benchmarking of `open-hf-2800`.

> **Machine note:** Heavy builds/compiles belong on `random` (not `ghostwheel`). Pure-Python/NumPy exploration scripts can be authored here and executed on the appropriate host.

## Planned Benchmarks

1. **Channel Suite:** ITU-R F.1487 Watterson channels (Quiet, Moderate, Disturbed, NVIS/High-Latitude) + Middleton Class A impulsive QRN.
2. **Transceiver Realism:** Rapp SSPA nonlinearity (Class AB vs. DPD), ACPR measured strictly outside the 2.8 kHz Part 97 mask (targeting −43 dBc spurious compliance), and SSB filter group delay.
3. **Head-to-Head Curves:** Net coded goodput (bps) vs. PEP-referenced SNR (−12 to +30 dB) comparing:
   - `UW-SC-FDE` (APSK + Turbo-FDE)
   - `W-OFDM` (QAM + 1-tap MMSE)
   - `OTFS` (Delay-Doppler equalizer)
   - `2×2 Dual-Pol MIMO` (SDR Tier 2)
