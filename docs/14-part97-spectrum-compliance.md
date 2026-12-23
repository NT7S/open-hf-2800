# Part 97 spectrum compliance: the rules, the measurements, and self-confirmation

This document sets out which FCC rules govern the transmitted spectrum of `open-hf-2800`, how the signal was measured
against them, what those measurements do and do not show, and how any station can confirm its own transmitter with the
modem itself. It is meant to be checked: every rule is quoted from its source, every measurement can be repeated with
the scripts in this repository, and the limits of the evidence are stated as plainly as the results.

Measurement details and raw tables are in [docs/13](13-spectrum-results.md); the procedure is in
[docs/12](12-spectrum-measurement.md).

## 1. Summary

| Question | Answer | Evidence |
|---|---|---|
| Does the modem's own signal fit the 2.8 kHz limit? | Yes. Every wide gear (G1–G7) is 2,585–2,603 Hz wide by the § 97.3(a)(8) definition, and every narrow gear (G0, N1–N3) 439–440 Hz, before any transmitter distortion. | Section 4 |
| Does it fit on real radios? | Yes on the two radios measured. An IC-7300 gave 2,631–2,711 Hz for G4 and G7 across 160 m–10 m at 11–100 W peak (2,635–2,707 Hz including the ±5 to ±30 kHz wings), and an IC-705 2,592–2,593 Hz. N3 measured 450–454 Hz and G0 446 Hz on the IC-7300 (limit 500 Hz). | Section 5 |
| Is the margin large? | No. The IC-7300 leaves about 90–170 Hz on wide gears (46–54 Hz on narrow gears). The width on a real radio depends mostly on the radio's own distortion, which is why the modem lets each station confirm its transmitter. | Sections 3 and 5 |
| Are harmonics and far-out spurs within § 97.307(d)? | Yes on the IC-7300: harmonics are 56 dB or more below the fundamental across 80 m, 20 m and 10 m, and emissions beyond ±10 kHz (spurious domain) are −78.7 dBc or lower (limit −43 dB). | Section 5 |
| Can a station confirm its own transmitter? | Yes, for distortion from amplifier nonlinearity: a peer-reported EVM of −26 dB or better proves the bandwidth is inside 2,800 Hz with margin, on any radio. | Section 6 |
| What has not been shown? | Additional radio models (Yaesu, Kenwood, Elecraft, SDR with DPD) to calibrate the EVM pass level across transceivers, and memoryless-clipping worst-case bounds for enabling narrow gears in `tx_check`. | Section 7 |

## 2. The rules

Quoted from 47 CFR as published by Cornell LII (www.law.cornell.edu/cfr/text/47), read December 2026. Cornell's
history for § 97.307 lists amendments through 91 FR 1431 (Jan. 14, 2026); that amendment implemented WRC-15
allocations (FCC 25-60) and touched §§ 97.305, 97.307 and 97.313, mainly for 60 m. Check the current eCFR text before
operating on 60 m.

### 2.1 Rules that apply to the signal

- **Bandwidth limit, § 97.307(f)(3):** "The authorized bandwidth is 2.8 kHz except in the 2200 m band and 630 m band."
  Adopted by FCC 23-93 (WT Docket 16-239, 88 FR 85128, Dec. 7, 2023), which also removed the HF symbol-rate limits.
  60 m has its own 2.8 kHz limit in § 97.307(f)(14).
- **What "bandwidth" means, § 97.3(a)(8):** "The width of a frequency band outside of which the mean power of the
  transmitted signal is attenuated at least 26 dB below the mean power of the transmitted signal within the band."
- **Automatic control outside the § 97.221(b) segments, § 97.221(c)(2):** "No transmission from the automatically
  controlled station occupies a bandwidth of more than 500 Hz." The modem's narrow gears serve this case.
- **Necessary bandwidth, § 97.307(a):** no transmission "shall occupy more bandwidth than necessary for the information
  rate and emission type being transmitted … in accordance with good amateur practice."
