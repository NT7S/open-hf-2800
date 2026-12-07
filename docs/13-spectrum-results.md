# Transmit spectrum results (issue #8), December 2026

Bench measurements of the transmitted signal from an IC-7300 and an IC-705 on 20 m, made with
[the procedure](12-spectrum-measurement.md) and `bench/dsa815_lab.py`. All tests were into a dummy load.

## Summary

- **The legal limits are met across all bands and narrow gears tested.** Averaged over four sweeps on the IC-7300, G4
  is 2,631–2,696 Hz wide across 160 m, 80 m, 40 m, 20 m and 10 m (limit 2,800 Hz), G7 is 2,677 Hz, N3 is 450–454 Hz
  and G0 is 446 Hz at 45–100 W peak (limit 500 Hz). On the IC-705, G4 and G7 stay at 2,592–2,593 Hz. Harmonics are at
  least 56 dB down on 80 m, 20 m and 10 m (limit 43 dB).
- **Far-out emissions (±3 to ±30 kHz) are well inside the limits.** Measured with the IC-705 as a stepped
  direct-sampling receiver (AGC off, floor −114 to −119 dBc/Hz — ~40 dB quieter than the DSA815), IC-7300 G4 drops to
  −101 to −107 dBc/Hz at ±10 kHz (worst discrete peak −78.7 dBc at 100 W and −82.9 dBc at 45 W, vs. the −43 dBc
  § 97.307(d) spurious limit). Total power beyond ±5 kHz is at most 0.0034%, adding only 1–2 Hz to the 26 dB bandwidth
  (2,635 Hz at 100 W; 2,707 Hz at 45 W).
- **The IC-7300 leaves G4 and G7 only about 100 Hz of margin.** Its distortion widens them from the ideal 2,590 Hz to as
  much as 2,705 Hz. On the IC-705 they stay at 2,593 Hz.
- **The −43 dBc splatter target is not met by either radio.** The IC-7300 gives −28 to −32 dBc at every power from 2 W to
  24 W average, and the IC-705 −33 to −38 dBc. The modem's ideal signal reaches about −50 dBc.
- **The splatter comes from the radios' own transmit distortion,** not from the modem, the PC, the coupler, the tuner or
  the analyzer.
- **The analyzer can't confirm −43 dBc anyway.** Its own close-in noise reads −44 dBc on a clean tone.

## Setup

| Item | Details |
|---|---|
| Radios | IC-7300 and IC-705, 14.074 MHz USB-D, DATA MOD USB, SSB-D TBW 100–2900 Hz, speech compressor off, RF POWER 100%, IC-7300 internal tuner off |
| Load and sampling | 100 W dummy load, 20 dB directional coupler, two 20 dB 2 W pads: 60 dB total |
| Analyzer | Rigol DSA815, firmware 00.01.19, 10 Hz RBW option, LAN control from this PC |
| Analyzer settings | RMS detector, 10 dB input attenuation, reference 0 dBm, 30 Hz RBW over 10 kHz (10 Hz over 2 kHz for N3) |
| Audio | 48 kHz from this PC over USB. Power was set with a tone of the same peak level as the test signals, so tone power = PEP. |

An external antenna tuner may have been in line for the earlier runs. The IC-7300 two-tone tests were repeated with the
radio connected directly to the coupler, and matched within 0.5 dB (see below). The results marked "direct" were all made
without the tuner.

## Analyzer floor

A pure 1,500 Hz tone at 37 W reads −44.1 / −44.5 dBc in the 2.8 kHz channels on either side. The noise is about
−78 dBc/Hz from 700 Hz to 4 kHz out. That is close to this analyzer's published phase-noise figure, so it is probably the
analyzer. Any splatter reading near −43 dBc is therefore unreliable on this instrument. Readings 10 dB or more above the
floor, like all the results below, are not affected.

## IC-7300

### Modem signals

