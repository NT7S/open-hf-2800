# `open-hf-2800` Phase 3 — Live Layer 2 Modem Daemon, IR-HARQ, ACM & Profile 1 Clients

Phase 3 turns the RF-verified Phase 2 `UW-SC-FDE` physical layer (`G0`–`G7`, 100 bps to 10,500 bps uncompressed **PHY burst rate**) into a complete, zero-dependency, live **Layer 2 ARQ/IR-HARQ/ACM modem daemon** with **Profile 1** native HF clients (interactive chat, resumable file transfer, and a Pat/Winlink B2F TCP TNC shim).

> **Throughput note:** Because the current L2 prototype uses stop-and-wait single-frame ARQ (~0.73 s per-over PTT/audio turnaround padding), sustained L2 throughput is currently ~20–26% of the burst PHY rate (~2.5 kbps at `G7`, ~1.4 kbps at `G4`, ~21 bps at `G0`) until multi-frame burst aggregation + SACK bitmaps land in L2 Wire v2.

---

## 1. Architecture & Module Map

```text
modem/
├── ohf_daemon.py                  # Live L2 modem daemon (sounddevice/PipeWire/UDP + CAT/PTT + multi-slot 500 Hz RX)
├── ohf_chat.py                    # Profile 1: Interactive UTF-8/emoji chat (URGENT Stream #1 + CQ DGRAM + /sendfile)
├── ohf_file.py                    # Profile 1: Resumable chunked file transfer (Stream #2, CBOR + zstd + SHA-256)
├── ohf_qso.py                     # Profile 1: Async FT8-style rapid QSO / POTA / SOTA / Contest client + ADIF logger
├── open_hf_l2/
│   ├── cbor_codec.py              # Minimal RFC 8949 CBOR + stdlib zstd/zlib compression (100% cleartext, zero deps)
│   ├── callsign.py                # 6-byte callsign+SSID/anycast packer + central 47 CFR § 97.119 10-min/EOT ID tracker
│   ├── frames.py                  # 18-byte L2 wire header, StreamID registry (0..11), compact 25B binary SACK (FLAG_NARROW)
│   ├── harq.py                    # 5G-NR-style Extended QC-LDPC Type-II IR-HARQ (RV0=576b, RV1/RV2=+288b IR parity, RV3=Chase)
│   ├── acm.py                     # Closed-loop ACM state machine (Wide G0..G7 & 500 Hz Narrow G0/N1..N3)
│   ├── phy_bridge.py              # Extends Phase 2 BenchModem with RV0..RV3 combining, L1 micro-beacons & UW delay spread
│   ├── rig_io.py                  # Pluggable backends, MultiSlotBurstDetector (4x 500 Hz RX), PTT watchdog & CAT dial freq
│   ├── link_engine.py             # Half-duplex L2 engine: streams, LBT DGRAMs, Chase rv=3, 1-shot ACK, monitor, SPOT_RX & beacons
│   ├── qso.py                     # StreamID.QSO (10) CBOR codec, ADIF 3.1.4 logger & StreamID.APRS (11) TNC2 helpers
│   ├── qso_cli.py                 # `ohf-qso` interactive async caller-queue & canned POTA/SOTA/Contest macro client
│   ├── file_transfer.py           # Profile 1 resumable file framing + AutoFileReceiver always-on inbox (`--rx-dir`)
│   ├── telemetry.py               # Structured UTC JSONL field-trial logger (`--log-dir`) + capped failed-burst WAV capture
│   ├── api_server.py              # Multi-client local TCP JSON-lines L2 Link API server + L2ApiClient
│   ├── cli.py                     # Packaged `ohf-daemon`, `ohf-chat` (incremental UTF-8), and `ohf-file`
│   └── winlink_shim.py            # Pat / Winlink P2P VARA-compatible TCP TNC shim (ports 8300 / 8301; see docs/08 for Pat setup)
└── tests/
    ├── test_busy_detector_recordings.py  # Busy detector vs. real off-air HF clips (data/hf_offair/)
    ├── test_phase3.py             # Full end-to-end Phase 3 ARQ/IR-HARQ/ACM/Winlink verification suite
    └── test_qso_beacon_aprs.py    # N1-N3 Narrow, Multi-Slot 500 Hz RX, Micro-Beacons, Chase DGRAM, QSO/APRS & UTF-8 tests
```

