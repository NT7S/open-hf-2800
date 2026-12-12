# `open-hf-2800` Offline & Loopback RX Test Audio (`ohf_v05_rx_test_48k.wav`)

[`ohf_v05_rx_test_48k.wav`](ohf_v05_rx_test_48k.wav) is a ready-to-play **48 kHz, 16-bit mono PCM WAV** (`15.91 s`, `1.46 MiB`) containing 5 real `open-hf-2800` bursts centered at `1500 Hz` over a gentle noise floor (`-9 dBFS` peak). Use it to verify that `ohf-modemd` / `ohf-gui` installs, opens audio, and decodes both Wide (`2.8 kHz`) and Narrow (`500 Hz`) bursts on a Raspberry Pi, Linux, macOS, or Windows machine without needing a radio connected.

- **SHA-256:** `ff39a790184daf247a1770ed79ae6fab0d81c5adaae328f69b94f52049095ce5`

## Expected Decodes (Default Settings — No Extra Flags Required)

All 5 bursts are centered at `1500 Hz`, so they decode with default single-carrier RX (`4-Slot 500 Hz RX` does not need to be enabled):

| # | Time | Mode / Gear | Type | Expected Output |
| :-: | :---: | :--- | :--- | :--- |
| 1 | ~1.0 s | Wide `G2` (`1500 Hz`) | `DGRAM` (`CQ`) | `NT7S -> CQ`: `CQ CQ OPEN-HF-2800 RX TEST DE NT7S CN85kc` |
| 2 | ~3.0 s | Wide `G4` (`1500 Hz`, 16-APSK) | `DGRAM` (`CQ`) | `NT7S -> CQ`: `OPEN-HF-2800 G4 16-APSK RX CHECK OK! 73 DE NT7S` |
| 3 | ~5.0 s | Wide `G1` (`1500 Hz`) | `BEACON` | `NT7S`, Grid `CN85kc`, `37 dBm` (`QRP, POTA, WIDE, SPOTTER`) |
| 4 | ~7.0 s | Narrow `N2` (`1500 Hz`, 500 Hz) | `DGRAM` (`CQ`) | `NT7S -> CQ`: `CQ POTA DE NT7S 500HZ N2 RX OK` |
| 5 | ~9.0 s | Narrow `G0` (`1500 Hz`, 500 Hz) | `BEACON` | `NT7S`, Grid `CN85kc`, `37 dBm` (`QRP, POTA, SPOTTER`) |

---

## Testing on a Raspberry Pi (or Any Linux Box)

### Option 1 — Live RX Decode Using ALSA Loopback (No Audio Hardware or Cable Needed)

1. Load the Linux virtual loopback audio module:
   ```bash
   sudo modprobe snd-aloop
   ```
2. Find the loopback capture device name that `ohf-modemd` sees:
   ```bash
   ohf-modemd --list-audio | grep -i loopback
   ```
3. Start `ohf-modemd` in one terminal listening on the loopback capture device (substitute the exact device name or `plughw:Loopback,1,0` from step 2):
   ```bash
   ohf-modemd --callsign N0TEST --backend sounddevice \
     --audio-in "plughw:Loopback,1,0" --audio-out "plughw:Loopback,1,0" \
     --ptt vox --monitor --no-cw-id
   ```
   *(If testing the installed `systemd` service instead, set `CALLSIGN`, `AUDIO_IN=plughw:Loopback,1,0`, and `AUDIO_OUT=plughw:Loopback,1,0` in `/etc/open-hf-2800/modemd.env`, run `sudo systemctl restart ohf-modemd`, and watch `journalctl -u ohf-modemd -f`.)*
4. In a second terminal, play the WAV into the paired playback side of the loopback:
   ```bash
   aplay -D plughw:Loopback,0,0 ohf_v05_rx_test_48k.wav
   ```
   You should see all 5 bursts (`G2`, `G4`, `G1` beacon, `N2`, `G0` beacon) decode in the daemon log (and appear on the waterfall, constellation, Chat, and Heard Stations if `ohf-gui` is connected).

### Option 2 — Real USB Soundcard / Acoustic Test (Pi, Desktop, Windows, macOS)

1. Open `ohf-gui`, select your audio input device in **Setup & Calibration**, and click **Save & Start / Restart Modem**.
2. Play `ohf_v05_rx_test_48k.wav` into your audio input (via an audio cable from a phone/laptop, a virtual audio cable, or even holding a speaker near a microphone at moderate volume so the `RX` meter stays below `-6 dB`).
3. Watch the waterfall tags (`NT7S`), 16-APSK constellation (`G4`), Chat (`CQ` messages), and **Rapid QSO → Heard Stations** populate live.

### Option 3 — Quick Offline DSP Sanity Check (Zero Audio Setup)

To confirm the binary runs and processes 48 kHz WAV DSP cleanly before configuring audio:

```bash
ohf-modemd --busy-replay ohf_v05_rx_test_48k.wav
```

Expected output: `15.9 s at 48000 Hz`, `BUSY 92.1% of the time`.