| Signal | Peak / average power | Sweeps | 26 dB bandwidth | Splatter below / above |
|---|---|---|---|---|
| G4 | 11 W / 2 W | 1 | 2,697 Hz | −31.1 / −30.2 dBc |
| G4 | 45 W / 8 W | 1 | 2,981 Hz | −30.0 / −28.0 dBc |
| G4 | 65 W / 13 W | 1 | 2,675 Hz | −29.9 / −29.6 dBc |
| G4, direct | 45 W / 9 W | 4 | 2,705 Hz | −29.9 / −29.7 dBc |
| G7, direct | 45 W / 9 W | 4 | 2,677 Hz | −30.5 / −30.1 dBc |
| G4, direct | 100 W / 24 W | 4 | 2,634 Hz | −32.3 / −31.7 dBc |
| N3 (20 m) | 45 W / 11 W | 4 | 454 Hz (limit 500) | −30.9 / −31.2 dBc |
| N3 (20 m) | 100 W / 34 W | 4 | 450 Hz (limit 500) | −32.6 / −33.3 dBc |
| G0 (20 m) | 100 W / 49 W | 3 | 446 Hz (limit 500) | −34.9 / −37.9 dBc *(nominal 14.0755 MHz)* |

### Multi-band G4 (IC-7300, 4-sweep average, 30 Hz RBW)

| Band (USB-D dial) | Drive | 26 dB bandwidth | Splatter below / above |
|---|---|---|---|
| 160 m (1.840 MHz) | 50% | 2,695 Hz | −30.3 / −29.6 dBc |
| 80 m (3.581 MHz) | 50% | 2,696 Hz | −30.6 / −29.8 dBc |
| 40 m (7.088 MHz) | 50% | 2,631 Hz | −32.5 / −31.7 dBc |
| 20 m (14.074 MHz) | 50% (100 W) | 2,634 Hz | −32.3 / −31.7 dBc |
| 10 m (28.110 MHz) | 50% (100 W) | 2,641 Hz | −31.9 / −31.6 dBc |
| 10 m (28.110 MHz) | 37.9% (45 W) | 2,654 Hz | −31.8 / −30.9 dBc |

### Harmonics

| Band & tone | 2nd | 3rd | 4th | 5th |
|---|---|---|---|---|
| 80 m, 55% | −64.5 dBc | −57.6 dBc | −70.0 dBc | −68.2 dBc |
| 20 m, 43 W | −68 dBc | −59 dBc | below −70 dBc | below −70 dBc |
| 20 m, 97 W, direct | −68 dBc | −56 dBc | −75 dBc | −74 dBc |
| 10 m, 105 W (50%) | −62.2 dBc | −69.8 dBc | −61.2 dBc | −73.8 dBc |

Measured with 1 kHz RBW at each harmonic. The limit is −43 dBc.

### Far-out skirt and spurious domain (±3 to ±30 kHz, IC-705 direct-sampling RX)

Measured on 20 m (`bench/ic705_far_skirt.py`) with the IC-705 in USB-D, AGC off, ATT 20 dB fixed, stepped across
offsets using three CI-V RF-gain tiers (`RFG 70 / 180 / 255`, calibrated on a weak tone as +27.11 dB and +41.55 dB
above `RFG 70`, zero clipping). A pure 100 W tone verified the receiver's own floor at −114 to −119 dBc/Hz (−78 to
−84 dBc per 2.8 kHz; worst spur −94.9 dBc) — roughly 40 dB quieter than the DSA815.

| Offset | G4 100 W PSD (dBc/Hz) | G4 100 W worst peak | G4 45 W PSD (dBc/Hz) | G4 45 W worst peak | Domain |
|---|---|---|---|---|---|
| ±3 kHz | −66.7 / −67.7 | −43.0 dBc | −65.9 / −66.0 | −40.3 dBc | Out-of-band |
| ±4 kHz | −72.6 / −71.0 | −47.4 dBc | −76.8 / −75.4 | −51.6 dBc | Out-of-band |
| ±5 kHz | −79.6 / −78.3 | −55.5 dBc | −83.7 / −82.9 | −59.8 dBc | Out-of-band |
| ±7 kHz | −89.3 / −88.2 | −65.6 dBc | −94.3 / −92.8 | −70.4 dBc | Out-of-band |
| ±10 kHz | −102.1 / −100.8 | **−78.7 dBc** | −107.0 / −106.9 | **−82.9 dBc** | **Spurious (§ 97.307(d), −43 dBc)** |
| ±15 kHz | −111.9 / −110.9 | −87.2 dBc | −109.8 / −110.5 | −84.4 dBc | Spurious |
| ±20 kHz | −113.3 / −112.9 | −88.1 dBc | −110.4 / −110.3 | −84.4 dBc | Spurious |
| ±30 kHz | −113.5 / −114.1 | −88.4 dBc | −110.7 / −109.9 | −84.3 dBc | Spurious |

