# Notes for Gemini — v0.5.0 native core (`ohf-phy` M1, `ohf-l2` M2, `ohf-rig`/`ohf-modemd` M3)

Last updated 2026-12-10, after Claude's review of Milestone 3 (`feat/v0.5-ohf-rig-modemd`, commit `d10302f`) and the fixes committed with this file.

Branches stack in order: `feat/v0.5-ohf-phy` (M1) → `feat/v0.5-ohf-l2` (M2) → `feat/v0.5-ohf-rig-modemd` (M3), all on `main` at v0.4.0-beta.10 (`f05b4ae`). Do new work on `feat/v0.5-ohf-rig-modemd`.

## How to build and test

- **Native (Rust):** don't build on this laptop (ghostwheel); it has no cargo. Use the sync-and-build script, which rsyncs `native/` to `random` and runs cargo there:
  - `native/build_on_random.sh test --workspace --release`
  - `native/build_on_random.sh clippy --workspace --all-targets -- -D warnings`
- **`Cargo.lock` after dependency changes:** the sync is one-way, so when you add or change a dependency the lockfile updates on `random` only. Copy it back (`scp random:builds/open-hf-2800/native/Cargo.lock native/`) and check with `native/build_on_random.sh metadata --locked --format-version 1`. CI builds with `--locked` and fails on a stale lockfile.
- **Python:** most tests are plain scripts with an `if __name__ == "__main__":` runner; run them with the project venv, e.g. `.venv/bin/python modem/tests/test_m3_review_hardening.py`. Some files are pytest-style (`import pytest`, fixtures such as `monkeypatch`) and pytest isn't in the venv. Run those the way CI does, in a throwaway environment:
  `PYTHONPATH=modem:bench:sim uv run --no-project --python 3.12 --with numpy==2.5.5 --with pyserial==3.5 --with "zstandard>=0.22" --with "pytest>=8" python -m pytest -q modem/tests/<file>.py`
  That environment also exercises the PyPI `zstandard` fallback, which the venv (Python 3.15, stdlib zstd) never uses. Python tests can't run on `random`, because `build_on_random.sh` syncs only `native/`.
- **Golden vectors** (rerun an exporter only when the Python side changes on purpose):
  - `native/scripts/export_golden_vectors.py` → `native/test_vectors/golden_l1_l2_v2.json` and `rx_fixtures/*.cf32` (L1/L2 wire).
  - `native/scripts/export_busy_golden.py` → `native/test_vectors/busy_replay_golden.json` (BUSY detector). Its signal generator is mirrored line by line in `busy_golden_samples()` in `ohf-modemd/tests/modemd_integration_tests.rs`; change both together.
- **Proving a regression test works:** temporarily undo the fix, confirm the new test fails for the expected reason, then restore. Every fix below was checked this way.

## M1 (`ohf-phy`) — done

- The decoder crash on CRC-valid but inconsistent headers is fixed in Rust (`HarqPhyModem::expected_payload_blocks` + check in `decode_harq_baseband`) and in both Python decoders. Tests: `modem::tests::inconsistent_header_is_rejected_without_panic`, `modem/tests/test_header_consistency.py`.
- The six M1 review follow-ups were closed in `621ceaa`.

## M2 (`ohf-l2`) — done

