# Notes for Gemini — v0.5.0 native core (`ohf-phy` M1, `ohf-l2` M2)

Last updated 2026-12-10, after Claude's review of Milestone 2 (`feat/v0.5-ohf-l2`, commit `f7e8001`) and its follow-up fix `3c8e532`.

Branches: `feat/v0.5-ohf-phy` (M1) sits under `feat/v0.5-ohf-l2` (M2), both rebased onto `main` at v0.4.0-beta.10 (`f05b4ae`). Do new work on `feat/v0.5-ohf-l2`.

## How to build and test

- **Native (Rust):** don't build on this laptop (ghostwheel); it has no cargo. Use the sync-and-build script, which rsyncs `native/` to `random` and runs cargo there:
  - `native/build_on_random.sh test -p ohf-l2 --release`
  - `native/build_on_random.sh test --workspace --release`
  - `native/build_on_random.sh clippy -p ohf-l2 -p ohf-phy --all-targets -- -D warnings`
- **Python:** tests are plain scripts with an `if __name__ == "__main__":` runner, not pytest (pytest isn't installed). Run them locally with the project venv, e.g. `.venv/bin/python modem/tests/test_header_consistency.py`. They can't run on `random`, because `build_on_random.sh` syncs only `native/`.
- **Golden vectors:** `native/scripts/export_golden_vectors.py` regenerates `native/test_vectors/golden_l1_l2_v2.json` and the `rx_fixtures/*.cf32` files. Only rerun it if the transmit side changes on purpose.
- **Proving a regression test works:** temporarily undo the fix, confirm the new test fails for the expected reason, then restore. All fixes below were checked this way.

## M1 (`ohf-phy`) — done

- The decoder crash on CRC-valid but inconsistent headers is fixed in Rust (`HarqPhyModem::expected_payload_blocks` + check in `decode_harq_baseband`) and in both Python decoders (`bench/open_hf_bench/modem.py`: `expected_payload_blocks()` / `header_is_consistent()`; `modem/open_hf_l2/phy_bridge.py`). Tests: `modem::tests::inconsistent_header_is_rejected_without_panic` and `modem/tests/test_header_consistency.py`.
- All six M1 review follow-ups were closed in `621ceaa`: RX estimates asserted against Python with tolerances, HARQ fixture with clear margin, N3/`Auto` and header Chase-combining fixtures, unit tests in `src/`, `ohf-phy` clippy clean, minor cleanups.
- Speed (release, on `random`): `g4_hostile` decodes in about 15 ms.

## M2 (`ohf-l2`) — review results

**Test status:** all 109 workspace tests pass on `random`; with the new test below, `ohf-l2` has 11. `clippy -D warnings` passes for `ohf-l2` and `ohf-phy`.

**Checked and matching Python:** all seven Part 97 band tables and `evaluate_tx_policy` (`regulatory.rs` vs `regulatory.py`); how `transmit_wire` decides what counts as an interrogation reply; `AutoFileReceiver` filename handling (no path traversal); DATA_BURST partial recovery and SACK parsing bounds; lock scoping in the engine (spot-checked, not traced exhaustively).

### Fixed in `3c8e532`: engine decoded with narrower settings than Python

`handle_rx_packet` decoded with `max_cfo_hz=120` and `turbo_passes=2`; Python's engine uses the PHY defaults, 250 Hz and 3 passes (rig_io.py's 120 Hz applies only to the narrow streaming detectors). Rust missed bursts 120–250 Hz off frequency. `DEFAULT_MAX_CFO_HZ` / `DEFAULT_TURBO_PASSES` in `native/crates/ohf-l2/src/engine.rs` are now 250.0 / 3, with a comment. Test: `engine_decodes_burst_with_180hz_frequency_offset` in `tests/l2_engine_tests.rs` (fails at 120 Hz).

### Open items — all 5 resolved on `feat/v0.5-ohf-l2`