Integrated power beyond ±5 kHz is 0.0033% at 100 W (upper bound incl. RX floor 0.0034%) and 0.0012% at 45 W (upper
bound 0.0014%), against the 0.2506% total 26 dB bandwidth budget. Combined with the DSA815 ±5 kHz traces, the full-span
±30 kHz 26 dB bandwidth is **2,635 Hz** at 100 W (+1–2 Hz) and **2,707 Hz** at 45 W (+1–2 Hz). Consistent with the
two-tone results below, 45 W has slightly higher close-in IMD3 (±3 kHz) but 4–6 dB lower higher-order IMD5/7 beyond
±4 kHz.

### Two-tone tests (700 + 2,300 Hz)

Third- and fifth-order products, in dB below one tone (subtract 6 dB for "below PEP"):

| Peak power | Third order | Fifth order | Notes |
|---|---|---|---|
| 0.24 W | −47 (lower product; upper below the floor) | | |
| 4 W | −27.6 / −27.4 | −44.7 / −46.4 | |
| 5 W | −27.5 / −27.6 | −44.7 / −43.6 | Audio data 20 dB quieter, more codec volume |
| 11 W | −25.9 / −26.1 | −39.9 / −40.4 | |
| 11 W | −26.0 / −26.2 | −41.0 / −40.6 | RF POWER 50% |
| 11 W | −25.5 / −25.9 | −40.0 / −40.6 | Direct |
| 41 W | −26.7 / −26.6 | −34.6 / −34.9 | |
| 41 W | −26.4 / −26.7 | −34.4 / −34.5 | Analyzer input attenuation 20 dB |
| 40 W | −26.5 / −26.5 | −34.7 / −35.5 | Direct |
| 93 W | −39.6 / −42.9 | −31.8 / −31.8 | Direct, ALC 0 |