- **Public documentation, § 97.309(a)(4):** a data emission "may use any technique whose technical characteristics have
  been documented publicly … for the purpose of facilitating communications." The waveform, framing, coding and
  compression are specified in this repository and implemented in open source.
- **No obscured meaning, § 97.113(a)(4):** no "messages encoded for the purpose of obscuring their meaning". The modem has
  no encryption, and its optional compression uses published, open algorithms.

### 2.2 Rules that apply to the station and transmitter

- **Splatter, § 97.307(b):** "Emissions resulting from modulation must be confined to the band or segment available to
  the control operator", and emissions outside the necessary bandwidth "must not cause splatter or keyclick interference
  to operations on adjacent frequencies."
- **Spurious emissions, § 97.307(c) and (d):** "All spurious emissions from a station transmitter must be reduced to the
  greatest extent practicable." Below 30 MHz, for transmitters installed after January 1, 2003, "the mean power of any
  spurious emission … must be at least 43 dB below the mean power of the fundamental emission."
- **Good practice, § 97.101(a):** "In all respects not specifically covered by FCC Rules each amateur station must be
  operated … in accordance with good engineering and good amateur practice."

These fall on the licensee. No software can guarantee them for a radio it has not measured, which is why section 6
gives every station a way to check.

### 2.3 Splatter is not "spurious emission"

The −43 dB figure in § 97.307(d) is sometimes quoted as a limit on adjacent-channel splatter. It is not, and earlier
versions of this project's own documents made that mistake.

- Part 97's definition, § 97.3(a)(43), is broad: "An emission, or frequencies outside the necessary bandwidth of a
  transmission, the level of which may be reduced without affecting the information being transmitted."
- The FCC's general definitions in 47 CFR § 2.1(c), taken from the ITU Radio Regulations, separate the two. An
  **out-of-band emission** is "Emission on a frequency or frequencies immediately outside the necessary bandwidth which
  results from the modulation process, but excluding spurious emissions." **Spurious emissions** "include harmonic
  emissions, parasitic emissions, intermodulation products and frequency conversion products, but exclude out-of-band
  emissions."
- ITU-R Recommendation SM.1539 places the boundary between the out-of-band and spurious domains. For centre frequencies
  from 150 kHz to 30 MHz, an emission narrower than 4 kHz (B_L) has its spurious domain beginning **10 kHz** from the
  centre frequency (SM.1539-0, Table 2; SM.1539-2 keeps the constant 2.5 B_L boundary for this narrow-band case).

So, on the engineering reading this project adopts: within ±10 kHz of the signal's centre, emissions caused by the
modulation passing through the transmitter are out-of-band emissions, governed by the bandwidth definition and by
§ 97.307(b); beyond ±10 kHz, and at harmonics, § 97.307(d)'s −43 dB applies. A reader who applies § 97.3(a)(43)
literally, without the Part 2 distinction, would find almost every SSB transmitter non-compliant, phone and data alike,
since typical intermodulation splatter is about 30 dB down. Part 97 itself does not state where the boundary lies;
that is why this document cites Part 2 and the ITU.

## 3. Why the transmitter decides the bandwidth

The 26 dB definition counts all transmitted power, including the transmitter's distortion. A band satisfies it when no
more than 1/(1 + 10^2.6) = **0.2506%** of the total power lies outside it. Any SSB transmitter's amplifier adds
intermodulation products around the signal; third-order products spread to three times the signal's width.

Two consequences:

1. **The measured bandwidth widens sharply once the distortion reaches about 0.25% of the power,** which is about
   −29 dBc in each adjacent 2.8 kHz channel. Below that level it barely moves; above it, the band must widen to take in
   the distortion skirt. In the model, G4 grows from 2,623 to 2,938 Hz as splatter rises from −33.7 to −28.7 dBc.
