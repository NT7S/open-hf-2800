# The Average Ham's Guide to `open-hf-2800`

*No DSP degree required — just a regular ham's tour of what `open-hf-2800` is, why the 2024 FCC rule change made it possible, how it works on your existing HF rig, and how to see (and hear!) it in action right in your web browser.*

---

## 1. What Is `open-hf-2800`?

If you've ever used **FT8**, **JS8Call**, **Winlink**, or **VARA HF**, you already know how magical it is to move text and email across states or continents using nothing but a 100-watt HF transceiver and a wire in a tree — no cell towers, no internet, no satellites.

`open-hf-2800` is an **open-source, FCC Part 97–legal high-speed HF data mode** designed to push modern digital data (email, weather maps, emergency forms, telemetry, keyboard chat, and small images) through a standard **2.8 kHz HF SSB channel** as fast and reliably as physics allows:

- **On a loud, clean 20m band:** roughly **8,000–13,000+ bits per second** uncompressed (and **20,000+ bps** effective speed on normal text with open compression).
- **When the band gets rough or noisy:** it doesn't drop the QSO — it automatically shifts down through rugged gears all the way to a **500 Hz narrow mode** that keeps moving text even when the signal is **buried below the noise floor**.
- **100% open & free:** No $1,500 hardware TNC, no closed-source paid license keys, and no secret black-box algorithms.

### How Does That Compare to Modes You Already Know?

| HF Digital Mode | Typical Speed (Uncompressed) | Bandwidth | Open-Source? | Best Job |
| :--- | :--- | :--- | :--- | :--- |
| **PSK31 / RTTY** | ~31–45 bps | 31–250 Hz | Yes | Classic live keyboard ragchew |
| **FT8 / JS8Call** | ~5–40 bps | ~50 Hz | Yes | Ultra-weak contacts down to −24 dB |
| **ARDOP** | ~500–2,000 bps | 500–2,000 Hz | Yes | Open Winlink email |
| **PACTOR-4** | ~5,500 bps | ~2,400 Hz | No (proprietary TNC) | Commercial/marine/EmComm email |
| **VARA HF** | ~5,000–8,500 bps | ~2,750 Hz | No (closed binary) | Fast soundcard Winlink |
| **`open-hf-2800`** | **~50 bps to 10,000+ bps** *(15–22+ kbps on 2×2 SDR)* | **500 Hz – 2.76 kHz** | **Yes (100% open)** | Fast, rugged, open HF data pipe |

---

## 2. Why Now? What the FCC Changed in January 2024

For decades, US hams had to live under an old 1980s FCC rule that capped HF digital signals at **300 baud** (300 symbol changes per second). That rule was originally written back in the days of mechanical RTTY teletypes to keep signals from getting too wide.

The problem? To send fast data while staying under 300 baud, modern HF modes like VARA and WINMOR had to cheat the rule by packing **50+ tiny, slow tones side by side** inside a 2.8 kHz voice channel (a technique called **OFDM**).

On **January 8, 2024**, the FCC finally eliminated the old 300-baud speed limit on HF and replaced it with a much more sensible rule (**47 CFR § 97.307(f)(3)**):

> **Keep your signal inside 2.8 kHz** (about the width of a normal SSB voice signal) and keep splatter/spurious emissions at least **43 dB down**.

That rule change took the handcuffs off amateur radio engineering. Instead of juggling 50+ little tones just to satisfy a 1980s legal loophole, we can now send **one clean, fast, single-carrier signal** — and on a real ham transceiver, that makes a *huge* difference.

---

## 3. Why Fast HF Data Is Hard (The Four Band Gremlins)

Anyone who has operated 40m or 20m SSB already knows the four gremlins that fight every HF signal — even if you've never called them by their textbook engineering names:

### Gremlin #1: Your Radio's 100-Watt Ceiling (Why "Spiky" Signals Waste Power)
Your HF transceiver is rated in **PEP (Peak Envelope Power)** — say, **100 watts**.
- Key down on **CW**, and your signal is a smooth, steady tone. Your radio puts out a full **100 W average** cleanly.
- Talk on **SSB voice**, and your voice has brief loud spikes with quiet valleys in between. The spikes hit 100 W, so your *average* power is only around **25–30 W**. Turn the mic gain up too far and your ALC slams, flat-topping your peaks and splattering crud onto your neighbors up and down the band.

Multi-tone **OFDM** signals act like spiky voice: every now and then, dozens of tones line up in phase at the exact same microsecond and create a tall voltage spike. To keep adjacent-channel splatter below a strict −43 dBc design target on a 100 W Class AB rig (stricter than the rule itself; see [14](14-part97-spectrum-compliance.md)), you have to back OFDM drive way down — roughly **11–12 W of clean average power** in our amplifier simulations.

`open-hf-2800` uses a smooth **single-carrier** waveform (and circular **APSK** patterns instead of spiky square grids). Your peaks stay much tamer, so **the exact same 100 W Class AB radio safely puts ~18–22 W of clean average power on the air** (and, in the model, **~35–44 W** on a modern SDR with PureSignal DPD) at the same −43 dBc cleanliness. That's nearly **double the clean average power** (+2.2 to +3.0 dB) over OFDM from the exact same rig!

### Gremlin #2: Skywave Echoes & "Watery" QSB (Multipath & Doppler)
On HF, your signal doesn't travel in one neat straight line. Part of it bounces once off the ionosphere, and another part bounces twice — arriving **1 to 3 milliseconds later**. On SSB voice, that's the hollow, "talking inside a tin can" sound you hear on NVIS or polar paths. On fast data, those echoes smear symbols right into each other.

**How `open-hf-2800` beats it:** Every 1/20th of a second, the transmitter slips a tiny, known calibration pattern (called a **Unique Word**) into the data stream. Because the receiver knows *exactly* what that pattern is supposed to look like, it takes a fresh X-ray of the ionosphere 20 times a second and mathematically cancels out the echo before reading your data.

### Gremlin #3: Summer Lightning Crashes (QRN)
Anyone who operates 40m or 80m on a warm evening knows the crackle of distant thunderstorms. A single lightning static crash lasts only microseconds, yet it's strong enough to blow a giant hole right through an ordinary data packet.

**How `open-hf-2800` beats it:**
1. **Smart Impulse Blanking:** Before decoding, the receiver spots sudden microsecond spikes and snips them out so they can't poison the whole block.
2. **Never Throw Away a "Mostly Good" Packet (IR-HARQ):** Older data modes throw an entire packet in the trash if even a few bits get hit by static, forcing a full re-send. `open-hf-2800` *keeps* the noisy packet and asks the other station to send just a tiny sprinkle of extra error-correction bits to patch the holes.

### Gremlin #4: Click-Clack T/R Relays
Every time a standard HF rig switches from transmit to receive and back, mechanical relays and USB audio buffers eat up **150–250 milliseconds** of dead air. `open-hf-2800` automatically adapts its burst lengths so your rig spends its time moving data instead of chattering its T/R relay.

---

## 4. The "Automatic Gearbox" (Fast When Loud, Stubborn When Weak)

Think of `open-hf-2800` like a car with a smooth automatic transmission. You don't have to pick speeds manually — the two stations constantly measure signal quality and shift gears automatically as QSB rolls in and out:

| What the Band Sounds Like | Typical Signal | Gear | Approx. Speed (Uncompressed) |
| :--- | :--- | :--- | :--- |
| **Armchair copy** (loud, quiet 20m) | S9+ / +20 dB SNR | 64-APSK (2.76 kHz) | **~9,000–13,500 bps** |
| **Good everyday HF contact** | S7–S9 / +12 dB SNR | 16–32 APSK (2.76 kHz) | **~4,500–8,000 bps** |
| **Noisy band or heavy QSB/NVIS** | S5–S7 / +5 dB SNR | QPSK / 8-PSK (2.76 kHz) | **~1,500–3,500 bps** |
| **Right at the noise floor** | S3–S4 / 0 dB SNR | BPSK (2.76 kHz) | **~300–1,000 bps** |
| **Buried under the static!** | Below noise (−8 dB) | **500 Hz Narrow BPSK** | **~30–200 bps** |