1. **Bounded decompression of over-the-air data (Rust and Python) — DONE.**
   - Added shared constant `MAX_DECOMPRESSED_PAYLOAD_BYTES = 16_384` in both `native/crates/ohf-l2/src/cbor.rs` (`Read::take(max_bytes + 1)` on zstd and zlib decoders) and `modem/open_hf_l2/cbor_codec.py` (`zlib.decompressobj().decompress(..., max_bytes + 1)`, `compression.zstd.ZstdDecompressor.decompress(..., max_length=max_bytes + 1)` / `zstandard` `stream_reader.read(max_bytes + 1)`).
   - Tests: `cbor::tests::decompress_rejects_zstd_and_zlib_bombs_without_large_allocation` (Rust) and `test_decompress_rejects_zstd_and_zlib_bombs` in `modem/tests/test_m2_review_hardening.py` (Python).

2. **Flag-based stale-DISCONNECT interrogation reply (Rust and Python) — DONE.**
   - Added `is_interrogation_reply: bool` to `PendingControl` in both `native/crates/ohf-l2/src/engine.rs` and `modem/open_hf_l2/link_engine.py`, set when `maybe_reply_stale_disconnect_locked` / `_maybe_reply_stale_disconnect_locked` queues a stale-`DATA` `DISCONNECT` reply, and forwarded directly into `transmit_wire` / `_transmit_wire` (removing the fragile 10 s timer in Rust).
   - Tests: `engine::tests::unattended_stale_disconnect_survives_busy_hold_longer_than_10s` (Rust) and `test_unattended_stale_disconnect_survives_busy_hold_over_10s` in `modem/tests/test_m2_review_hardening.py` (Python).

3. **Focused `ohf-l2` unit and integration tests — DONE.**
   - `ohf-l2` now has **36 tests** (up from 11): 13 unit tests inside `src/` (`acm`, `callsign`, `cbor`, `file_transfer`, `engine`), 4 golden parity tests, 7 end-to-end engine tests, and 12 focused tests in `native/crates/ohf-l2/tests/tx_queue_and_reliability_tests.rs` (TX queue expiry/cancel/hold/abort/restart/override/history, datagram dedup & monitor mode, back-to-back stream epoch flip, third-station `DISCONNECT` rejection, lost-SACK downshift re-chunking).

4. **Workspace-wide `clippy --workspace --all-targets -- -D warnings` — DONE.**
   - Resolved all 17 lints across `ohf-app` (`diagnostics.rs`, `qsl.rs`, `updater.rs`, `audio_select.rs`, `config.rs`, `state.rs`, `supervisor.rs`, `lib.rs`), 1 in `ohf-proto` (`lib.rs`), and 2 in `ohf-gui` (`ui.rs`). Full `clippy --locked --workspace --all-targets -- -D warnings` passes with 0 warnings on `random` (clippy 1.99).

5. **Minor hardening (Rust and Python parity) — DONE.**
   - `AutoFileReceiver` (`file_transfer.rs` / `file_transfer.py`): appends only new bytes to `.part`, caps received bytes against `hdr.size` (with 16 MiB ceiling), appends `_1`/`_2` on filename collisions, and saves bad SHA-256 files under `<name>.corrupt`.
   - Passive `heard` map pruned by age (`HEARD_TTL_SEC = 86_400 s`) and capped at `MAX_HEARD_STATIONS = 256`; per-stream `rx_ooo` capped at `MAX_RX_OOO_BYTES_PER_STREAM = 1_048_576` bytes.
   - Unparseable SACK `rec_gear` values (e.g. `N4`–`N7`) are traced and safely ignored in both engines.
   - Verified: **135/135** workspace Rust tests (`ohf-app` 58, `ohf-gui` 12, `ohf-l2` 36, `ohf-phy` 21, `ohf-proto` 8), workspace-wide `clippy -D warnings` 0 warnings, and local Python suites `test_phase3.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py` all PASS.

## Ground rules that apply to all of the above

- Keep Rust and Python behaviour identical unless a difference is deliberate; if it is, comment it in both places and record it here.
- Every fix gets a regression test that fails without the fix.
- Run `test --workspace` and the `ohf-l2`/`ohf-phy` clippy command on `random`, and the Python suites `test_phase3.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py` locally, before calling an item done.