2. **Narrowing the waveform does not move that threshold much,** because most of the distortion lands outside 2.8 kHz
   whatever the signal's width. In a distortion model calibrated to the IC-7300 (it predicts 2,707 Hz where 2,705 Hz was
   measured):

   | Design | Throughput | Extra distortion tolerated before 2,800 Hz |
   |---|---|---|
   | 2400 Bd, roll-off 0.15 (used) | 100% | 0.6 dB |
   | 2400 Bd, roll-off 0.10 | 100% | 1.2–1.4 dB |
   | 2182 Bd, roll-off 0.15 | 91% | 1.2–1.4 dB |
   | 2000 Bd, roll-off 0.15 | 83% | 1.8–2.0 dB |

The same holds for any data mode whose signal is around 2.4–2.6 kHz wide. Compliance with the 2.8 kHz limit is
therefore largely a property of the transmitter, and the way to make it verifiable is to let each station measure its
own (section 6), not to give up throughput for a decibel or two.

## 4. The signal itself

| Gears | Symbol rate | Pulse | 26 dB bandwidth, no transmitter distortion | Limit |
|---|---|---|---|---|
| G1–G7 | 2,400 Bd | Root-raised-cosine, roll-off 0.15 | 2,585–2,603 Hz | 2,800 Hz |
| G0, N1–N3 | 400 Bd | Root-raised-cosine, roll-off 0.18 | 439–440 Hz | 500 Hz (automatic control) or 2,800 Hz |

Computed from the modem's actual transmit audio for each gear (complete bursts including preamble and header, Welch
power spectrum, 0.18 Hz resolution, the band split so equal power lies outside each edge). The modem's carrier is
1,500 Hz above the dial, so a wide signal occupies roughly dial + 0.2 kHz to dial + 2.8 kHz.

On § 97.307(a): the width is set by the symbol rate plus a 15% filter roll-off, with no guard tones, pilots or unused
carriers, so the signal occupies about 1.08 times the minimum (Nyquist) bandwidth for its symbol rate. The adaptive
gears trade data rate against robustness inside that same width, and the narrow gears use 440 Hz where the link only
supports a lower rate.

Splitting the excluded power equally between the two edges, as done throughout, gives a band no narrower than the
narrowest one that satisfies the definition, so it never understates the bandwidth.

## 5. Bench measurements on real radios

### 5.1 Method

- **Signal path:** radio → 20 dB directional coupler → 100 W dummy load. The coupler's sample port goes through two
  20 dB pads (60 dB total) to a Rigol DSA815 spectrum analyzer controlled over LAN by `bench/dsa815_lab.py`.
- **Analyzer:** RMS detector, 10 dB input attenuation, 30 Hz resolution bandwidth over a 10 kHz span (10 Hz over 2 kHz
  for narrow gears), several sweeps averaged in power, never in dB. A swept analyzer's resolution filter smears the
  signal's edges; at 100 Hz RBW a perfect G4 signal would read −42 dBc, so 30 Hz was used.
- **Drive:** a tone with the same peak level as the test signals sets the power, so tone power equals the signals' PEP.
  Radio settings: USB-D, compressor off, transmit filter 100–2900 Hz.
- **Analysis:** `bench/spectrum_test.py analyze` computes the 26 dB bandwidth exactly as in section 4, and the power in
  each adjacent 2.8 kHz channel relative to the power inside.

### 5.2 Checks on the method

- **End to end:** the IC-705's G4 and G7 measured 2,592–2,593 Hz, the signal's ideal width, so the chain from audio to
  analyzer adds no width of its own.
- **Analyzer distortion:** changing input attenuation from 10 to 20 dB, or reference level from 0 to +10 dBm, left the
  distortion products unchanged, so they are not made in the analyzer.
- **Audio path:** the PC's audio was recorded with distortion 100 dB below the signal. Two-tone products appeared 900 Hz
  below the dial, where audio input cannot put anything, so they are made in the radio's RF stages.
