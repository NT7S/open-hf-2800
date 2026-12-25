# Independent adversarial review: PR #143

**PR:** [v0.6.2-beta.1: Wide-mode PHY/L2/ACM/rig throughput overhaul (#140)](https://github.com/NT7S/open-hf-2800/pull/143)  
**Head reviewed:** `edba3fce5d116967e08cf3f2ac4ebb45ffcbc2ca` (`feat/v0.6.2-wide-throughput`)  
**Base:** `main` @ `cbb316f91ce79286357d2d3b512d7d2608c3995c`  
**Scope:** review only. This notes branch does not modify the PR under review.

The PR head did not move during this review. Findings below are ranked High / Medium / Low. Each High or Medium item includes a concrete failure case.

## Verdict

Wire negotiation for `FLAG_FAST_TURN = 0x40` is handshake-scoped and legacy-safe on the cases that were probed. The 260 ms fast RX→TX guard is the on-air risk: the detector ends 30 ms after the last payload symbol, while a CAT transmitter still holds PTT through a 160 ms audio tail, 40 ms `ptt_tail_ms`, CAT `T 0`, and a 40 ms post-PTT sleep. The comment that 260 ms leaves more than 160 ms of margin against Windows WASAPI and slow CAT is not supported by that budget. Several L2/Winlink/scorecard items can also stall B2F turns or overstate Digital Twin / Genie ceilings.

## High

### H1. 260 ms fast turnaround can clip the peer preamble (#110 class)

**Where:**
- `/tmp/pr143-review/native/crates/ohf-rig/src/detector.rs` lines 368–370: wide `trail_pad = 0.03`; burst end is header duration plus 30 ms, not the energy end of the TX tail.
- `/tmp/pr143-review/modem/open_hf_l2/rig_io.py` lines 2054–2056 and 2104: same 30 ms trail; `RxBurstPacket.timestamp = time.monotonic()` at detector enqueue.
- `/tmp/pr143-review/native/crates/ohf-rig/src/audio.rs` lines 2814–2815, 2879–2897, 3021–3030: 160 ms CAT audio tail, 40 ms `ptt_tail_ms`, 40 ms post-PTT sleep, 260 ms fast guard. Comment claims `>160 ms` margin including WASAPI and slow CAT.
- `/tmp/pr143-review/modem/open_hf_l2/rig_io.py` lines 4259–4260, 4353–4365, 4134–4138: Python matches the 160/40/40/260 numbers on `SoundDeviceBackend.transmit`.
- `/tmp/pr143-review/native/crates/ohf-l2/src/engine.rs` lines 7438–7450 and 9203–9207: guard starts from `last_rx_burst_mono`.
- `/tmp/pr143-review/modem/open_hf_l2/link_engine.py` lines 4501–4527 and 5253–5255: Python guard starts from `pkt.timestamp`.

**Budget reconstructed from last payload symbol (software model, not a radio measurement):**

| Peer TX path | Peer unkey after last symbol | Local PTT at detector+260 ms | Local preamble at PTT+60+20 ms | Preamble margin |
|---|---:|---:|---:|---:|
| VOX, CAT T0 = 0 | 190 ms | 290 ms | 370 ms | +180 ms |
| CAT USB, T0 = 20 ms | 260 ms | 290 ms | 370 ms | +110 ms |
| 4800-baud CAT, T0 = 80 ms | 320 ms | 290 ms | 370 ms | +50 ms |
| 4800-baud CAT, T0 = 150 ms | 390 ms | 290 ms | 370 ms | **−20 ms** |
| 4800-baud CAT T0 = 150 ms + 80 ms WASAPI/CoreAudio drain | 470 ms | 290 ms | 370 ms | **−100 ms** |

Legacy 680 ms guard starts the local preamble about 790 ms after the last symbol, which still covers the slow-CAT row.

**Failure case:** Two v0.6.2 stations both advertise `FLAG_FAST_TURN` because `ptt_tail_ms` is the default 40 ms. Station A finishes a SACK on a 4800-baud CAT rig with a large WASAPI shared-mode buffer. Station B’s detector fires 30 ms after A’s last symbol and keys 260 ms later. B’s preamble starts while A is still keyed or still draining the 160 ms tail. A misses B’s preamble. That is the Issue #110 CONN_ACK / SACK miss class, now on the negotiated fast path.

`supports_fast_turn()` only checks `ptt_tail_ms <= 60` on soundcard backends (`audio.rs` 3029–3031, Python `rig_io.py` 4137–4138) and returns false on PipeWire (`rig_io.py` 5014–5016). It does not observe CAT baud, OS audio drain, or the 150–160 ms TX tail. Default backends therefore advertise fast turnaround on exactly the slow-unkey stations this budget fails.

Hardware WASAPI, CoreAudio, and 4800-baud `T 0` latency were not measured on this VM.

## Medium

### M1. Exact-full last Winlink `DATA_BURST` still arms the 1.8 s `post_sack_yield`

**Where:**
- `/tmp/pr143-review/native/crates/ohf-l2/src/engine.rs` lines 13198–13201: `expect_followup = !any_fin && !has_aborted_sub && n_subs >= rx_base_max_subs`.
- `/tmp/pr143-review/modem/open_hf_l2/link_engine.py` lines 6553–6559: same gate.
- `/tmp/pr143-review/native/crates/ohf-rig/src/audio.rs` lines 3033–3037: yield is 1800 ms.
- Single-`DATA` path (`engine.rs` 13038–13040, `link_engine.py` 6429) correctly skips yield on multi-subframe gears, so `FS Y` / `FF` / `FQ` as one `DATA` frame reply immediately.

**Failure case:** Winlink never sets FIN. A B2F upload whose last chunk packs exactly G4 `max_subframes = 5` (or G5 = 5, G7 = 6) looks like a full mid-file burst. The responder SACKs and then yields 1.8 s before it can send the next B2F command. The PR claim that partial tail turns reply immediately holds for `n_subs < base`, and fails for an exact-full last burst.

Wide N1 survival (`max_subframes = 1`) still yields on single `DATA`, which matches the intended bridge.

### M2. Idle-stream Winlink coalescing adds up to 35 ms on every short B2F command

**Where:**
- `/tmp/pr143-review/native/crates/ohf-modemd/src/winlink.rs` lines 1084–1138: 32 KiB reads; if `stream_tx_unacked_bytes == 0` and `len < 12288`, wait up to 35 ms (15 ms poll) before `send_stream_data`. EOF / read error still flushes the coalesced buffer, then `BUFFER`.
- `/tmp/pr143-review/modem/open_hf_l2/winlink_shim.py` lines 732–765: same 35 ms / 12 KiB / EOF flush.

**Failure case:** Winlink Express sends `FS Y\r` as one short TCP write on an idle stream. The TNC waits the full 35 ms coalesce window before the RF burst starts. That cost repeats on `FF` and `FQ`. EOF flush avoids dropping the last command, and `BUFFER` is emitted after send, so this is latency rather than data loss. Combined with H1, every B2F turn pays both the coalesce wait and the turnaround guard.

### M3. Steady classifier Gate 3 is skipped when `ch_h_profile_db` is missing

**Where:**
- `/tmp/pr143-review/native/crates/ohf-l2/src/engine.rs` lines 2764–2774: if `ch_h_profile_db.len() < 12`, `center_span_db = 0.0`, so the 3.5 dB passband gate never fires.
- `/tmp/pr143-review/modem/open_hf_l2/link_engine.py` lines 4427–4433: same skip.

**Probe:** a synthetic clean `HARQRxResult` with `ch_h_profile_db = None`, `n_obs = 3`, otherwise passing gates, returned `is_wide_channel_steady = True`.

**Failure case:** a payload-OK burst whose PHY omitted the 16-bin profile (empty vector / `None`) on a narrow IF radio still unlocks steady SNR thresholds and 1-ACK upshift. Gate 2 (`snr + evm <= 2.2`) may still catch a severe IF notch; a mild 2200 Hz filter that keeps EVM close to SNR would pass. The measured HB9AK-13 SSB CIR probe on this PR decoded G4 with center span 0.3 dB and classified steady, so a real 2.4 kHz SSB filter is not by itself a Gate 3 trip.

CONNECT and duplicate CONNECT keep `allow_steady` / `allow_ml_upshift_above_classic` false (`engine.rs` 11805, `link_engine.py` 5986). Probe: `n_obs = 1` stays non-steady. ITU-R Good edge `doppler = 0.70` failed Gate 1. QSB `snr_std = 1.26` failed Gate 4. Overdriven PA `snr+evm = 3.0` failed Gate 2. Those gates held.

### M4. Scorecard / Digital Twin ceilings moved in the optimistic direction

**Where:**
- `/tmp/pr143-review/native/crates/ohf-bench/src/capacity/genie.rs` lines 86 vs `main` `genie.rs` line 80: wide Doppler penalty `0.45 * fd2 + 3.0 * fd2^2` became `0.28 * fd2 + 3.4 * fd2^2`. At modest Doppler the linear term dominates, so the Genie SINR floor drops and the ceiling rises.
- `/tmp/pr143-review/native/crates/ohf-bench/src/capacity/genie.rs` lines 109–140 and 223–226: `frozen_phy_cliff_50_db()` is decoupled from ACM `min_snr_db` (honest), and non-fading Genie-L2 uses `steady_max_subframes()` (stricter burst length). Those two changes pull the other way.
- `/tmp/pr143-review/native/crates/ohf-bench/src/scorecard/twin.rs` lines 107–113: `static_ssb_groundwave` if h-profile present, `>= 4` SNR samples, IQR `<= 2.5` dB, Doppler `<= 0.65` Hz, tau `<= 0.55` ms, center `|H|` std `<= 1.2` dB. A matching log is replayed as flat AWGN.
- `/tmp/pr143-review/native/crates/ohf-bench/src/scorecard/bundle.rs` lines 1776–1779: reverse control gear G2 if mean SNR `>= 7.0`. Live SACK uses G2 only at SNR `>= 8.0` (`engine.rs` 7488–7493, `link_engine.py` 4550–4557).

**Failure case:** the PR body cites an HB9AUR Digital Twin at 28,136 B/min beating DATA2G / ARDOP. If that on-air log has SNR IQR `<= 2.5` dB and apparent Doppler `<= 0.65` Hz from finite-UW bias, `twin.rs` fits a static AWGN channel and the replay never sees the 10 m QSB that held v0.6.1 at G3/G4. Separately, a 7.2 dB reverse path is scored as G2 SACK while the live engine still answers at G1. The 27-scenario table in the PR body was not re-run here.

### M5. Joint PRE25+UW Empirical-Bayes prior subtracts `nv_pre * gram_j_inv` after UW weighting

**Where:**
- `/tmp/pr143-review/native/crates/ohf-phy/src/equalizer.rs` lines 1165–1201: `w_uw = clamp(nv_pre / nv_uw_init, 0.1, 4.0)`; joint LS uses the weighted Gram; the per-tap prior is `|h_ls|^2 - nv_pre * diag(gram_j_inv)`.
- `/tmp/pr143-review/bench/open_hf_bench/modem.py` lines 955–970: same formula.

When `nv_uw_init != nv_pre`, or `w_uw` hits the 0.1 / 4.0 clamp, the LS covariance of the weighted normal equations is not `nv_pre * gram_j_inv`. Empty-tap noise subtraction can over- or under-shrink.

**Probe:** Python G5 AWGN 16 dB decoded with a flat un-shrunk profile. G2 at 4 dB with 0 / 3 / 12 Hz CFO and 40 ppm SRO still decoded. Rust `ohf-phy` unit tests, including `sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir` and `long_wide_burst_tracks_120ppm_sro_and_preserves_unshrunk_h_profile`, passed. No decode break was produced on this VM. The covariance scale is still the wrong noise model on the clamp edges, which is where low-SNR or residual-CFO bursts land.

## Low

### L1. `FLAG_FAST_TURN` bit placement is handshake-safe; DATA RV=2 also sets `0x40`

`FLAG_FAST_TURN = 0x40`, `FLAG_NARROW_V2 = 0x20`, `FLAG_NARROW` / `FLAG_TX_EPOCH = 0x80` (`frames.rs` 27–36, `frames.py` 124–127). Probe: bits are disjoint. CONNECT always ORs `FLAG_NARROW_V2` (`engine.rs` 3675–3678). Handshake frames keep RV = 0, so bit 6 is free there.

`make_flags(rv=2)` sets `0x40`. `_peer_caps_with_flags` treats `0x40` as `fast_turn` (`engine.rs` 13520–13530, `link_engine.py` 292–301) but is only called on CONNECT / CONN_ACK (`engine.rs` 11791 and 12003, `link_engine.py` 5974 and 6105). DATA / DATA_BURST promotion does not read RV as FAST_TURN. A v0.5 / v0.6 CONNECT parser that ignores unknown flag bits stays compatible.

Lost CONN_ACK: implicit DATA promotion does not hydrate `peer_capabilities` (`engine.rs` 12963–12971, `link_engine.py` 6369–6376). The caller stays without `CAP_FAST_TURN`, so it keeps the 680 ms guard and the `base + 2` burst cap. That is conservative. A later matching CONN_ACK hydrates caps (`engine.rs` 16853–16888).

Legacy peers without the flag: `wait_rx_turnaround_guard` uses 680 ms; `pick_next_data_frame` caps wide bursts at `max_subframes + 2` (`engine.rs` 2000–2013, `link_engine.py` 3306–3309). Probe: SoundDevice `ptt_tail_ms` 40 and 60 advertise fast turn; 60.1 and 120 do not; PipeWire never does.

### L2. Persistent `RigctldPtt` framing held on the probed paths; docstring is stale

`send_ptt_cmd` / `_send_ptt_cmd` keep one TCP socket, read a newline-terminated `RPRT <code>`, drop the socket on trailing bytes, and reconnect once (`ptt.rs` 524–592, `rig_io.py` 2927–2962). Probe: split `RPRT` / ` 0\n` succeeded; `RPRT -5` on `T 1` returned false and cleared `possibly_keyed`; `T 0` after `RPRT -1` retried and succeeded; trailing `RPRT 0\nEXTRA` dropped the socket and the reconnect succeeded. Unkey retries 3 times while `possibly_keyed` (`ptt.rs` 679–701, `rig_io.py` 2972–2985).

`PttWatchdog.set_ptt` holds its lock across `inner.set_ptt` (`ptt.rs` 248–266), and the TOT thread takes the same lock before `inner.set_ptt(false)` (`ptt.rs` 152–169). A hung CAT `T 1` delays abort / TOT until the 1.5 s socket timeout. Python `RigctldPtt` docstring still says “fresh short-lived connection per command” (`rig_io.py` 2897–2899).

Rust `ohf-rig` `ptt::tests::vox_flag_and_rigctld_persistent_ptt_socket_reuse_and_reconnect` passed. Python `test_python_vox_flag_and_rigctld_persistent_ptt_socket` passed.

### L3. Python vs Rust `last_rx` stamp

Python stamps detector enqueue time (`rig_io.py` 2104). Rust stamps `clock.now()` at the start of `handle_rx_packet_inner`, before decode (`engine.rs` 9203–9207). Python therefore starts the 260 ms guard earlier. Decode time on Rust is inside the guard window, so it does not add margin beyond 260 ms from handle start. This is a small parity drift that makes the Python daemon the tighter #110 case.

### L4. FFI backend defaults advertise fast turnaround while keeping the 680 ms / 120 ms lead defaults

`FfiRigBackend` does not override `supports_fast_turn()` (trait default true, `backend.rs` 264–266) or `rx_turnaround_guard_fast()`. It still uses `DEFAULT_RX_TURNAROUND_SEC = 0.68` and `DEFAULT_PTT_LEAD_SEC = 0.12` (`ohf-ffi/src/lib.rs` 1088–1090, 1450–1452). The shipping GUI path is `ohf-modemd`. A host that drives L2 through FFI would advertise `FLAG_FAST_TURN` to peers.

Python base backend `supports_fast_turn()` also defaults true (`rig_io.py` 461–463). Sim / UDP guards are 0, so the flag is harmless there.

### L5. Version strings

Consistent with the PR bump: `native/Cargo.toml` `0.6.2-beta.1`, `pyproject.toml` `0.6.2b1`, Windows `AppVersion` `0.6.2-beta.1` / `NumericVersion` `0.6.2.1`, Arch `_tagver` `0.6.2-beta.1` / `pkgver` `0.6.2beta1`.

`/tmp/pr143-review/modem/open_hf_l2/version.py` line 8 still says `__version__ = "0.6.0-beta.2"`. The same stale string is on current `main`. The PR did not touch this file.

### L6. Other parity notes that matched

- Fast-path PRE CIR accept is `>= 0.25` dB in Rust (`modem.rs` 1327–1331) and Python (`phy_bridge.py` 817). HARQ candidate replacement still uses `0.5` dB in both (`modem.rs` 1417, `phy_bridge.py` 873).
- SRO resample trigger is `2.0` ppm in both (`modem.rs` 1103, `phy_bridge.py` 683). Progressive tracker envelope and `±250` ppm clamp match (`sync.rs` 722–755, `sync.py` 560–587).
- Empirical-Bayes wide `tap_floor = 1e-5`, `reg_max = 1e4`; `ch_h_profile_db` coherent for `coh > 0.96` (`equalizer.rs` 308–313 and 388–391, `modem.py` 695–729).
- G5 `net_bps = 6750` in both ACM tables (`acm.rs` 31, `acm.py` 78).
- Partial salvage gate `len * 2 >= p_sc || rv >= 2` matches (`engine.rs` 9515, `link_engine.py` 5487). Probe arithmetic: 2/5 RV0 keeps the soft buffer; 3/5 or RV2 salvages.
- 1-ACK steady upshift requires `clean_rv0_streak >= 2` and `is_outbound_steady()` (`acm.rs` 833–840, `acm.py` 527–532). Probe: after CONN_ACK 17.5 / −17 → G4 with 8 subframes, one clean ACK stepped to G5 with 9 subframes; SNR drop to 12 dB snapped gear to G3 and bursts to 4. G7 CONN_ACK at 25.0 / −24.0 capped at G6. Fading CONN_ACK 22 / −17 rec G6 stayed at G4.
- CFO estimator reporting 16 Hz for an applied 8 Hz offset reproduced on both this PR and `main`; it is outside this diff.

## What was verified by running tests or probes

Worktree: `/tmp/pr143-review` at `edba3fc`. Toolchain: rustc 1.95.0, Python 3.12.3, numpy 1.26.4.

- `python3 modem/tests/test_wide_throughput_v062.py`: passed.
- Python suites: `test_m2_review_hardening.py`, `test_wave2_l2_reliability.py`, `test_header_consistency.py`, `test_issue113_eq_hardening.py`, `test_phase3.py`, `test_wave1_safety_compliance.py`, `test_m3_review_hardening.py`, `test_skywave_acm_fixes.py`: passed.
- `cargo test -p ohf-phy --release --locked --lib`: 42 passed, including 120 ppm SRO / un-shrunk H profile and the 2400 Hz SSB CIR test.
- `cargo test -p ohf-l2 --release --locked --lib`: 102 passed, including `wide_fast_turn_negotiation_steady_classifier_and_post_sack_yield_gating`.
- `cargo test -p ohf-rig --release --locked --lib`: 51 passed, including persistent rigctld PTT reuse / reconnect.
- `cargo test -p ohf-bench --release --locked --lib`: 4 passed (crate lib tests only).
- Independent probes: flag bits, `supports_fast_turn` gates, 260 ms timing table, classifier edge cases, ACM CONN_ACK / 1-ACK / snap-back, PTT split-read / RPRT error / trailing-byte reconnect, partial-salvage arithmetic, version strings, Python PHY AWGN / CFO / 120 ppm SRO / G7 3.54 s burst, measured SSB CIR decode, joint CIR smoke.

GitHub CI on `edba3fc` at review time: Linux Native Rust Tests / Clippy / Interop, Linux ARM64 NEON Rust, Python L2/TNC, Windows x64 smoke, Arch smoke, and ARM64 smoke had succeeded. Linux x86_64 smoke and macOS ARM64 smoke were still in progress. `mergeable_state` was `unstable`.

## What was not verified

- On-air radios, Windows WASAPI, macOS CoreAudio, or 4800-baud CAT `T 0` timing.
- HB9AUR 10 m recording replay and the 27-scenario `ohf-scorecard --suite extended` numbers in the PR body.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- `cargo test --workspace` (ohf-modemd, ohf-app, ohf-tui, golden PHY vectors, integration tests).
- Live `test_rust_python_interop.py` between `ohf-modemd` and the Python daemon.
- Whether a production PHY path can emit `payload_ok` with an empty `ch_h_profile_db` (M3 is a classifier hole; the PHY omission was not reproduced).