Third order is about −27 dB from 4 W to 41 W peak, then drops to about −41 dB near full power (about −47 dB below PEP,
better than ARRL's typical −42 dB). Fifth order does the opposite and grows with power. The amplifier seems to be
optimized for full power. With the modem's signals the two effects roughly balance: G4 splatter is −32 dBc at 100 W peak,
2 dB better than at 45 W.

## IC-705

| Peak power | Third order | Fifth order | Coupler |
|---|---|---|---|
| 2 W | −29.8 / −29.4 | −42.9 / −41.8 | First |
| 2 W | −30.8 / −31.0 | −44.0 / −43.3 | Second |
| 5 W | −30.4 / −30.4 | −40.7 / −40.3 | First |
| 4 W | −32.3 / −32.0 | −43.2 / −42.5 | Second |
| 9 W | −33.1 / −32.2 | −42.8 / −41.5 | First |
| 8 W | −35.0 / −33.2 | −44.3 / −42.4 | Second |
| 8 W, full power, light ALC | −35.4 / −33.7 | −44.2 / −43.6 | Second |

Modem signals on the IC-705, each averaged over four sweeps:

| Signal | Peak / average power | 26 dB bandwidth | Splatter below / above |
|---|---|---|---|
| G4 | 4 W / 1.0 W | 2,593 Hz | −35.6 / −34.8 dBc |
| G4 | 8 W / 2.0 W | 2,593 Hz | −38.0 / −33.1 dBc |
| G7 | 8 W / 1.9 W | 2,592 Hz | −37.7 / −35.7 dBc |

With less distortion than the IC-7300, the bandwidth stays at the ideal signal's width. The IC-705 improves toward full
power, reaching about 40 dB below PEP. Its ALC starts at about 11% audio level and it gives no more than about 8–9 W peak
on two tones. Its transmit settings were read over CI-V: speech compressor, monitor, VOX, split and XIT off, RF POWER
maximum.

Twice, the IC-705 began refusing CI-V transmit commands right after runs near full power, with nothing shown on its screen.
A power cycle cleared it both times.

## What was ruled out

| Possible cause | Test | Result |
|---|---|---|
| Analyzer input mixer | 10 vs 20 dB input attenuation | Same products |
| Analyzer IF stages | Reference level +10 vs 0 dBm | Same products |
| PC audio | Recorded what PipeWire sends | Distortion 100 dB below the tones |
| Radio's USB audio codec | Audio data 20 dB quieter, codec volume raised to match | Same products |
| Audio path in general | Products appear 900 Hz below the dial | Audio input can only produce products above the dial |
| ALC and power setting | ALC meter read 0; RF POWER 50% vs 100% | Same products |
| Coupler | Second coupler on the IC-705 | Within 1–2 dB |
| External tuner | IC-7300 connected directly to the coupler | Within 0.5 dB |

## What this means for the project

1. **Drop or redefine the −43 dBc target.** It is the project's own figure, not a Part 97 limit, and neither radio
   reaches it at any power tested. Base the target on what real radios do, measured on an analyzer that can see below
   −50 dBc.
2. **Correct the power guidance in `docs/02` and `docs/08`.** The IC-7300 is cleanest at full power (about 23 W average
   for G4, ALC at zero), not at a reduced level, and even there splatter is −32 dBc, not −43.
3. **Check each transmitter, not the modulation.** G4–G7 pass on both radios, but the IC-7300 leaves only about 100 Hz.
   Narrowing the waveform would not help much (see below). Instead, the modem can confirm a transmitter is clean from
   the EVM its peer reports.
4. **Still to measure:** additional radio models (Yaesu, Kenwood, Elecraft, SDR with DPD) to calibrate the EVM pass
   level across transceivers.

## Why narrowing G4–G7 would not remove the margin problem

A distortion model fitted to the IC-7300's measured G4 spectrum (it predicts 2,707 Hz where 2,705 Hz was measured)
shows that the 26 dB bandwidth passes 2,800 Hz once the radio's splatter reaches about −29 dBc on each side, whatever
the waveform. The rule counts the radio's distortion as part of the signal: once that distortion is more than 0.25% of
the power, the band must widen to take it in, and third-order products spread to three times the signal's width.
Narrower designs only tolerate a little more distortion:

| Design | Throughput | More distortion than the IC-7300 at 45 W before G4 passes 2,800 Hz |
|---|---|---|
| 2400 Bd, roll-off 0.15 (current) | 100% | 0.6 dB |
| 2400 Bd, roll-off 0.10 | 100% | 1.2–1.4 dB |
| 2182 Bd, roll-off 0.15 | 91% | 1.2–1.4 dB |
| 2000 Bd, roll-off 0.15 | 83% | 1.8–2.0 dB |

So the modulation stays as it is. Whether the 2.8 kHz limit is met depends on how cleanly the radio transmits, and that
has to be checked for each station.

## Checking any transmitter with the modem's own EVM

Distortion that splatters outside the channel also adds error inside it, which the receiving modem measures as EVM and
already sends back in every SACK. Noise, fading and the receiver's own limits can only make EVM worse, so a good EVM
proves the transmitter is clean, while a poor one is inconclusive.

Bench test: the IC-7300 sent G4 into the dummy load, and a BNC T after the 60 dB of coupler and pads fed both the
analyzer and an IC-705 receiving with its 3.6 kHz filter. Analyzer power readings are about 3.4 dB low because of the T.

| IC-7300 audio | Peak power | 26 dB bandwidth | Splatter, worse side | IC-705 EVM, 3–6 bursts | Splatter − EVM |
|---|---|---|---|---|---|
| 37.9%, RF POWER minimum | about 0.1 W | 2,609 Hz | −36.1 dBc | −27.3 dB | −8.8 dB |
| 24.7% | 11 W | 2,662 Hz | −30.5 dBc | −21.6 dB | −8.9 dB |
| 37.9% | 45 W | 2,711 Hz | −29.7 dBc | −20.6 dB | −9.1 dB |
| 50% | 100 W | 2,643 Hz | −31.7 dBc | −22.4 dB | −9.3 dB |
| 56%, into ALC | 100 W | 2,661 Hz | −31.0 dBc | −22.5 dB | −8.5 dB |
| 63%, into ALC | 100 W | 2,636 Hz | −32.1 dBc | −22.8 dB | −9.3 dB |
| 71%, into ALC | 100 W | 2,634 Hz | −32.2 dBc | −23.0 dB | −9.2 dB |

Narrow-gear EVM calibration on the same IC-7300 → IC-705 bench (`bench/evm_rx_cal.py`, 3–5 bursts each):

| Signal | IC-7300 audio / PEP | 26 dB bandwidth | Worst splatter (500 Hz adj.) | IC-705 EVM (median) | Splatter − EVM |
|---|---|---|---|---|---|
| N3 | 50% / 100 W | 450 Hz | −32.6 dBc | −26.9 dB (5/5 OK) | −5.7 dB |
| N3 | 37.9% / 45 W | 454 Hz | −30.9 dBc | −24.1 dB (5/5 OK) | −6.8 dB |
| G0 | 50% / 100 W | 446 Hz | −34.9 dBc *(nominal)* | −27.6 dB (3/3 OK) | −7.3 dB |

On narrow gears, the IC-7300's EVM reads about 4 dB cleaner than on wide G4 at the same drive, bringing the `Splatter −
EVM` gap down to −5.7 to −6.8 dB on N3 (close to the 5.5 dB memoryless model bound).

- **EVM tracks splatter closely on a real radio:** splatter = EVM − 9.0 dB, within ±0.4 dB, at every level.
  Bursts in a run agreed within 0.3 dB.
- **The offset depends on the kind of distortion.** Models with no memory give 5.5–7.7 dB, and deep clipping gives the
  smallest offset. A pass level that holds for any radio must assume 5.5 dB: **EVM of −26 dB or better** means splatter
  of −31.5 dBc or better, which is inside 2,800 Hz with margin.
- **The IC-7300 never reaches −26 dB** (its best is −23.0), although its bandwidth always passed. With that pass level
  it would read "not confirmed", not "failed". Calibrating against more radios could justify a less strict level.
- **EVM worse than about −20 dB is a real warning.** Even with the IC-7300's favourable 9 dB offset, that means
  splatter of −29 dBc or worse, at the bandwidth limit.
- **The receive side limits the measurement to about −31 dB** on this bench (−27.3 dB measured with the IC-7300 at
  minimum power, whose own splatter accounts for about −30 dB). That costs about 1 dB at the −26 dB pass level.
- **Driving the IC-7300 into ALC did no harm.** Its output stayed near 100 W peak and splatter improved slightly.

### Problems found on the way

- **Low PC audio levels degrade the signal.** The radios' USB codecs (PCM2901) apply the PipeWire volume as digital
  attenuation inside the chip, down to −64 dB and then mute. At low settings the transmitted audio is only 25–30 dB
  above the codec's noise, and at the bottom of the range it can drop out. Set power with the radio's RF POWER or USB
  MOD level, and keep the PC level high.
- **Opening a CI-V port can key the radio.** The IC-705 was set to transmit on USB DTR (MENU → SET → Connectors →
  USB SEND/Keying), and opening the serial port raises DTR. `rig_io.py` opens ports with pyserial, which raises DTR and
  RTS by default, so the modem could key a radio set up this way just by starting. It should clear both lines when it
  opens the port.
- **A wire pickup is not a usable receive feed.** It added strong 120 Hz modulation from RF on the IC-705's cables.
  The coupler's reflected port gave almost no signal into a well-matched load.

## Repeating these measurements

```bash
/usr/bin/python3 bench/spectrum_test.py make
/usr/bin/python3 bench/dsa815_lab.py set-power 45 --start 30%
/usr/bin/python3 bench/dsa815_lab.py measure g4_45w g4 37% --sweeps 4
/usr/bin/python3 bench/dsa815_lab.py measure tt_45w twotone 37%
/usr/bin/python3 bench/dsa815_lab.py harmonics 37%
```

Add `--rig 705` for the IC-705. Traces are saved in `bench/results/spectrum_lab/`, which git ignores.