- **Analyzer floor:** a clean tone reads −44 dBc in each adjacent channel, from the analyzer's own phase noise. Every
  splatter result below is at least 10 dB above that.
- **Coupler and tuner:** a second coupler agreed within 1–2 dB; removing an external tuner changed results by 0.5 dB.

### 5.3 Results (into a dummy load)

#### 20 m (14.074 MHz)

| Radio | Signal | Peak power | 26 dB bandwidth | Splatter, worse adjacent channel |
|---|---|---|---|---|
| IC-7300 | G4 | 11 W | 2,662 Hz | −30.5 dBc |
| IC-7300 | G4 | 45 W | 2,705–2,711 Hz *(2,707 Hz full ±30 kHz)* | −29.7 dBc |
| IC-7300 | G7 | 45 W | 2,677 Hz | −30.1 dBc |
| IC-7300 | G4 | 100 W | 2,634–2,643 Hz *(2,635 Hz full ±30 kHz)* | −31.7 dBc |
| IC-7300 | G4, driven into ALC | 100 W | 2,634–2,661 Hz | −31.0 to −32.2 dBc |
| IC-7300 | N3 (4 sweeps) | 45 W | 454 Hz (limit 500) | −30.9 dBc |
| IC-7300 | N3 (4 sweeps) | 100 W | 450 Hz (limit 500) | −32.6 dBc |
| IC-7300 | G0 (3 sweeps) | 100 W | 446 Hz (limit 500) | −34.9 dBc *(nominal carrier)* |
| IC-705 | G4 | 4–8 W | 2,593 Hz | −33.1 to −34.8 dBc |
| IC-705 | G7 | 8 W | 2,592 Hz | −35.7 dBc |

#### Other bands (IC-7300, G4, 4-sweep average)

| Band (USB-D dial) | 26 dB bandwidth | Splatter, worse adjacent channel |
|---|---|---|
| 160 m (1.840 MHz) | 2,695 Hz | −29.6 dBc |
| 80 m (3.581 MHz) | 2,696 Hz | −29.8 dBc |
| 40 m (7.088 MHz) | 2,631 Hz | −31.7 dBc |
| 10 m (28.110 MHz), 100 W | 2,641 Hz | −31.6 dBc |
| 10 m (28.110 MHz), 45 W | 2,654 Hz | −30.9 dBc |

#### Harmonics and far-out spurious domain (IC-7300, § 97.307(d) limit −43 dBc)

- **Harmonics:** 20 m at 97 W: 2nd −68, 3rd −56, 4th −75, 5th −74 dBc. 80 m (55% drive): 2nd −64.5, 3rd −57.6,
  4th −70.0, 5th −68.2 dBc. 10 m at 105 W: 2nd −62.2, 3rd −69.8, 4th −61.2, 5th −73.8 dBc.
- **Far-out emissions (±3 to ±30 kHz on 20 m):** measured with the IC-705 as a stepped direct-sampling receiver
  (`bench/ic705_far_skirt.py`, AGC off, ATT 20 dB, three calibrated CI-V RF-gain tiers; pure-tone receiver floor −114
  to −119 dBc/Hz, ~40 dB quieter than the DSA815). At ±10 kHz (the start of the ITU-R SM.1539 spurious domain), G4 drops
  to **−100.8 dBc/Hz** at 100 W (worst discrete peak **−78.7 dBc**) and **−106.9 dBc/Hz** at 45 W (worst peak
  **−82.9 dBc**), falling past −110 dBc/Hz by ±15–30 kHz. Total integrated power beyond ±5 kHz is at most 0.0034%
  (100 W) and 0.0014% (45 W), adding only **1–2 Hz** to the DSA815's ±5 kHz 26 dB bandwidth.

## 6. Self-confirmation: how any station checks its own transmitter

### 6.1 The principle

The distortion that puts power outside the channel also puts error inside it. The receiving modem measures that error
on every burst as EVM (error vector magnitude: error power relative to signal power after equalization, in dB) and
already sends it back in every acknowledgement (SACK). So every station learns, from the stations it works, how cleanly
its own signal arrives.

