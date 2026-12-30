# PR #179 review — bench fixes (`cc357a2`)

**Verdict: approve the code.** The three bench fixes hold on this head. No P1. No P2. Six residual P3 items. **CI is not a pass.** Windows x64 is still running, and macOS ARM64 was cancelled before a hosted runner picked it up.

Reviewed `NT7S/open-hf-2800` PR [#179](https://github.com/NT7S/open-hf-2800/pull/179), branch `fix/v0.7.1-beta2-bench-fixes`, head `cc357a29f11fd65b27998dd5cde055cf942fb700`. Base is `main` `7b836040400de064f3ab05fc2a6a8cc27793576d`. Review only: `main` and the feature branch were not modified, and the PR was not merged.

GitHub lists 6 commits, 21 files, +1733/−115 because the branch was not rebased onto the PR #178 squash. Merge-base with current `main` is `9b3ce3975daf50a3842d8dc390f5cea4d2974bb1`. The actual merge delta, two-dot vs `main`, is 11 files, +825/−78:

- `modem/ohf_qsl.py`
- `modem/open_hf_l2/api_server.py`
- `modem/tests/test_m3_review_hardening.py`
- `native/crates/ohf-app/src/client.rs`
- `native/crates/ohf-app/src/lib.rs`
- `native/crates/ohf-app/src/pota_qso.rs`
- `native/crates/ohf-app/src/state.rs`
- `native/crates/ohf-gui/src/ui.rs`
- `native/crates/ohf-phy/src/deep_snr.rs`
- `native/crates/ohf-tui/src/app.rs`
- `native/crates/ohf-tui/src/commands.rs`

PR created 6:44:35 PM PT, Dec 29, 2026. Head commit 7:02:20 PM PT. `mergeable` true, `rebaseable` false, `mergeable_state` unstable.

## CI on `cc357a29f11fd65b27998dd5cde055cf942fb700`

Source: GitHub Checks API. Times converted to America/Los_Angeles. Last read while writing these notes: Windows still `in_progress`.

| Check | Status | Conclusion | Completed |
|---|---|---|---|
| Linux ARM64 (NEON) Rust Tests & Clippy | completed | success | 7:08:11 PM PT |
| Build & Smoke-Test Linux ARM64 (Raspberry Pi 4/5) | completed | success | 7:08:05 PM PT |
| Python L2, TNC, KISS & Compliance Tests | completed | success | 7:09:39 PM PT |
| Build & Smoke-Test Linux x86_64 | completed | success | 7:11:02 PM PT |
| Linux Native Rust Tests, Clippy, Interop & Resource Budgets | completed | success | 7:13:28 PM PT |
| Build & Smoke-Test Arch Linux x86_64 | completed | success | 7:13:49 PM PT |
| Build & Smoke-Test Windows x64 | in_progress | — | started 7:02:49 PM PT |
| Build & Smoke-Test macOS ARM64 | completed | cancelled | 7:17:48 PM PT |
| Publish Multi-Platform GitHub Release | not started | — | — |

macOS job `162991120056` never received a runner (`runner_id` 0, zero steps). Annotation: “The job was not acquired by Runner of type hosted even after multiple attempts,” plus a capacity notice for macOS arm64. Logs were not stored. This is a runner-acquisition cancel, not a test failure. It still leaves macOS unverified on this head.

The previous head `cff5274` failed Windows workspace tests: `ohfd_hop_enforces_cat_gate_qsys_and_stops_on_manual_qsy_or_link` at `lib.rs` (notice did not contain “Stop active OHFD band hopping”). That test is outside this PR’s two-dot logic change; `lib.rs` on this PR only re-exports `same_station_callsign` and adds the dual-SSID pileup case. Current-head Windows has not finished, so that earlier failure is not closed.

Local recheck on this VM, rustc 1.100.1, clone `/tmp/ohf-pr179-review` at `cc357a2`:

- `ohf-app`: `dgram_ack_events_with_ok_field_route_to_on_event_not_control_resp`, `status_reply_routes_to_control_resp_while_unsolicited_link_status_routes_to_on_event`, `station_callsign_normalization_and_ssid_pileup_isolation`, and `pota_fast_qso_two_turn_quick_ack_tunext_auto_adif_and_undo` passed
- `ohf-tui`: `pota_fast_qso_slash_commands_configure_state_and_validate` passed
- `ohf-phy`: `strong_ohfd30_ohfd60_ohfd120_in_full_130s_ring_decode_without_qrn_self_blanking`, `blank_ohfd_qrn_local_blanks_impulses_and_boundary_tails_while_preserving_burst_edges`, and `weak_ohfd30_decodes_under_heavy_impulsive_qrn_when_mitigation_enabled` passed
- `modem/tests/test_m3_review_hardening.py` passed, including `PR #179 P2-2: L2ApiClient & OhfApiClient route DGRAM_ACK to events and STATUS to resp_q`
- `python3 spec/verify_cleanroom.py` passed OHF-001, OHF-002, and OHF-003
- Python `CallsignAddress.parse`: `NT7S-0` / `NT7S-00` → SSID 0, `NT7S-01` → SSID 1, `VE3/NT7S-01` → `VE3/NT7S` SSID 1, `NT7S-16` rejected

Not verified: the on-air replay `ohfd_window_800hz_20261230_023204_525Z.cf32` is not in the repo. No live radio bench. No GUI click test for Clear. Full local `cargo test --workspace --release` and clippy were not rerun here; Linux native CI for those jobs succeeded.

## What the fix does

### Quick-ACK / `DGRAM_ACK` routing

On `main`, `OhfConnection` treated any JSON object with `ok` as a `ControlResp`. A real `DGRAM_ACK` carries both `"event":"DGRAM_ACK"` and `"ok": true|false`, so the event never reached `on_event` and the Waiting ACK pill stayed stuck. `main` also cleared the read buffer before `read_line`, so a 250 ms timeout discarded a partial JSON line.

On this head:

- Rust routes to the response queue only when `ok` is present and `event` is absent or `LINK_STATUS` (`client.rs:104-133`).
- Python `L2ApiClient` and `OhfApiClient` use the same rule (`api_server.py:861`, `ohf_qsl.py:257`).
- Rust modemd `STATUS` replies include `"ok": true` and `"event": "LINK_STATUS"` (`api_srv.rs:453-460`). Python `STATUS` returns the same pair (`api_server.py:520`). Unsolicited `LINK_STATUS` inserts only `event` (`api_srv.rs:109-115`, `api_server.py:358` and `:459`). `LinkStatus` has no `ok` field.
- `line.clear()` is inside the `Ok(_)` arm (`client.rs:136`). Timeout / `WouldBlock` keeps the partial buffer (`client.rs:138-142`). The STATUS regression test splits an unsolicited `LINK_STATUS` across a 320 ms pause.

### Distinct SSIDs

`normalize_station_callsign` / `same_station_callsign` (`pota_qso.rs:41-63`) keep non-zero SSIDs distinct, strip `-0` / `-00`, and normalize leading-zero SSIDs `1..=15`. Self-echo, TUNEXT thank-you, active-peer RX match, pileup upsert/remove/next, heard lookups, and GUI/TUI fill paths use that helper. Dual-rig case in `pota_fast_qso_two_turn_quick_ack_tunext_auto_adif_and_undo`: `NT7S` ignores `NT7S-0` and enqueues `NT7S-1` (`lib.rs:4426-4484`).

`same_base_callsign` remains for POTA/SOTA daily dupe and activation stats (`pota_qso.rs:1004`, `:1060`). Collapsing SSIDs there is still the right unique-call rule.

### OHFD QRN blanker

`main` ran global `apply_qrn_blanker` inside `preprocess_ohfd_baseband`. This head replaced that with `blank_ohfd_qrn_local` (`deep_snr.rs:2229-2332`): 1600-sample / 2.0 s blocks at 800 Hz, skip kurtosis on trailing chunks under 128 samples, cap blanked runs at 240 samples / 300 ms, and a 160-sample / 200 ms boundary continuity check at ≥50%. `preprocess_ohfd_baseband` calls it twice, 3.5σ then 3.2σ. `OHFD_BASEBAND_FS_HZ` is 800. `OhfdService` sizes the 130 s ring with the same constant (`ohfd.rs:28-29`). `apply_qrn_blanker` remains on the OHF2800 modem path, which is a different PHY.

## Findings

### P3-1. Fast-QSO ACK completion still matches by base callsign

`state.rs:3368-3370` still uses `same_base_callsign` in `apply_dgram_ack_to_active`. An ACK whose `src` is `NT7S-1` can complete an active QSO whose `peer_call` is `NT7S` when `tx_seq` matches.

The PR body says ACK handling stays `tx_seq`-keyed and keeps `same_base_callsign` there. L2 agrees: both Rust and Python accept a session-0 datagram ACK when `expected_dst.callsign == frame.src.callsign`, ignoring SSID (`engine.rs:13810-13812`, `link_engine.py:5795`). Exact-SSID `is_addressed_to_us` (`engine.rs:1157-1159`) still stops the other rig from ACKing a datagram addressed to a different SSID. Residual: ACK completion is the remaining Fast-QSO path that collapses distinct non-zero SSIDs. `-0` vs the bare call is correctly accepted here.

### P3-2. Two leftover readers still treat any `ok` field as a command reply

The GUI/TUI Rust client and the two Python API clients are fixed. Two other readers still do `if "ok" in obj` / `v.get("ok").is_some()`:

- `scripts/capture_field_trial.py:343` — field-trial helper. Sounding uses `ack_req: False` (`:385`), so a `DGRAM_ACK` is less likely, but any overlapping `ok` event can still be taken as the command reply.
- `native/crates/ohf-modemd/tests/modemd_integration_tests.rs:281` — test helper, not the operator path.

These cannot restick the GUI Waiting ACK pill. They can still mis-route a `DGRAM_ACK` on those two readers.

### P3-3. GUI pileup highlight still uses raw case-insensitive equality

`ui.rs:2667` highlights a pileup row with `self.qso_call.eq_ignore_ascii_case(&pe.call)`. Lookups in state, TUI, and GUI fill paths use `same_station_callsign`, so `W1AW-01` still finds `W1AW-1`. The row highlight does not. Distinct SSIDs stay distinct; only the selected-row styling can miss a leading-zero alias.

### P3-4. Clear dismisses the pill without cancelling in-flight TX

`clear_active_fast_qso` only sets `pota_qso.active = None` (`state.rs:4744-4746`). GUI Clear (`ui.rs:2424`), TUI Tab 2 `C` (`app.rs:1199`), and `/qack clear` (`commands.rs:2126`) all call it. A later `DGRAM_ACK` is ignored because `active` is gone, so the pill and Fast-QSO state stay consistent with each other. The datagram can still finish on the air. Abort and cancel from PR #176 still fail WaitingAck locally (`state.rs:4419-4429`, `5821-5838`).

`/qack clear` is wired. The slash-command test only asserts the notice contains `Cleared` (`commands.rs:3072-3075`); it does not assert `active` became `None`. GUI Clear has no click test.

### P3-5. Docs and comments lag the code

- `docs/21-ohfd-deep-snr-and-igate-guide.md:49` still describes kurtosis-gated blanking with no local 2.0 s window, 300 ms run cap, or 200 ms boundary guard.
- `docs/16-gui-operator-guide.md` has no Clear / Quick-ACK pill note. The TUI Rapid QSO section still says `C` clears the heard table (`:401`); the handler also clears the pileup and the active Quick-ACK (`app.rs:1197-1199`).
- Strong-ring test comment says all three tiers at +15 and +25 dB (`deep_snr.rs:4615-4616`); the cases are OHFD30 +15/+25, OHFD60 +20, OHFD120 +20 (`deep_snr.rs:4650-4654`). The PR body matches the cases.
- Weak-QRN test comment says `+25 dB` crashes (`deep_snr.rs:4790`); injected crashes are `+30 dB` (`deep_snr.rs:4838`). The PR body matches the injection.

### P3-6. `normalize_station_callsign` is a reimplementation, not `CallsignAddress::parse`

For valid SSIDs `0..=15` it matches `CallsignAddress::parse` / `format_call` and Python `CallsignAddress.parse` on the cases checked: trim, uppercase, `-0` / `-00` → bare, `-01` → `-1`, `VE3/NT7S-01` → `VE3/NT7S-1`. SSID 16 is rejected by L2 parse and left unchanged by the Fast-QSO helper (`pota_qso.rs:41-55`). Harmless for on-air calls. It is not a byte-for-byte parse clone.

## Claim checks that held

- A real `DGRAM_ACK` is no longer swallowed by the three operator clients.
- `STATUS` does not hang: the reply is a `ControlResp`.
- Unsolicited `LINK_STATUS` without `ok` still goes to `on_event`.
- An event with `ok` and a non-`LINK_STATUS` event name goes to `on_event`.
- Partial-line preservation across the 250 ms read timeout.
- Distinct non-zero SSIDs in pileup, self-echo, TUNEXT, and station lookups.
- `-0` / `-00` and leading-zero SSIDs `1..=15`.
- Dupe and activation stats still keyed by base call.
- Local OHFD blanker replacement; the old global blanker is no longer on the OHFD preprocess path.
- Strong OHFD30/60/120 decode in a full 130 s ring with mitigation on.
- The blanker unit test blanks a mid-block impulse and a boundary crash with a short FIR tail, preserves 150 ms burst edges across a 2.0 s boundary, preserves a 350 ms run, and does not let a boundary `Inf` suppress blanking of the next short crash.
- Weak −16 dB OHFD30 under 18 crashes decodes with mitigation on.
- PR #176 abort/cancel still move WaitingAck to Failed.
- Clear leaves Fast-QSO and the pill consistent because both read `pota_qso.active`.
