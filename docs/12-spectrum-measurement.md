# Transmit spectrum measurement (issue #8)

Measures an IC-7300 on 20 m with a Rigol DSA815 that has the 10 Hz RBW option. Run all commands from the repo root.

Results from the first run, and what they mean for the project, are in [13-spectrum-results.md](13-spectrum-results.md).
`bench/dsa815_lab.py` can run every step below over the analyzer's LAN port. Lessons from that run:

- **This DSA815 can't verify −43 dBc.** Its own noise reads −44 dBc on a clean tone (step 5). It is still fine for
  bandwidth, harmonics and anything 10 dB or more above that floor.
- **Splatter that stays the same as power drops is the radio's own distortion.** Use the two-tone test
  (`dsa815_lab.py measure ... twotone`) to compare with published figures for the radio.
- **Set power from the analyzer**, not the radio's bar graph: `dsa815_lab.py set-power`. The USB codec's volume scale is
  inaccurate, and the IC-705 reaches full power, and its ALC, at only about 11%.
- **Don't send `*OPC?` after starting a sweep.** It locks up the DSA815's remote control until a power cycle.

| Check | Limit | Rule |
|---|---|---|
| 26 dB bandwidth, G4 and G7 | 2,800 Hz | § 97.307(f)(3), § 97.3(a)(8) |
| 26 dB bandwidth, N3 | 500 Hz | § 97.221(c)(2) |
| Splatter in the channel above and below | Low enough that the 26 dB bandwidth stays under 2,800 Hz (about −29 dBc per channel is the limit) | § 97.3(a)(8), § 97.307(b); not spurious, see [14](14-part97-spectrum-compliance.md) |
| Harmonics and other spurious | −43 dBc | § 97.307(d) |

## 1. Hook up

Rig → 100 W dummy load with an RF sampler → attenuators → DSA815.

**The sampler and attenuators must add up to 60 dB.** 100 W then reaches the analyzer as −10 dBm. Check the sampler's actual
loss first, and never connect the rig straight to the analyzer.

## 2. Set the rig

- 14.074 MHz, USB-D, DATA MOD = USB
- SSB-D transmit bandwidth (TBW) 100–2900 Hz. The default, 300–2700, trims the signal.
- Speech compressor off, transmit tone controls flat
- RF POWER at 100%. Set the power with the audio level (`--sink-vol`), so ALC stays at zero.

## 3. Make the test signals

```bash
/usr/bin/python3 bench/spectrum_test.py make
```

Each one lasts about 2.5 minutes, long enough for a slow sweep. Check that the rig answers, without transmitting:

```bash
python3 bench/ic7300_tx.py --wav bench/results/spectrum_tone.wav --dry-run
```

## 4. Set the analyzer

| Setting | Tone, G4, G7 | N3 |
|---|---|---|
| Center | 14.0755 MHz | 14.0755 MHz |
| Span | 10 kHz | 2 kHz |
| RBW | 30 Hz | 10 Hz |
| VBW | 300 Hz | 100 Hz |

For all of them: RMS detector, preamp off, 10 dB input attenuation, reference level 0 dBm, automatic sweep time.

Don't use a wider RBW. At 100 Hz, even a perfect signal fails.

**For every trace:** start the transmission, take one single sweep, save the trace as CSV, then press Ctrl+C to stop
transmitting. The whole sweep must fall inside the transmission.

## 5. Check the analyzer first

```bash
python3 bench/ic7300_tx.py --wav bench/results/spectrum_tone.wav --sink-vol 30%
```

Adjust `--sink-vol` until the wattmeter reads about 45 W. Save the trace as `tone.csv`, then:

```bash
/usr/bin/python3 bench/spectrum_test.py analyze tone.csv
```

The splatter figures for a plain tone are the noise floor of the analyzer and rig together:

- **−53 dBc or lower:** carry on.
- **−46 to −53:** carry on, but the results will read slightly worse than the truth.
- **Above −46:** stop. The DSA815 can't measure −43 reliably, and we need an SDR for this part.

## 6. Measure G4 at four power levels

The tone has the same peak level as the signals. Set the power with the tone, then play G4 at the same `--sink-vol`:

| Tone on the wattmeter | G4 average power |
|---|---|
| 45 W | 10 W |
| 65 W | 15 W |
| 88 W | 20 W |
| 100 W | 23 W |

```bash
python3 bench/ic7300_tx.py --wav bench/results/spectrum_g4.wav --sink-vol 30%
```

Save each trace as `g4_10w.csv`, `g4_15w.csv` and so on, and note the ALC reading.

At the highest level, repeat with 20 dB input attenuation. If the splatter drops by more than 1 dB, the analyzer is
distorting: add 10 dB of external attenuation and start this step again.

## 7. Measure G7 and N3

Use the highest level where G4 passed. Play `spectrum_g7.wav` and save `g7.csv`. Then switch to the N3 analyzer settings, play
`spectrum_n3.wav` and save `n3.csv`. Keep `n3` in that file's name, because it selects the 500 Hz limit.

```bash
/usr/bin/python3 bench/spectrum_test.py analyze g4_*.csv g7.csv n3.csv
```

## 8. Check harmonics

Play the tone at the highest level you plan to use. Set the analyzer to 5–205 MHz, RBW 100 kHz, positive peak detector. Compare the
peaks at 28.15, 42.23, 56.30 and 70.38 MHz, and anything else that stands out, with the one at 14.08 MHz. Each must be at least
43 dB lower. If one is close, repeat with 20 dB input attenuation: a harmonic that drops is coming from the analyzer.

## Not yet confirmed

- The DSA815's CSV layout. The script expects frequency in Hz, then level in dBm, and says so if it finds something else.
- Other bands. Repeat step 6 on 40 m or 80 m once 20 m passes.