The test is **one-sided**. Noise, interference, fading and the receiving station's own imperfections can only add error,
never remove it. A linear channel (the radios' filters, multipath) is undone by the equalizer and neither adds error nor
causes splatter. A good EVM report therefore proves the transmitter's distortion is at most that large. A poor report
proves nothing, because it may only mean a weak or noisy link.

### 6.2 From EVM to bandwidth

The relationship was established two ways.

**Distortion models.** Amplifier models of several kinds were applied to the modem's real G4 bursts, which were then
decoded by the modem's own receiver: cubic and fifth-order compression, and soft to hard clipping (Rapp models with
smoothness 1, 3 and 10). Bandwidth was computed over the whole spectrum, ±24 kHz. Splatter came out 5.5 to 7.7 dB below
the EVM, depending on the kind of distortion; hard clipping gave the smallest gap. At an EVM of −26 dB, every model gave
a bandwidth of about 2,625–2,640 Hz. The 2,800 Hz limit was reached only at about −22.5 dB or worse.

**A real radio.** An IC-7300 sent G4 while an IC-705, fed from the same sample point, decoded it and reported EVM:

| IC-7300 setting | 26 dB bandwidth | Splatter, worse side | EVM at the IC-705 | Splatter − EVM |
|---|---|---|---|---|
| Minimum RF power | 2,609 Hz | −36.1 dBc | −27.3 dB | −8.8 dB |
| 11 W | 2,662 Hz | −30.5 dBc | −21.6 dB | −8.9 dB |
| 45 W | 2,711 Hz | −29.7 dBc | −20.6 dB | −9.1 dB |
| 100 W | 2,643 Hz | −31.7 dBc | −22.4 dB | −9.3 dB |
| 100 W, three steps into ALC | 2,634–2,661 Hz | −31.0 to −32.2 dBc | −22.5 to −23.0 dB | −8.5 to −9.3 dB |

EVM tracked splatter within ±0.4 dB across the whole range, and bursts within a run agreed within 0.3 dB. The IC-7300's
gap (9 dB) is larger than any model's, which means its EVM understates how clean it is. That is the safe direction for a
one-sided test.

### 6.3 The pass level

The modem reports a transmitter as **confirmed** when any peer reports an EVM of **−26 dB or better** on a G1–G7 burst.
That level assumes the least favourable gap seen (5.5 dB), so it means splatter of −31.5 dBc or better and a bandwidth
of about 2,640 Hz or less, on any radio whose distortion comes from its amplifier. It is deliberately strict: the
IC-7300 never reached it (its best was −23.0 dB) although its measured bandwidth always passed. It then shows **not
confirmed**, which means "not proven", not "failed".

The receiving station's own limits only make EVM worse. On the bench the receive side contributed about −31 dB, which
costs about 1 dB near the pass level. A receiving station with a narrow filter (below 3.0 kHz), AGC pumping or a poor
audio path makes confirmation harder, never easier.

### 6.4 What the operator sees

`/status` (in `ohf-chat`, or the `tx_check` field of the API) shows:

- **`confirmed`**, with the peer, gear, EVM and UTC time of the best report.
- **`not_confirmed`**, with the best report so far and a hint. If at least 10 strong-path reports (≥ +20 dB peer-reported
  SNR with ≥ 3.5 dB SNR/EVM divergence) have all been worse than −20 dB EVM, the hint suggests lowering drive and checking
  for RF feedback. At −20 dB, even the IC-7300's favourable 9 dB gap means splatter of −29 dBc, at the bandwidth limit.
- **`no_reports`** before any peer has reported.

Only wide gears count. The narrow gears' EVM figures and their 500 Hz limit need their own calibration (section 7).

### 6.5 How to confirm a station without a spectrum analyzer

