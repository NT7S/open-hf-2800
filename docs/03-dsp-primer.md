# Plain-English RF & DSP Primer

Quick intuitive reference for the modulation, RF, and coding concepts used in `open-hf-2800`.

## PAPR (Peak-to-Average Power Ratio)
An SSB transmitter is rated for **PEP (Peak Envelope Power)** — say 100 W. A constant-amplitude CW tone has a PAPR of 0 dB and transmits a full 100 W average cleanly. A waveform with tall brief spikes (high PAPR, like voice or multi-carrier OFDM) hits the PA's 100 W ceiling on the peaks, forcing you to back average power down to ~20–25 W to avoid flat-topping and splattering IMD across neighboring frequencies. **Lower PAPR = more clean average Watts on the air from the same radio.**

## OFDM vs. Single-Carrier (SC-FDE)
- **OFDM** (Wi-Fi, 4G, VARA HF) splits the 2.7 kHz channel into ~50 narrow, slow subcarriers side by side. When many carriers occasionally line up in phase, they create tall voltage spikes (high PAPR).
- **Single-Carrier** sends *one* fast symbol stream across the channel, keeping amplitude much steadier (low PAPR).
- **FDE (Frequency-Domain Equalization)** lets the single-carrier receiver use fast FFTs on short blocks to invert skywave echoes — giving you OFDM's multipath immunity *without* OFDM's PAPR penalty.

## Multipath & the Unique Word (UW)
Skywave propagation often delivers multiple delayed copies of your signal (e.g., 1-hop and 2-hop F2 paths separated by 1–3 ms). That echo smears symbols together (inter-symbol interference) and carves moving frequency notches across the 2.8 kHz passband.
A **Unique Word** is a short, known calibration pattern (a Zadoff-Chu sequence) embedded every ~50 ms. Measuring how the ionosphere distorted that known pattern gives the receiver a fresh channel snapshot to invert in real time — and doubles as a cyclic prefix separating adjacent data blocks.

## Constellations: PSK, QAM, and APSK
Every symbol is a point on an I/Q (phase & amplitude) plane:
- **$\pi/2$-BPSK** (1 bit/sym) and **QPSK** (2 bits/sym): Nearly constant amplitude, very rugged and PA-friendly.
- **QAM** (e.g., 64-QAM): Square grid of points. Its four corners stick far out in amplitude, raising PAPR and stressing nonlinear PAs.
- **APSK** (Amplitude and Phase-Shift Keying, used in DVB-S2 satellites): Arranges points in **concentric circles** like a dartboard — same bits per symbol as QAM, with lower peak spikes and better geometric efficiency.

## LDPC, Soft Decisions & IR-HARQ
- **LDPC (Low-Density Parity-Check):** Modern near-Shannon-limit error correction (used in FT8, 5G, Wi-Fi, Starlink). Instead of hard `0`/`1` guesses, the demodulator passes confidence scores (**LLRs**) so LDPC can repair heavy noise and fade-notch damage.
- **IR-HARQ (Incremental Redundancy Hybrid ARQ):** When a block fails CRC, the receiver *keeps* the noisy soft samples instead of discarding them and asks only for a small burst of extra parity bits. Combining both smoothly recovers the packet without stalling the link.

## Turbo Equalization (Turbo-FDE)
Instead of running the equalizer once and handing off to the decoder, Turbo-FDE loops them together 2–4 times. High-confidence symbols decoded by LDPC are fed back to the equalizer to subtract residual echo interference from weaker neighboring symbols — like solving a crossword puzzle where confirmed words clarify smudged letters.

## OTFS (Orthogonal Time Frequency Space)
On badly disturbed HF paths (high Doppler flutter + multi-hop echoes), the channel changes rapidly in normal time-frequency space. Viewed in **Echo-Delay vs. Doppler-Shift** space, however, the ionosphere reduces to just 2–3 crisp, nearly stationary points. OTFS maps data directly into that Delay-Doppler grid so severe Doppler becomes resolvable diversity rather than destructive inter-carrier interference.

## Signal Sync vs. Wall-Clock Sync (Why No UTC Sync Is Needed)
Modes like FT8/WSPR require UTC clock sync (±1 s) because they decode non-interactive broadcasts at −20 to −28 dB SNR where continuous blind preamble search is impractical. `open-hf-2800` is **asynchronous (self-synchronizing)**: each burst begins with a short matched-filter preamble detectable down to ~−10 to −12 dB SNR, and each Unique Word continuously tracks symbol timing and soundcard clock drift. No internet, NTP, or GPS wall clock is required.