---

## 2. Key Phase 3 Technical Capabilities

1. **Type-II Incremental Redundancy HARQ (`harq.py` + `phy_bridge.py`):**
   - `RV0` transmits the exact RF-verified Phase 2 base codeword ($N=576$, 100% wire-compatible).
   - On CRC-32 failure, the receiver buffers the soft LLRs and sends a rugged `SACK` NACK requesting `RV1` (**only 288 new incremental parity bits/CW** — ~25–35% shorter burst airtime!).
   - Receiver decodes `[L0, L1]` jointly on the extended 864-bit QC-LDPC Tanner graph `[[H0, 0], [H_ext1, I]]` (e.g., `G6` $R=5/6 \rightarrow R_{\text{eff}}=0.556$, recovering frames **4+ dB below RV0 waterfall** in one short repair burst!).
   - `RV2` adds 288 more orthogonal parity bits ($N_{\text{joint}}=1152$), and `RV3` provides a differently-interleaved Chase LLR refresh.
2. **Closed-Loop ACM (`acm.py`):**
   - Receiver feeds back measured SNR, post-EQ EVM, and recommended gear inside every `SACK`/`CONN_ACK`.
   - Asymmetric hysteresis steps down immediately on QSB fades or RV2+ repairs, and steps up smoothly after sustained clean RV0 ACKs.
3. **Multiplexed Streams + Priority + Resumable Offsets (`link_engine.py`):**
   - Interactive chat (`Stream #1`, `URGENT`) preempts bulk file transfers (`Stream #2`) immediately.
   - `STREAM_RESUME` resumes interrupted transfers at exact byte offsets without re-sending already-received data.
   - Automatic open `zstd` compression (Python 3.14 stdlib `compression.zstd`, with `zlib` fallback) only engages when it shrinks the chunk.
4. **Central 47 CFR § 97.119 Enforcement (`callsign.py`):**
   - Every L1 header carries ASCII station ID in rugged $\pi/2$-BPSK $R=1/3$, and `StationIDTracker` enforces explicit cleartext `ID_FRAME` broadcasts every ≤ 540 s and at `DISCONNECT` / EOT.

---

## 3. Running Two Live Daemons Locally (UDP Loopback)

```bash
# Terminal 1 — Station A (NT7S)
python3 modem/ohf_daemon.py --callsign NT7S --backend udp \
  --udp-bind 127.0.0.1:9100 --udp-peer 127.0.0.1:9101 \
  --api-port 7350 --tnc-ctrl-port 8300 --tnc-data-port 8301

# Terminal 2 — Station B (W7AW)
python3 modem/ohf_daemon.py --callsign W7AW --backend udp \
  --udp-bind 127.0.0.1:9101 --udp-peer 127.0.0.1:9100 \
  --api-port 7351 --tnc-ctrl-port 8302 --tnc-data-port 8303

# Terminal 3 — Interactive Chat on NT7S
python3 modem/ohf_chat.py --port 7350 --peer W7AW

# Terminal 4 — Resumable File Transfer
python3 modem/ohf_file.py recv --port 7351 --out-dir /tmp/ohf_rx
python3 modem/ohf_file.py send --port 7350 --peer W7AW --file README.md
```

## 4. Running Live on an Icom IC-7300 (Linux PipeWire + CI-V)

```bash
python3 modem/ohf_daemon.py --callsign NT7S --backend pipewire \
  --sink alsa_output.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo \
  --source alsa_input.usb-Burr-Brown_from_TI_USB_Audio_CODEC-00.analog-stereo \
  --ptt civ --civ-port /dev/ttyUSB0 --civ-baud 19200 \
  --api-port 7350 --tnc-ctrl-port 8300 --tnc-data-port 8301
```

## 5. Verification Test Suites

```bash
python3 modem/tests/test_phase3.py
python3 modem/tests/test_qso_beacon_aprs.py
```