1. Connect the transmitter to a dummy load. Feed a second receiver from a weak sample: a T after a 40–60 dB attenuator,
   or a short length of coax near the load. Avoid a loose wire, which can pick up RF on cables and add hum.
2. Set the receiver to USB-D with a filter of at least 3.0 kHz, noise reduction, noise blanker and notch off, AGC MID or
   SLOW, preamp off, and enough attenuation that its S-meter isn't pinned.
3. Run `ohf-gui` (or headless `ohf-modemd`) for each radio under different callsigns or SSIDs, and send a file in G1–G7 at the power you will
   use on the air.
4. Read `tx_check` on the transmitting station. `confirmed` is the result to record.

Working a strong local station on the air gives the same confirmation.

### 6.6 What the check does not cover

- **Broadband transmitter noise.** Noise spread over tens of kHz counts toward the 26 dB bandwidth but adds almost no
  error inside the channel. It is small on any reasonable radio: a composite noise floor of −90 dBc/Hz over ±50 kHz adds
  0.01% of the power, against the 0.25% budget. Radios with unusually poor composite noise, as published in independent
  lab reviews, should be checked with an analyzer.
- **Discrete spurs** (synthesizer or digital-conversion products) are the radio's design responsibility under
  § 97.307(c)–(d), and they do not show in EVM.
- **A faulty or dishonest peer report** could show a better EVM than the signal deserves. Reports from unknown stations
  are informative, not proof; for a record, confirm with your own second receiver as in section 6.5.

## 7. Open items

1. **More radio models,** to calibrate the EVM pass level. If two or three common radios (Yaesu, Kenwood, Elecraft, an
   SDR with DPD) show gaps near the IC-7300's 9 dB on wide gears, a pass level near −22 to −23 dB would be justified,
   letting typical Class AB rigs confirm cleanly. Beta testers' `--log-dir` reports and bench runs with
   `bench/evm_rx_cal.py --rx-only` will build this dataset.
2. **Narrow-gear `tx_check` threshold.** Averaged full-power N3 (450–454 Hz) and G0 (446 Hz) pass the 500 Hz limit on
   the IC-7300, and IC-705 EVM calibration gave a narrower `Splatter − EVM` gap of −5.7 to −6.8 dB on N3 (−7.3 dB on
   G0). Before enabling narrow gears in `TxQualityMonitor`, we should run the same memoryless hard-clipping sweep on N3
   that established the 5.5 dB worst-case bound for wide gears.

## 8. Reproducing the results

All scripts are in `bench/`. Analyzer traces and IC-705 sweeps are saved in `bench/results/spectrum_lab/`.

```bash
/usr/bin/python3 bench/spectrum_test.py make                       # test signals with matched peak levels
/usr/bin/python3 bench/dsa815_lab.py --band 20m set-power 45 --start 30%
/usr/bin/python3 bench/dsa815_lab.py --band 20m measure g4_45w g4 37.9% --sweeps 4
/usr/bin/python3 bench/dsa815_lab.py --band 20m measure n3_100w n3 50% --sweeps 4
/usr/bin/python3 bench/dsa815_lab.py --band 10m harmonics 50%
/usr/bin/python3 bench/evm_rx_cal.py run n3_100w N3 --rx-source <IC705_SRC> --tx-vol 50% --dsa-csv bench/results/spectrum_lab/n3_100w.csv
/usr/bin/python3 bench/ic705_far_skirt.py --band 20m --rx-source <IC705_SRC> sweep g4_100w g4 50% \
  --att-near 20 --att-far 20 --rfg-near 70 --rfg-mid 180 --rfg-mid-step-db 27.11 --rfg-far 255 --rfg-step-db 41.55 \
  --att-switch-hz 3500 --far-switch-hz 6500 --dsa-csv bench/results/spectrum_lab/ic7300_g4_100pep.csv
```

Anyone with a spectrum analyzer can repeat the measurements on their own radio, and anyone without one can use
section 6.5.
