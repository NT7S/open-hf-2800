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

### Open items (not done) — in priority order

1. **Unbounded decompression of over-the-air data (Rust and Python).**
   - Where: `decompress_payload` in `native/crates/ohf-l2/src/cbor.rs` (`zstd::stream::decode_all`, zlib `read_to_end`), called from `deliver_stream_subframe_locked` in `engine.rs`; Python `decompress_payload` in `modem/open_hf_l2/cbor_codec.py` (`zlib.decompress`, `_zstd_decompress`).
   - Problem: a crafted subframe of a few kilobytes can expand to gigabytes, so any station that passes the session checks can exhaust the gateway's memory.
   - Fix: cap the decompressed size (e.g. the largest legal stream chunk times a safety margin, as a named constant shared by both languages). Rust: `zstd::bulk::decompress(data, cap)` or a `Read::take(cap + 1)` wrapper on both decoders, failing if the output exceeds `cap`. Python: `zlib.decompressobj().decompress(data, cap + 1)` and the zstd equivalent with `max_output_size`.
   - Done when: a test in each language feeds a small zstd and a small zlib bomb and gets an error (not a huge allocation), and normal compressed traffic still round-trips.

2. **The issue #39 stale-DISCONNECT exemption exists only in Rust, and is timer-based.**
   - Where: `transmit_wire` in `engine.rs` treats a DISCONNECT sent from idle within 10 s of `stale_disc_reply_mono` as an interrogation reply. Python's `_transmit_wire` in `modem/open_hf_l2/link_engine.py` (around the `is_reply` logic) still treats it as unsolicited, so Python unattended gateways outside the § 97.221(b) wide subbands still block it.
   - Problem with the timer: if BUSY holds the queued DISCONNECT for more than 10 s, it loses reply status and is blocked.
   - Fix: mark the queued control frame itself as an interrogation reply when `maybe_reply_stale_disconnect_locked` / `_maybe_reply_stale_disconnect_locked` queues it, and use that flag in `transmit_wire`, instead of the 10 s window. Do it the same way in both languages.
   - Done when: Rust and Python behave the same, and a test covers an unattended gateway outside the wide subbands replying to stale DATA, including the case where the reply is held more than 10 s.

3. **The engine has far fewer tests than Python.**
   - Rust `ohf-l2` has 7 large end-to-end tests plus 4 golden tests, and no unit tests in `src/`. Python covers the same engine with about 90 tests; `modem/tests/test_tx_queue_safety.py` alone has 35.
   - Fix: port `test_tx_queue_safety.py` first (TX queue expiry and ordering, URGENT preemption, hold/abort), then the engine parts of `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py` (`STREAM_RESUME`, partial resume), and datagram dedup. Prefer small focused tests over more end-to-end tests, so a failure points at one behaviour.

4. **Workspace-wide clippy fails on newer toolchains.**
   - `native/build_on_random.sh clippy --workspace --all-targets -- -D warnings` fails with 17 errors in `ohf-app` (`supervisor.rs`, `qsl.rs`, `config.rs`, `audio_select.rs`, `lib.rs`, `state.rs`, `diagnostics.rs`, `updater.rs`) and one in `ohf-proto` (`lib.rs`, "items after a test module"). Random reports clippy version 1.99, so these are probably newer lints. M2 didn't cause them, but the M2 commit message says "clippy -D warnings clean", which isn't true for the whole workspace.
   - Fix: clean them up (mostly `field_reassign_with_default`), or pin the toolchain with `rust-toolchain.toml` so results are reproducible.

5. **Minor (same in Python unless noted):**
   - `AutoFileReceiver` (`file_transfer.rs` / `file_transfer.py`) rewrites the whole `.part` file on every chunk, so disk writes grow quadratically with file size. It never checks received bytes against `hdr.size`, so the buffer can grow without limit. It silently overwrites an existing file with the same name. It keeps a file whose SHA-256 doesn't match (only flags `sha_ok=false`). Suggested: append to the `.part` file, cap at `hdr.size`, add a numeric suffix on name collisions, and save bad-hash files under a distinct name or not at all.
   - The `heard` station map and each stream's `rx_ooo` out-of-order buffer are never pruned, so a long-running gateway keeps growing. Suggested: prune `heard` by age/size and cap `rx_ooo` bytes per stream.
   - `recent_ack_req_dgrams` is never pruned (bounded by the 16-bit seq space, so low priority) and accepts a datagram SACK from any source. Python behaves the same.
   - A SACK whose `rec_gear` doesn't parse (e.g. `N4`–`N7` from the narrow flag with gear bits 4–7) is ignored safely but not logged.

## Ground rules that apply to all of the above

- Keep Rust and Python behaviour identical unless a difference is deliberate; if it is, comment it in both places and record it here.
- Every fix gets a regression test that fails without the fix.
- Run `test --workspace` and the `ohf-l2`/`ohf-phy` clippy command on `random`, and the Python suites `test_phase3.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py` locally, before calling an item done.