- `3c8e532`: the engine now decodes with Python's settings (250 Hz CFO, 3 turbo passes).
- `a7ba7d4` (Gemini) closed the five review items: bounded decompression, flag-based stale-DISCONNECT interrogation reply (#39), 36 `ohf-l2` tests, workspace clippy clean, `AutoFileReceiver`/heard/out-of-order hardening. Claude re-reviewed and verified each one.
- `9af2aca` closed the re-review follow-ups:
  - senders refuse files over 16 MiB (`MAX_FILE_SIZE_BYTES`, now in `ohf-proto`), and receivers report an oversized header with a `start` + `error` event instead of stalling;
  - truncated zstd frames are rejected on both Python backends;
  - out-of-order chunks dropped by the 1 MiB cap are traced (queued while the lock is held, emitted after).

## M3 (`ohf-rig`, `ohf-modemd`) — review results

**Verified correct:**
- **BUSY detector (`busy.rs`):** matches Python bit for bit. On a 4-minute mixed recording, all 11,250 hops matched on every CSV value, at default settings and with `--sensitivity low --offset 1.5 --band "40m|narrow"`. This is now a committed test (below).
- **PTT watchdog:** same logic and 25 s default as Python, and wraps every soundcard backend.
- **Transmit path:** never keys while aborted, inhibited or closed; always unkeys; playback has a hard deadline.
- **rigctld PTT:** retries PTT-off 3 times; connections have read and write timeouts.
- **API:** all 29 commands match Python, including the unattended and TX Hold guards on `PTT_TEST` / `CALIBRATE_TX`.
- **KISS:** frame size is bounded.
- **Engine additions:** read-only accessors.

**Fixed (Rust and Python where both were affected), with tests:**

1. **SIGTERM left the radio keyed (important).** `ctrlc` was built without its `termination` feature, so on Unix SIGTERM (`kill`, systemd, OS shutdown) killed the daemon immediately: no engine stop, no PTT off, and the watchdog died with the process.
   - The feature is now enabled; SIGTERM, SIGHUP and SIGINT all take the clean shutdown path.
   - The handler is installed before `OHF_READY`, and a failure to install it is logged.
   - Under `nohup`, SIGHUP stays ignored: `ctrlc` replaces every disposition, so `main.rs` restores SIG_IGN when it was set at startup (uses `libc`).
   - Tests: `modemd_sigterm_and_sighup_take_the_clean_shutdown_path`, `modemd_under_nohup_ignores_sighup_but_stops_cleanly_on_sigterm`.
2. **Lenient boolean API fields.** Rust read any non-boolean as the default (`true` for `SET_IGNORE_BUSY`, which turned the busy override on); Python's `bool("false")` is `True`.
   - Both now use one rule: missing/null → default; `true`/`false` or `0`/`1` accepted; anything else is an error. Rust: `parse_opt_bool` + `req_bool!`/`req_opt_bool!`; Python: `_req_bool`.
   - Tests: `api_rejects_non_boolean_flags_instead_of_defaulting` (Rust), `test_m3_review_hardening.py` (Python).
   - Numeric fields are still lenient in Rust (wrong type → default, where Python raises). Nothing found is unsafe today, but new fields should parse strictly.
3. **PTT watchdog robustness (Rust).**
   - `PttWatchdog::new` returns `Result` and fails if its thread can't start, instead of running with no TOT.
   - The timeout callback and the forced unkey run under `catch_unwind`, and the watchdog's locks tolerate poisoning, matching Python's `try/except`.
   - Test: `ptt_watchdog_survives_panicking_callback_and_driver`.
4. **Unbounded line buffers.**
   - API lines are capped at `MAX_API_LINE_BYTES` = 32 MiB (a whole 16 MiB file is sent as one base64 `STREAM_DATA` line, ~22.4 MB).
   - Winlink control lines are capped at `MAX_TNC_CTRL_LINE_BYTES` = 4096.
   - Over the cap: error / `WRONG`, then disconnect.
   - Found while testing and fixed:
     - both API servers rescanned the whole buffer on every read, which made a large file line quadratic (over a minute in Rust); they now scan only new bytes, with 64 KiB reads;
     - Rust Winlink clients were never removed from the broadcast lists on disconnect, which left sockets open (`forget_client`).
   - Tests: `api_and_winlink_ctrl_line_buffers_are_capped` (Rust), `test_m3_review_hardening.py` (Python).
5. **Test coverage.** M3 had 11 tests for ~10,000 lines. Added: the BUSY golden parity test `busy_replay_matches_python_golden` (293 rows, exercising the tonal/peak/wideband branches; a 0.5 dB threshold shift causes 589 mismatches) and the tests listed above.

**Status:** all 155 workspace Rust tests pass on `random`; workspace clippy is clean; `Cargo.lock` passes `--locked`. Python: the standard suites plus `test_m2_review_hardening.py` and `test_m3_review_hardening.py` pass in the venv, and the 11 API/Winlink-related pytest files pass under pytest on Python 3.12 (99 passed, 1 skipped).

### Open items for M3

1. **Unit tests inside `ohf-rig/src` and `ohf-modemd/src`.** There are none; coverage is all integration tests. Good first targets: `kiss_decode_stream` edge cases (split frames, FESC at a buffer end, oversized frames), the Winlink `exec_cmd` parser, `parse_rigctld_caps`, CI-V/Kenwood frequency encode/decode round trips, `SincResampler`.
2. **Strict numeric API parsing in Rust** (see fixed item 2), so wrong-typed numbers error like Python instead of falling back to defaults.

## Ground rules that apply to all of the above

- Keep Rust and Python behaviour identical unless a difference is deliberate; if it is, comment it in both places and record it here.
- Every fix gets a regression test that fails without the fix.
- Before calling an item done: run `test --workspace` and workspace clippy on `random`; run the Python suites `test_phase3.py`, `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py` and `test_m3_review_hardening.py` locally; and sync `Cargo.lock` if dependencies changed.
