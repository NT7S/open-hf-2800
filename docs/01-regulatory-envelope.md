# FCC Part 97 Regulatory Envelope (US HF Data)

This document captures the US Amateur Radio Service (47 CFR Part 97) rules governing `open-hf-2800` as of 2026.

## 1. Bandwidth Limit & Elimination of HF Symbol-Rate Caps

- **Rule:** **47 CFR § 97.307(f)(3)** (updated by FCC 23-93, WT Docket No. 16-239, effective **January 8, 2024**).
- **What changed:** The legacy 300-baud (<28 MHz) and 1,200-baud (10m 28.0–28.3 MHz) symbol-rate limits were eliminated across the HF data bands (160m through 10m; 60m remains channelized at 2.8 kHz under **§ 97.307(f)(14)**; 2200m and 630m have separate provisions).
- **Current cap:** **2.8 kHz maximum authorized bandwidth** for RTTY and data emissions.
- **Architectural impact:** Amateur HF waveforms no longer need multi-carrier OFDM solely to stay under 300 baud per carrier. Single-carrier high-symbol-rate waveforms (~2,000–2,400 baud with tight pulse shaping) are now fully legal on US HF bands.

## 2. Automatically Controlled Digital Stations (ACDS) & Unattended Beacons

- **ACDS Rule:** **47 CFR § 97.221**.
  - **Inside § 97.221(b) subbands** (`3.585–3.600`, `7.100–7.105`, `10.140–10.150`, `14.095–14.0995`, `14.1005–14.112`, `18.105–18.110`, `21.090–21.100`, `24.925–24.930`, `28.120–28.189 MHz`): Automatically controlled stations may use up to **2.8 kHz** data bandwidth.
  - **Outside § 97.221(b) subbands (§ 97.221(c)(2)):** Automatically controlled stations may transmit **only when responding to interrogation** and are capped at **500 Hz bandwidth**.
- **Unattended HF Beacons Rule:** **47 CFR § 97.203(d)**.
  - Automatically controlled HF beacons are authorized **only in `28.200–28.300 MHz`** (10m, ≤ 100 W PEP under § 97.203(c)). On all other HF bands, periodic beaconing must operate under local control.
- **Design response:** `open-hf-2800` includes an integrated **500 Hz narrow ladder (`G0`, `N1`–`N3`; measured 26 dB bandwidth about 440 Hz)**, a hard-locked `--narrow-only` ceiling that clients cannot override, and an explicit `--unattended` enforcement mode that checks live CAT dial frequency, blocks unknown-frequency transmissions, enforces § 97.221(b)/(c)(2) and § 97.203(d), and gates transmission on a mode-independent channel-busy detector (§ 97.101(d)).

## 2a. Emission-Type Subband Separation (Data vs. Phone vs. Image)

- **Rules:** **47 CFR § 97.305(c)**, **§ 97.3(c)(2)** (Data), **§ 97.3(c)(3)** (Image), and **§ 97.3(c)(5)** (Phone).
- **Digital Voice (`StreamID.VOICE`):** Encoded speech (e.g., Codec2 / FreeDV) is a **phone** emission. Outside 160m, 60m channels (§ 97.303(h)), and regional exceptions, § 97.305(c) does **not** authorize phone emissions in the HF RTTY/data segments where `open-hf-2800` normally operates (and 30m has no phone allocation at all). `StreamID.VOICE` is blocked on HF data segments by the L2 regulatory guard.
- **Images (`StreamID.IMAGE`):** Under § 97.3(c)(2), image emissions below 30 MHz qualify as data only at **≤ 500 Hz** bandwidth; wider SSTV/image emissions belong in phone/image subbands. Transferring an ordinary image file (PNG/JPEG/WebP) as a binary data file over `StreamID.FILE` is standard data traffic, whereas any dedicated Digital SSTV mode must respect phone/image subbands or stay ≤ 500 Hz in data segments.

## 3. Public Documentation & No Obscurity

- **Rules:** **47 CFR § 97.309(a)(4)** and **§ 97.113(a)(4)**.
- **Requirement:** Any digital modulation, framing, FEC, and link-layer compression technique must be **publicly documented** and must never use codes or ciphers intended to obscure the meaning of messages.
- **Design response:** All `open-hf-2800` specifications, framing formats, reference implementations, and any optional lossless compression dictionaries (e.g., `zstd`) will be published openly in this repository.

## 4. Spectral Purity & Good Amateur Practice

- **Rules:** **47 CFR § 97.3(a)(8)**, **§ 97.307(a)**, **§ 97.307(b)** and **§ 97.307(d)**.
- **Requirements:**
  - Occupy no more bandwidth than necessary for the information rate and emission type (§ 97.307(a)).
  - Emissions just outside the necessary bandwidth (splatter) must not cause splatter or key-click interference (§ 97.307(b)), and the 26 dB bandwidth that § 97.3(a)(8) defines must stay within 2.8 kHz.
  - Spurious emissions on HF (<30 MHz) must be at least **−43 dB** below mean fundamental power (§ 97.307(d)). Under 47 CFR 2.1(c) and ITU-R SM.1539, adjacent-channel splatter is *out-of-band* emission, not spurious; the spurious domain on HF starts about 10 kHz from the signal's centre.
- **Design response:** Tight Root-Raised-Cosine pulse shaping (α ≈ 0.15) paired with low-PAPR single-carrier APSK minimizes Class AB PA IMD3 spectral regrowth outside the 2.8 kHz mask, and the adaptive gearbox narrows bandwidth automatically under very weak SNR. Because the transmitter's distortion, not the waveform, decides whether the 26 dB bandwidth stays under 2.8 kHz, the modem confirms each station's transmitter from the EVM its peers report. The full account (rules quoted, bench method and results, the self-check, and open items) is [14-part97-spectrum-compliance.md](14-part97-spectrum-compliance.md).

## 5. Station Identification

- **Rule:** **47 CFR § 97.119**.
- **Requirement:** Identify at least every 10 minutes during a communication and at the end of communication using CW, phone, or a specified digital code.
- **Design response:** Reserve explicit ASCII/CW ID framing hooks in the link-layer protocol.

## 6. Spatial / Polarization Diversity (2×2 HF MIMO)

- Part 97 limits **bandwidth** (2.8 kHz) and **transmitter power** (1,500 W PEP, or lower where band-specific limits apply), not independent polarization streams occupying the same 2.8 kHz channel.
- Exploiting ionospheric O-mode / X-mode polarization separation with dual coherent SDR channels and orthogonal antennas remains strictly within the 2.8 kHz emission bandwidth.
