# Off-air HF samples for the busy detector

Short clips of real HF signals, used by `modem/tests/test_busy_detector_recordings.py`.
All are 8 kHz, 16-bit, mono WAV. They were trimmed, downmixed and resampled from the sources below.

| File | What it is | Source |
|---|---|---|
| `cw`, `rtty`, `psk31`, `ft8`, `jt65`, `olivia`, `pactor1`, `packet`, `sstv` | One signal each, already on when the clip starts | A |
| `pactor3_known_miss`, `clover2000_known_miss`, `freedv_known_miss` | Signals that fill the passband from the start. The detector can't currently tell these from noise | A |
| `local_noise_160m` | Local noise with moving spurs, no signal. Often reads as busy | A |
| `ssb_rx_a`, `ssb_rx_b`, `ssb_rx_c` | The same SSB transmission heard by three receivers across Europe, starting 47 s into recording 179. Speech is at 13.2-18.3 s and 32.3-40.1 s | B |

**Sources (both [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/))**

- **A:** Selena Savic and Yann Patrick Martins, *Radio Explorations Data*, [doi:10.5281/zenodo.4673460](https://doi.org/10.5281/zenodo.4673460)
- **B:** Jens Heitkaemper, Joerg Schmalenstroeer, Joerg Ullmann, Valentin Ion and Reinhold Haeb-Umbach, *A Database for Research on Detection and Enhancement of Speech transmitted over HF links*, [doi:10.5281/zenodo.6557021](https://doi.org/10.5281/zenodo.6557021)

To add a clip, use the same WAV format, list it here with its license, and add it to the test.