Notice that bottom gear! When the band really tanks, `open-hf-2800` automatically squeezes your entire 50–100 W signal down from 2,760 Hz into a tight **500 Hz sliver**. Concentrating all your transmitter power into 1/5th the spectrum gives you an instant **+7 dB punch-through boost** — AND that exact 500 Hz mode also satisfies the FCC's **§ 97.221(c)(2)** 500 Hz rule for unattended automatic stations!

### Do I Need Internet Time Sync (NTP/GPS) Like FT8?
**No!** FT8 and WSPR require your computer clock to be accurate within ~1 second because they listen for faint beacons at −24 dB without handshaking. `open-hf-2800` is **self-synchronizing** — every transmission begins with a short, unmistakable wake-up preamble that the receiver locks onto automatically. You can operate completely off-grid in the backcountry with zero internet and zero GPS clock.

---

## 5. What Radio Do I Need?

You do **not** need a fancy new radio to use `open-hf-2800`. The design uses a **two-tier ladder** where both kinds of radios talk to each other effortlessly on the exact same frequency:

### Tier 1 — The HF Transceiver Already on Your Desk
If your rig can run FT8 or Winlink today (Icom IC-7300, Yaesu FT-710/FT-891/FT-991A, Kenwood TS-590, Elecraft K3/KX3, etc. via built-in USB or a Digirig/SignaLink), you're ready!

**Best rig settings for clean, maximum speed:**
- **Mode:** `USB-DATA` (or `USB` with mic compressor **OFF** and TX EQ flat)
- **Drive Level:** Adjust audio drive so your **ALC meter barely flickers or stays at ZERO** (zero ALC = zero splatter!)
- **RX Filter:** Open to **2.8–3.0 kHz** (so the receiver doesn't slice off the edges of the signal)
- **RX AGC:** **AGC-Slow** (or Medium) — prevents static crashes from pumping receiver gain wildly
- **Expected speed:** Up to **~8,000–10,000 bps uncompressed** on a strong, clean path.

### Tier 2 — Direct-Sampling SDRs (Bonus Superpowers, Same On-Air Signal)
Modern direct-sampling SDRs (like ANAN/Hermes-Lite 2/Flex and future open SDR rigs) talk seamlessly to Tier 1 stations, while unlocking extra hardware superpowers:
- **PureSignal / Digital Pre-Distortion (DPD):** Linearizes the transmitter amp so cleanly that even ultra-dense gears run near full rated PEP with razor-clean skirts.
- **Pre-Filter Noise Blanking:** Snips lightning static *before* the narrow SSB filter can ring like a bell.
- **Silent QSK Switching:** Electronic PIN-diode switching (<10 ms) eliminates clunky relay delays.
- **Optional 2×2 Polarization MIMO:** Using two coherent SDR channels with orthogonal antennas (e.g., a horizontal dipole + a vertical) lets the ionosphere's natural polarization split carry *two* streams inside the exact same 2.8 kHz channel (**15–22+ kbps**)!

---

## 6. Try It Yourself Right Now (No Radio Required!)

We built a live, real-time simulator you can open directly in Chrome, Firefox, or Safari:

👉 Open **`sandbox/hf_modulation_sandbox.html`** in your browser!

Here's a quick guided tour of what's on screen:
- **Top-left graph (RF Spectrum):** Like a real panadapter! The dashed green box is the **2.8 kHz FCC Part 97 legal limit** and a **−43 dBc** reference line (a strict illustrative target). The moving purple wave is the live **ionospheric QSB fade notch** carving across the band.
- **Top-right two squares (I/Q Constellations):** Think of these like a dartboard. **Raw RX** shows how scrambled the ionosphere and static make your signal look; **Equalized** shows the DSP snapping the fuzzy cloud right back onto the bullseyes!
- **Audio Bar (`Listen (USB Audio)`):** Click this to hear what the signal *actually sounds like* coming out of an HF transceiver speaker tuned to USB (1.5 kHz center), complete with real S-meter, AGC, fading swooshes, and lightning static!

### Four Fun 30-Second Experiments to Try

1. **The "Splatter Test" (Why Single-Carrier Beats OFDM on Your 100 W Rig):**
   - Click **Head-to-Head** at the top, click **Listen (USB Audio)**, and switch the audio tap to **RX Wide (Splatter)** or **TX Monitor**.
   - Slowly drag **PA Drive Backoff** left toward **2.5 dB** (cranking up the mic/audio drive).
   - Watch the orange **OFDM** shoulders jump outside the green 2.8 kHz legal box and hit **SPLATTER!**, while blue **SC-FDE** stays much cleaner and puts more average Watts on air! Click **Audition: SC-FDE / OFDM** to hear the difference, then switch to **Tier 2: SDR + DPD** to watch Digital Pre-Distortion scrub the splatter right back down.

2. **Watch (and Hear!) the 500 Hz Fallback Below the Noise Floor:**
   - Switch back to **UW-SC-FDE (APSK)** and audio tap **RX Off-Air (2.8k USB)**.
   - Slowly drag **Channel SNR** from **+20 dB** down to **−8 dB**.
   - Watch the **Auto-Gearbox** step smoothly down from 64-APSK → 16-APSK → QPSK → BPSK, and once you cross **−4 dB**, watch the signal shrink to a narrow **500 Hz** spike — and *listen* as it pops back out of the wide 2.8 kHz band hiss!

3. **Summer 40m Lightning Static:**
   - Click the **Summer 40m QRN** preset at the top right.
   - Toggle **QRN Impulse Blanker** OFF and ON while listening — you'll literally hear the lightning crackles and real receiver AGC pumping disappear! Then toggle **Tier 1: 100W SSB Rig** vs. **Tier 2: SDR + DPD** to hear why SDR pre-filter blanking beats narrow SSB IF filters.

4. **Freeze a QSB Fade Notch:**
   - Click **Disturbed NVIS** and watch the purple **H(f)** fade notch sweep across the 2.8 kHz spectrum (while the equalizer keeps snapping the constellation dots back into place!). Hit **Pause Fading** anytime to freeze a deep notch in place and hear the hollow comb-filtered multipath effect.

---

## 7. Quick Ham FAQ

- **Is `open-hf-2800` legal on US HF bands?**
  It is designed from day one around current FCC Part 97 rules: a 26 dB bandwidth of about 2.6 kHz, under the **2.8 kHz** limit (**§ 97.307(f)(3)**), a **500 Hz** narrow mode for unattended ACDS (**§ 97.221(c)(2)**), station ID hooks (**§ 97.119**), and full public documentation (**§ 97.309(a)(4)**). Like any mode, your transmitter has to be run cleanly: overdriving it widens the signal. The modem checks this for you from what other stations measure, and [14-part97-spectrum-compliance.md](14-part97-spectrum-compliance.md) explains the rules, the bench tests and the check in detail.
- **Is compression legal on amateur radio?**
  Yes — *lossless, publicly documented compression* (like open `zstd` with a published dictionary) is completely legal because anyone can decode it; it does **not** obscure meaning or encrypt traffic (**§ 97.113(a)(4)**).
- **Does this replace FT8 or JS8Call?**
  Not at all! FT8/JS8Call are unbeatable at ultra-weak −20 to −26 dB contacts on a tiny 50 Hz sliver. `open-hf-2800` is for when you want a **fast, resilient connected data pipe** — moving emails, EmComm forms, bulletins, files, or live keyboard traffic over HF.
- **Can I put this on the air today?**
  Not quite yet — `open-hf-2800` is currently in its **architecture, specification, and simulation lab** phase (Phase 0/1). Next steps are quantitative Python channel benchmarks (`sim/`), real bench RF loopback testing into a dummy load, and an open-source on-air prototype. Play with the sandbox, open issues, and help shape the spec!
