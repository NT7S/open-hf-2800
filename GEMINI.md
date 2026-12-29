# Notes for Gemini — v0.5.0 native core (`ohf-phy` M1, `ohf-l2` M2, `ohf-rig`/`ohf-modemd` M3, packaging M4, link quality, GUI coaching)

Last updated 2026-12-15, merging PRs #68, #73, #74, and #75 for `v0.5.2-beta.4`.

Branches stack in order: `feat/v0.5-ohf-phy` (M1) → `feat/v0.5-ohf-l2` (M2) → `feat/v0.5-ohf-rig-modemd` (M3) → `feat/v0.5-packaging` (M4), all on `main` at v0.4.0-beta.10 (`f05b4ae`). Do new work on `feat/v0.5-packaging`.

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
- **Arch package build on `random`** (it runs Omarchy, with cargo from rustup rather than pacman): copy the tracked files over (`git ls-files > /tmp/f && rsync -a --files-from=/tmp/f ./ random:builds/<dir>/`, then `git init && git add -A && git commit` there), run `packaging/arch/build_arch.py`, and if makepkg stops at "Missing dependencies: cargo", rerun `makepkg -f -d` in the work dir with `PATH="$HOME/.cargo/bin:$PATH"`. `random` has no `dpkg-deb`, so `.deb` builds are only checked in CI and by the layout unit test.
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

6. **Strict numeric API parsing in Rust (`api_srv.rs`).**
   - Added `parse_opt_u64`, `parse_opt_u16`, `parse_opt_u8`, `parse_opt_f64` and `req_*!` macros covering every numeric command field (`CONNECT`, `STREAM_OPEN`, `STREAM_DATA`, `STREAM_RESUME`, `DGRAM_TX`, `TX_CANCEL`, `SET_BUSY_SETTINGS`, `SET_TX_EXPIRE`, `GET_HEARD`, `BEACON_TX`, `BEACON_CONFIG`, `SET_FREQ`/`QSY`, `SET_WATERFALL_FPS`, `PTT_TEST`, `SET_TX_GAIN`, `CALIBRATE_TX`).
   - Also prevented a latent bug where `{"cmd":"SET_FREQ","freq_hz":"bad"}` silently cleared the manual dial frequency (`source: "cleared"`, `ok: true`) instead of returning an error, and kept numeric `"freq"` accepted like Python's `parse_freq_input_hz(str(raw_txt))`.
   - Tests: `parse_opt_numeric_helpers_enforce_types_and_ranges`, `handle_cmd_rejects_non_numeric_fields_and_preserves_state` (unit), `api_rejects_non_numeric_fields_instead_of_defaulting` (integration). Verified the test fails when `parse_opt_f64` is reverted to lenient parsing.
7. **Unit tests inside `ohf-rig/src` and `ohf-modemd/src` (+ `SincResampler` phase-drift fix).**
   - Added 8 unit tests in `ohf-modemd/src` (`api_srv.rs`, `kiss.rs`, `winlink.rs`) and 5 unit tests in `ohf-rig/src` (`ptt.rs`, `audio.rs`, `lib.rs`) covering `kiss_decode_stream` edge cases (split chunks, `FESC` at boundaries, `KISS_CMD_RETURN`, oversized frames & incomplete buffer cap), Winlink `exec_cmd` (all commands + narrow-locked `BW2300`/`BW2750` refusal), `parse_rigctld_caps`, CI-V BCD and Kenwood `FA` round-trips, `parse_freq_input_hz`, and `SincResampler`.
   - The new `SincResampler` streaming test caught floating-point phase drift (`2.2e-4` discrepancy between chunked and single-shot resampling across integer-sample boundaries) plus an asymmetric `+ht` endpoint tap; fixed in `ohf-rig/src/audio.rs` with exact integer rational phase tracking (`hist_idx` + `phase_num / fs_out`) and `-ht..=(ht + 1)` window bounds, making streaming bit-identical to single-shot with zero long-session drift.

**Status:** all 169 workspace Rust tests pass on `random` (`--release --locked`); workspace clippy is clean (`--all-targets --locked -- -D warnings`); `Cargo.lock` passes `--locked`. Python: all 7 local suites (`test_phase3.py`, `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py`, `test_m3_review_hardening.py`) pass in the venv.

## M4 (Packaging, Bundling & Cross-Platform Release Pipeline) — done on `feat/v0.5-packaging`

- **Version bump:** `native/Cargo.toml` (`0.5.0-beta.1`), `pyproject.toml` (`0.5.0b1`), `packaging/windows/open-hf-2800.iss`, and synced `native/Cargo.lock` (verified with `--locked`).
- **Runtime packaging hardening:**
  - `ohf-rig/src/rigctld.rs`: added Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) and Linux `PR_SET_PDEATHSIG(SIGTERM)` so hard-killing `ohf-modemd` automatically reaps managed `rigctld`.
  - `ohf-modemd/src/main.rs`: reads sibling `BUILD-VERSION.txt` (falling back to `CARGO_PKG_VERSION`) and logs `version` + `daemon_core: "native-rust"` in startup events.
  - `ohf-app/src/supervisor.rs` + `diagnostics.rs`: records `daemon_core` (`native-rust (ohf-modemd)` vs `python (ohf-daemon)`) in `ohf-report-*.zip`.
  - `ohf-modemd/src/telemetry_srv.rs` + `modem/tests/test_resource_budget.py`: fixed 6-byte `<HI` `ClientHello` typo in `test_resource_budget.py` (`<HH`) and aligned Rust `sub_reader_loop` with Python's tolerant handling of `MalformedPayload`/`UnknownMsgType` (`telemetry_server_tolerates_non_4b_client_hello_like_python`). Live resource check on compiled `ohf-modemd`: **0.4% avg CPU, 6.9 MiB RSS, 0.0 MiB growth, 181 OHFT frames**.
- **Windows packaging (`packaging/windows/`):** pure-Rust `ohf-gui.exe` + `ohf-modemd.exe` (`+crt-static` verified on both binaries via `dumpbin`) + Hamlib 4.7.2. Dropped PyInstaller, Python runtime, `build_portaudio.py`, `ohf-daemon.spec`, and `ohf_daemon_entry.py`. `[InstallDelete]` in `open-hf-2800.iss` cleans up legacy v0.4.x `ohf-daemon.exe` and `_internal\`. License audit verified 554 external crates with 0 copyleft-only crates (`option-ext` and `serialport` MPL-2.0 sources auto-bundled by `stage_licenses.py`).
- **Linux, Arch/Omarchy, ARM64 & macOS packaging:**
  - `packaging/linux/build_linux.py` + `ohf-modemd.service` + `modemd.env.example` (`.tar.gz`, `.deb`, `.AppImage` on x86_64; `.tar.gz`, `.deb` on ARM64 Pi 4/5).
  - `packaging/arch/PKGBUILD` + `packaging/arch/build_arch.py` (native `.pkg.tar.zst` with `SupplementaryGroups=audio uucp`, `vercmp`-clean `pkgver=0.5.0beta1`).
  - `packaging/macos/build_macos.py` (ad-hoc signed `open-hf-2800.app`, `.dmg`, `.tar.gz`).
- **CI & release workflows:** updated `.github/workflows/ci.yml` (added `libasound2-dev`/`libudev-dev`/`pkg-config`, workspace clippy, `--release` tests, native `ohf-modemd` resource-budget check, and live `modem/tests/test_rust_python_interop.py` UDP interop gate) and replaced `windows-release.yml` with unified 5-target `.github/workflows/release.yml` (`windows-x64`, `linux-x86_64`, `arch-x86_64`, `linux-arm64`, `macos-arm64`).
- **Status at `a161b09` (Gemini):** 170/170 workspace Rust tests pass on `random` (`--release --locked`), clippy clean, 15/15 packaging unit tests pass, live Rust ↔ Python UDP interop passes, live `ohf-modemd` resource budget passes, and all 7 Python suites pass locally.
- **Status after the review fixes:** 171/171 Rust tests and workspace clippy pass on `random`; 17/17 packaging unit tests; the 7 venv suites; the API/Winlink/packaging pytest set on Python 3.12 (118 passed, 1 skipped, 6 runs in a row); Rust ↔ Python interop against the packaged daemon; full Arch `makepkg` on `random`.

### M4 review (Claude, `a161b09`) — results

**Verified correct:** strict numeric API parsing in Rust; the `SincResampler` integer-phase fix (the `ht+1` tap is cut off by the window and every index stays in range); rigctld clean-up on Linux (`PR_SET_PDEATHSIG` fires when the spawning *thread* exits, and both spawning threads live until shutdown) and Windows (job handle not inherited); the Windows bundle (no PyInstaller/PortAudio/`ohf-daemon` left); GUI daemon discovery on every platform; every flag in the systemd unit. 170/170 Rust tests, clippy clean, CI green on all five platforms.

**Fixed (with tests where code changed):**
1. **Windows and GUI docs still told users to run `ohf-daemon`**, which no longer exists in the Windows bundle (the Start Menu "Windows Setup Guide" opens `WINDOWS.md`). `WINDOWS.md`, `docs/16-gui-operator-guide.md` and the README headless section now use `ohf-modemd`; the guide's from-source steps build both binaries, with the Python daemon as an option.
2. **Unconfigured service ran as N0CALL.** `modemd.env` now ships `CALLSIGN=` empty. systemd passes `${CALLSIGN}` as exactly one (empty) argument (checked with `systemd-run --expand-environment`), the daemon exits 2 ("--callsign is required"), and the unit has `RestartPreventExitStatus=2` so it doesn't restart-loop. CI installs each package and checks the empty `CALLSIGN` and exit status 2.
3. **Headless audio.** The service runs as a `DynamicUser` outside the desktop session, so it can't use PipeWire/PulseAudio or `default`; it needs an `hw:`/`plughw:` device that no desktop audio server holds. Documented in `modemd.env` and the README.
4. **`BUILD-VERSION.txt` not found in system packages.** `ohf-modemd` now also reads `<exe dir>/../share/open-hf-2800/BUILD-VERSION.txt`; the `.deb` and Arch packages install it there. Test: `build_version_reads_sibling_then_usr_share_then_falls_back`; also checked on a real Arch package.
5. **Release tag not checked against `native/Cargo.toml`.** Every job's version step now fails a tag build on a mismatch.
6. **Windows static-runtime check passed silently** when `vswhere`/`dumpbin` was missing; it now fails, and checks dumpbin's exit status.
7. **Arch source tarball packed untracked files** (a local run would have included operator data such as `ohf_qso_log.adi`). `build_arch.py` now packs `git ls-files` only (with `safe.directory` for the CI `builder` user). The PKGBUILD builds from `git+…#tag=v<ver>` (VCS sources use `SKIP` by convention, with `git` in `makedepends`); `_srcdir` lets `build_arch.py` swap in its local tarball and real sha256. Tests: `test_source_tarball_contains_tracked_files_only`, render test. A full `makepkg` (including `check()`) passed on `random`.
8. **`.deb` details.** Unit moved to `/usr/lib/systemd/system`; `postinst` reloads systemd and `try-restart`s on upgrade (never enables or starts on a fresh install); `prerm` stops it on removal; `postrm` reloads, and on purge removes the enable symlink; `Depends` adds `libegl1`. Test: `test_deb_tree_layout_and_maintainer_scripts` (stubs `dpkg-deb`).
9. **Python accepted what Rust rejects** (`"30"`, `1.0` for whole-number fields, out-of-range `pwr_dbm`). Python now uses `_req_uint` / `_req_float` / `_req_opt_str` with the same rules and messages as Rust, including that a bad `SET_FREQ` never clears the dial frequency. Test: `test_m3_review_hardening.py` (the same table as the Rust unit test).
10. **Interop test could hang** once a daemon logged ~64 KiB after `OHF_READY`. It now drains both daemons' output and prints the last lines on failure.
11. **Flaky `test_qso_beacon_aprs.py` monitor check** (found while verifying, about 1 run in 3 under load). The engine emits `SPOT_RX` before applying the monitor filter, so a late delivery of the earlier private message after `set_monitor_dgrams(True)` is legitimate. The test now waits for the message it sent.

**Not fixed:** on macOS there is no parent-death signal, so a hard-killed `ohf-modemd` leaves `rigctld` running; the next start reuses it as an external rigctld, so it recovers on its own.

### Open items for M4

1. **On-air and Raspberry Pi checks before tagging** (Jason): one two-rig contact between v0.5 and v0.4 through real soundcards (the cpal + resampler path has never been on air), and one run of the ARM64 `.deb` on a real Pi, including the headless service with an `hw:` device.

## Link quality (`ohf-bench`, ACM, CW notcher, `preview-*` tags) — review results

Reviewed `e05c51f..f11e0e0` (Claude, 2026-12-11): the `ohf-bench` virtual-time harness and scorecard, the `Clock`/`MonoTime` abstraction, ACM changes (hysteresis hold, survival-floor escape, fast QSB EWMA, multipath EVM margin, Doppler cap), robust SACK retry on peer NACK and duplicate DATA, the `G0` hold on narrow delay spread, the CW/carrier notcher, channel telemetry fields, the field-trial capture helper, `preview-*` release tags, and the test-port fix.

**Verified correct:** ACM and engine logic match between Rust and Python line for line; the SACK retry fires at most once per SACK (`retried`); intermediate HARQ NACKs now hold the gear (`rv_used=1`). The `G0` hold on narrow `tau_rms >= 2.25 ms` does not false-trigger: on narrow bursts from 0 to 30 dB, clean channels read 0 ms and a strong 2 ms echo reads about 1.1 ms. The `preview-*` workflow version checks match across jobs, and the updater skips preview tags. The `ohf-bench` crate was then reviewed separately (next section).

**Fixed (with tests):**
1. **The CW notcher broke low-entropy payloads at G3 and above (important).** There is no TX scrambler, so long runs of identical payload bytes put a spectral line in the symbol stream; `suppress_narrowband_qrm` took it for CW and notched the wanted signal. All-`0x00`/`0xFF` payloads, or 600 bytes with the first half zero, failed at G3–G7 even noiseless, while G2 and random data were unaffected; the threshold for a 600-byte G7 burst was 30–40% fixed bytes. Every RV failed the same way (LDPC parity of zero data is zero), so only an ACM drop to G2 recovered; a datagram without an ACK request was lost silently. Stream data is usually compressed first, but datagrams and `compressible=False` streams go on air raw. Fix (Rust `decode_harq_baseband`, Python `HARQPhyModem.decode_harq_baseband`): when the notcher fired, also prepare the un-notched stream. The fast path tries notched then un-notched; the soft-combining path combines each candidate into a copy of the HARQ entry, keeps the first that passes CRC, and otherwise keeps the candidate with the better post-EQ EVM. When the notcher doesn't fire, behaviour is unchanged. Tests: Rust `low_entropy_payloads_decode_despite_cw_notcher_false_trigger` (G3/G4/G7 fast path, plus G7 RV0+RV1 soft path) and `cw_notcher_still_rescues_random_payload_under_strong_carrier`; Python `test_cw_notcher_low_entropy_payload_fallback`. Both regression tests fail with the fallback disabled.
2. **Stale notcher doc comment** described a 256-point FFT, a ±4..±12 collar and a 6.5× threshold; it now matches the code (128 points, ±2..3, 4×) and records the low-entropy caveat (Rust and Python).
3. **`h_profile_db` logged with f32 noise in Rust** (`-1.2000000476837158` vs Python `-1.2`): serde_json stores f32 as `f as f64`. Values are now widened and rounded to 0.1 in f64. Test: `rx_channel_fields_log_h_profile_without_f32_noise`.
4. **Preview packages sorted above the release they preview.** `preview-0.5.0-beta.1-2` mapped to `.deb` `0.5.0~beta.1-2` (Debian revision `2`, above `0.5.0~beta.1`) and Arch `0.5.0.beta.1.2` (above `0.5.0beta1`), so package managers would never upgrade a tester to the real release. Now `0.5.0~beta.1~2` and `0.5.0beta1pre2`; dev-build mapping is unchanged. Tests in `test_packaging_helpers.py`, including real `vercmp`/`dpkg --compare-versions` checks when those tools exist (`vercmp` checked on `random`; `dpkg` runs in CI on Ubuntu).

**Not changed:**
- The header decode also runs through the notcher but has no un-notched retry, because `decode_header_with_combining` mutates the header soft buffer. Header content is high-entropy, and no false trigger was seen in testing.
- The updater compares against `CARGO_PKG_VERSION`, so a preview build reports the same version as the release and is not offered it, exactly like dev builds.
- Python and Rust compute the fast-path `est_noise_var` differently (telemetry only; nothing reads it yet).
- The ACM hysteresis hold ignores a one-gear-lower peer recommendation that comes from the EVM or Doppler caps while the sender's SNR is in band. This is harmless because it only holds on clean RV0 ACKs.

## `ohf-bench` (simulator, capacity rungs, on-air scorecard) — review results

Reviewed the `ohf-bench` crate from `e05c51f..f11e0e0` (Claude, 2026-12-11).

**Verified correct:** Shannon fading capacity, the PPV complex-AWGN formula, Eb/N0, the PRNG, Watterson normalisation and continuous phase, and duplex timing (turnaround, air time, propagation delay). `exact_burst_duration_sec` matches real `encode_harq_burst` durations exactly (G0/N1/G1/G2/G4/G7, 32–1000 B, RV0/RV1). The session-log parser reads the same keys the Rust and Python loggers write. Running one scenario on four threads at once with the same seed does not collide on the temp directory.

**Fixed (with tests; each fails without its fix):**
1. **Header-only bursts counted as decodes.** The engine also fires `on_burst_telemetry` for `HDR_ONLY` bursts (payload CRC failed), and the runner recorded any burst with a header. That inflated `rx_ok_fwd`/`rx_ok_rev` and the RV/gear histograms, and lowered `failed_fwd` and `harq_retry_air_sec`. A new helper, `decoded_burst_rec`, records only bursts whose payload passed CRC. Test: `hdr_only_bursts_are_not_counted_as_decodes`.
2. **`sack_wire_bytes()` was 36 B; a real compact SACK is 32 B** (24-byte header + 8-byte body). The extra 4 bytes spilled into a second codeword, adding 0.16 s per SACK on G2 and 1.2 s on N1 and pushing the Genie-L2 ceiling too low. Test: `sack_wire_bytes_matches_real_compact_sack` (packs a real SACK with `pack_l2_frame` and checks the airtime against the encoder). Adds `ciborium` as a dev-dependency, which needed one new line in `Cargo.lock`.
3. **Grading a single sender log scored the partner's SACKs as the transfer** (3 G4 bursts graded as 11 bps, G2, `completed=true`). `grade_on_air_qso` and `run_digital_twin` now return `Result`. They refuse a receiving-side log that has decoded SACKs but no decoded data (that is, the sender's log, or two logs passed in the wrong order), and a log with no received data at all. Only `DATA`, `DATA_BURST`, `DATA_BURST_PARTIAL`, `DGRAM` and header-only bursts are graded; control frames never are. The CLI prints the reason and exits 2. Doc 18's one-ended section now says to pass the receiving station's bundle. Test: `single_log_grading_refuses_sender_log_and_grades_receiver_log`.
4. **The VOACAP input file always said June 2026.** `PropagationQuery` gains `utc_year_month` (`serde(default)`), filled from the first log timestamp (`ParsedSessionLog.start_utc_year_month`), else the current month. 00 UTC now maps to VOACAP hour 24 instead of 1. Each run gets its own temp directory. Test: `voacap_deck_uses_qso_month_and_midnight_hour`.
5. **Zip entries were read with no size limit.** Bundle entries are now read through `read_text_capped`, which allows 256 MiB for the session log and 4 MiB for `report.json`, so a hostile or corrupt bundle cannot exhaust memory. Test: `oversized_bundle_session_log_is_refused_not_read_whole`.

**Not changed (design choices / nits):**
- On-air grading marks `completed`/`sha256_ok` once any burst decodes, and assumes all target bytes were delivered.
- Magic constants: `loss_acm × 0.65`, `shannon_pep = rx × 1.15`, and the twin's narrow PEP offset `(snr − 7.8) + 6`.
- PPV is averaged per frequency bin, which is debatable for SC-FDE.
- The Watterson tail is truncated before padding.
- Fast-forwarding past busy windows looks only at A's windows.
- `timeout_count` counts long idle gaps as timeouts.
- `max_ticks = 4000` ends a run without saying so.
- The `normal_inv_cdf` doc comment says Acklam, but the code uses Newton iterations.

## GUI coaching (`feat/v0.5-gui-coaching`) — review results

Reviewed `0eaf26f` (sounder header-CRC gate, low-SNR CIR denoising, debiased Doppler coherence, kiwirecorder `--ncomp`) and `03b08ad` (coaching pills, H(f) sparkline, channel-health strip, post-QSO efficiency summary) on top of `main` (Claude, 2026-12-11).

**Verified correct:**
- The debiased coherence is identical in Rust `measure_uw_channel_metrics` and Python `BenchModem`.
- The capacity math moved into `ohf-proto::capacity` byte for byte.
- `rx_channel_seq` and `peer_report_seq` are bumped at the same points in Rust and Python.
- The capture-script changes are sound.
- **TX DRIVE HOT** behaves well on simulated rigs (Rapp PA presets, G3/G5/G7, 14–35 dB). It never fires on a clean linear, Class AB or DPD rig, where the SNR–EVM gap stays at +1 to +2.5 dB, or more only where EVM is already better than −26 dB. It does fire on `OverdrivenAlc` from about 22–26 dB SNR.

**Fixed (with tests; each fails without its fix):**
1. **NARROW IF FILTER fired on ordinary multipath and missed real narrow filters (important).** The old check latched after three bursts in a row with a ≥6 dB edge drop.
   - *False alarms:* a 0.5 ms two-path echo with no filter (close to the ITU "quiet" channel) latched it in every seed. Any echo at a fractional-symbol delay rolls off the band edges of the symbol-rate H(f) whenever it adds in phase with the main path, and those bursts also read as near-zero delay spread.
   - *Misses:* the bench IF model's 2.4/2.2 kHz filters only drop the edge bins 1.5–3 dB, so only 1.8 kHz was caught.
   - *New `IfFilterDetector` (`ohf-app::coaching`), which requires all of the following over a 30-burst window (24 minimum):*
     - the window's *median* delay spread is ≤ 0.05 ms (bursts are not gated one by one, which would keep exactly the filter-like bursts);
     - the linear-power-averaged profile has a flat center (≤ 1.5 dB spread) and monotonic edge roll-off: one edge ≥ 2.0 dB, or both ≥ 1.2 dB;
     - each edge counted rolls off (≥ 0.8 dB) on ≥ 75 % of the window's bursts individually;
     - it clears when both edges slope < 0.9 dB, and resets on a QSY of 500 Hz or more.
   - *Validation (bench, G4, 10/15/25 dB):* it fires for 2.6, 2.4, 2.2 and 1.8 kHz and for 2.4 kHz shifted 200 Hz. It is silent with no filter, 3.0 kHz, 2.8 kHz and 2.8 kHz shifted 300 Hz (one borderline seed at 15 dB), and across 54 two-path runs of 90 bursts (0.1–1 ms, 0.05–1 Hz). Known miss: a 2.4 kHz filter combined with a 0.5 ms echo.
   - *Tests:* `ohf-bench/tests/coaching_detector_tests.rs`, end to end through the real decoder (`ohf-app` is now an `ohf-bench` dev-dependency, one new `Cargo.lock` line). They fail with the old-style settings. Also the `ohf-app` unit tests `narrow_if_filter_latches_on_window_average_and_resets_on_qsy` and `narrow_if_filter_ignores_intermittent_multipath_bowls`.
2. **G0 width parity.** *Corrected 2026-12-12:* this item was wrong as first committed. Rust `GearId::is_wide()` treats G0 as **narrow** (400-baud waveform), so the original Python G1–G7 list was right. `link_engine.gear_is_wide` now returns True for G1–G7 only. Test: `test_coaching_status_fields_match_rust`.
3. **Python `_status_change_key` ignored the coaching counters**, so new readings waited up to 2 s for the periodic resend. It now includes `rx_channel_seq` and `peer_report_seq` (same test).
4. **Health strip said "Fast Doppler (gear capped)" from 2.0 Hz**, but ACM only caps when coherence < 0.935 (about 2.2 Hz), in wide mode, at SNR ≥ 8 dB. It now says "(gear capped)" only under those conditions, and plain "Fast Doppler" otherwise. The narrow sparkline tooltip now says 400 Hz. Test: `channel_health_explains_acm_hold_reasons`.
5. **Session efficiency summary:**
   - it was seeded with the last SNR heard before the session; now it uses only readings that are new in a snapshot;
   - `completed` was true for any ended session; now there are `ended`, `completed` (false for `timeout`/`aborted`) and `end_reason`, and a lost link reads "(link lost)";
   - the GUI's Last/Live label uses `ended`.
   - Test: `session_summary_ignores_pre_session_snr_and_flags_link_loss`.

**Not changed:** the session's elapsed time includes any period the GUI lost contact with the daemon (the QSO was still running). The TX-drive check excludes G0, as before.

## Skywave ACM fixes (`9b8c724`, `feat/v0.5-skywave-acm-fixes`) — review results

Reviewed by Claude on 2026-12-12: the N1 bridge on the wide ladder, the asymmetric SACK gear upgrade, the DATA post-SACK yield, and caller/responder retry separation.

**Verified:**
- Rust and Python match.
- On the new `asymmetric_skywave_qrp_to_beam` scenario, the parent engine reaches 17 bps and does not finish; `9b8c724` reaches 23 bps and passes; with the fixes below it reaches 26 bps.
- The core and stress scorecards are bit-identical before and after. Note that they never reach G0/N1 or several losses in a row, so they don't test these paths.

**Fixed (with tests):**
1. **Loss cascade.** Inserting N1 into the ladder made one lost burst at G2 drop to narrow N1, because the cascade counted ladder positions. The cascade (`AcmController::loss_rungs` / `ACMController._loss_rungs`) now skips N1 on the wide ladder, so it is exactly as before N1 was added (G2→G1→G0, G4→G2→G1→G0). A loss at N1 drops to G0, and N1 is entered only on SNR or the peer's recommendation. Tests: the `acm.rs` ladder test and `test_loss_cascade_skips_n1_bridge`.
2. **Asymmetric SACK upgrade on stale data.** The upgrade now requires an outbound SNR report from the peer within `SACK_UPGRADE_MAX_REPORT_AGE_SEC` (120 s). After a duplicate shows a faster SACK was lost, it stays off until a newer report arrives. Before, every new frame tried G1 again. Tests: the engine skywave test and the Python test, sections 2c.
3. **SACK feedback that matched no in-flight frame skipped the 7.8 dB correction.** A report on one of our G0/N1 SACKs now goes onto the wide ACM scale, and it also counts as an outbound report. Tests: Rust skywave test, and Python 2d (fails without the fix).
4. **N1 thresholds on the wide ladder** are now the narrow ladder's N1 values minus 7.8 dB: min −2.8, upshift −1.3 (were −3.5 / −2.0).
5. **Mixed versions.** An older peer ignores a wide-session `rec_gear` of N1 and holds its gear. Stations now set `FLAG_WIDE_N1_BRIDGE` on CONNECT and CONN_ACK. This reuses the FIN bit, which nothing reads on those frames, because a meta entry would push both frames into a longer G1 burst (+0.3 s each). Peers that don't set it get G0 instead of N1. Tests: the `l2_engine_tests` handshake, the Rust and Python rec-gear checks, and `test_connect_handshake_advertises_wide_n1_bridge`.
6. `test_skywave_acm_fixes.py` now runs in CI.

**Not changed:** with the default 4 s ACK timeout, the responder retries 1.2–2.0 s after the caller. That is shorter than a G0 (7.9 s) or N1 (2.7 s) burst, so collision avoidance still depends on the busy detector catching the caller's retry.

## v0.5.1 cross-platform updater (`feat/v0.5.1-cross-platform-updater`) — review results

Reviewed `0e73c14` (one-click updater for Linux AppImage/.deb/Arch/tarball and macOS `.app`) and `c2bc44c` (right-edge clipping fix) against `main` (Claude, 2026-12-12). Fixes are in `7675172`.

**Fixed (with tests where the code allows):**
1. **.deb/Arch upgrades closed the app and never reopened it (important).** The relaunch path came from `std::env::current_exe()` *after* `pkexec apt-get/pacman` had run. On Linux that reads `/proc/self/exe`, which becomes `/usr/bin/ohf-gui (deleted)` once the package manager replaces the file, so the spawn failed, `let _ = cmd.spawn()` hid the error, and `Relaunching` still closed the window. The path is now resolved before `before_replace()`, passed through `strip_deleted_exe_suffix`, and a failed relaunch is returned as an error. Test: `strips_deleted_suffix_from_replaced_exe_path`.
2. **Verified packages were staged in shared `/tmp` before a root install (important, security).** `temp_dir()/open-hf-2800-update` is shared on Linux, so another local user could pre-create it and swap the `.deb`/`.pkg.tar.zst` between the SHA-256 check and `pkexec`. New `default_update_stage_root()`: `$XDG_CACHE_HOME/open-hf-2800/updates` (falling back to `~/.cache`), `~/Library/Caches/open-hf-2800/updates` on macOS, `%TEMP%` on Windows (already per-user). On Unix both levels must be plain directories (not symlinks) and are chmodded to 0700; chmod fails for a non-owner, which doubles as the ownership check.
3. **`detect_install_kind()` spawned `pacman` and `dpkg-query` every frame (important).** It is called from the Setup tab and the update modal on every repaint, and for binaries under `/usr` or `/opt` it now probes the package managers; `dpkg-query -S` scans every package's file list. The result is now cached in a `OnceLock` (`detect_install_kind_uncached` holds the old body). Don't call it from a hot path without that cache.
4. **A canceled or failed apply left the modem stopped (important).** `before_replace()` (save config + `stop_or_disconnect`) runs before `pkexec`, so dismissing the polkit prompt took the station off air with no notice. `install_available_update` now records whether the modem was connected or connecting when `before_replace` ran, and calls `start_or_connect()` again on any result other than `Relaunching`. Also, `replace_dir_tree_atomic` was not atomic: it renamed files one at a time, so a failure partway left a mix of versions. It now stages every file first and renames only when all staged cleanly; a staging failure removes the temp files and leaves the install unchanged. Test: `tree_replace_leaves_install_unchanged_when_staging_fails`.
5. **Linux relaunch raced the old process (important).** AppImage, tarball and package installs spawned the new `ohf-gui` immediately, while the old one was still running and about to save config on close and release audio/serial/PTT handles. Windows (Inno `/relaunch`) and macOS (helper waits on the pid) already waited. Linux now uses `spawn_relaunch_after_exit`, which runs `RELAUNCH_AFTER_EXIT_SCRIPT` under `/bin/sh`: it polls `kill -0 <pid>` for up to 30 s, then `exec`s the new binary with the forwarded `--profile` args. Test: `relaunch_helper_waits_for_parent_then_execs_program` (it reaps its stand-in process on a thread, because an unreaped zombie still answers `kill -0`).
6. **macOS relaunch dropped `--profile`.** `MACOS_SWAP_HELPER_SCRIPT` now does `shift 4` and passes any remaining args with `open -a "$target_app" --args "$@"`; the Rust side appends `forward_profile_args()`.

7. **Misleading `pkexec` exit-127 message.** `describe_pkexec_failure` now distinguishes exit `126` (administrator authorization canceled) from `127` (no polkit authentication agent running, e.g. Hyprland/Omarchy without `hyprpolkitagent`). Test: `pkexec_failure_distinguishes_cancel_from_missing_agent`.
8. **Fallback checksum filenames ignored `arch`.** `InstallKind::fallback_checksums_filename()` now derives `SHA256SUMS-arch-aarch64.txt` / `SHA256SUMS-arch-x86_64.txt` for `LinuxArchPkg` and `SHA256SUMS-macos-arm64.txt` / `SHA256SUMS-macos-x86_64.txt` for `MacOsAppBundle`. Test: `fallback_checksums_filename_tracks_architecture`.
9. **macOS CI timing flake in `ptt_watchdog_survives_panicking_callback_and_driver`.** Replaced fixed `400 ms` / `450 ms` sleeps in `ohf-rig/tests/rig_and_busy_tests.rs` with bounded polling (`wait_for_watchdog_trip`, 20 ms interval, 3 s deadline).

**Status after the fixes:** workspace clippy clean on `random` (`--all-targets --locked -- -D warnings`); all workspace tests pass on `random` (`--release --locked`). Both shell helpers were also run by hand with `sh` (the macOS one with `OHF_UPDATER_SKIP_RELAUNCH=1`). No updater flow has been exercised end to end on a real install yet.

**Not fixed (open items):**
1. **End-to-end checks before tagging v0.5.1** (Jason): one real update on each install kind — AppImage, `.deb` (x86_64 and a Pi), Arch package, Linux tarball, macOS `.app` — from the previous beta, confirming the app relaunches on the same profile and the modem comes back.

**Patterns to keep for future updater work:**
- Never trust `current_exe()` after something may have replaced the binary; resolve paths first.
- Anything a root process will read must come from a directory only the user can write.
- Any apply step that runs after `before_replace()` must either relaunch or put the modem back.
- Relaunch only after the old process has exited.

## `ohf-tui` terminal UI (PR #51, `feat/v0.5.1-ohf-tui`) — review results

Reviewed `238aa65` (Claude, 2026-12-13) against Gemini's focus list: terminal and signal lifecycle, config and CLI semantics, slash commands and keyboard UX, and the parity contract plus 5-platform packaging. Fixes are in `5039588` (blocking) and `dea5720` (minor).

**Verified correct:**
- `TerminalGuard` restores raw mode and the alternate screen on normal exit and on early `?` returns. SIGTERM/SIGHUP (via `ctrlc`'s `termination` feature) stop the loop cleanly, and Ctrl+C arrives as a key in raw mode and quits.
- Command-line editing is UTF-8 safe (`prev_char_boundary` / `next_char_boundary`); `/file`, `/qsy`, `/cq` and `/diag` slice only after ASCII command names.
- `/qsy` absolute, band and `+/-` offset parsing; `parse_qsy_input_hz` moved into `ohf-app` unchanged.
- Packaging: AppImage `AppRun --tui`, the Inno shortcut (`ohf-tui.exe --local`), macOS `codesign --deep` (covers the extra binary in `Contents/MacOS`), and .deb/Arch contents with CI `--help` checks.
- The heard list (`BTreeMap`) iterates in the same order in `ui.rs` and `app.rs`, so the selected row is the station Enter connects to.

**Fixed — blocking (`5039588`, with tests):**
1. **Quitting the TUI shut down the remote daemon (important).** `AppController::drop` → `stop_or_disconnect()` sent `ControlCmd::Shutdown` on any connection. `ohf-modemd` honours SHUTDOWN in every mode, and the systemd unit only restarts on failure, so pressing `q` in an SSH session to a headless Pi took the station off air. Setup save/reconnect and in-app updates did the same. `stop_or_disconnect` now sends SHUTDOWN only when this client supervises the daemon; a remote attach just closes the connection. This also changes `ohf-gui` in Remote mode. Test: `remote_attach_never_sends_shutdown_on_reconnect_or_exit`.
2. **CLI attach overrides were written into the shared profile (important).** Without `--local`, `apply_to_config` forces Remote and the default host/ports, and Setup save wrote that to the `client.toml` that `ohf-gui` shares, so the GUI next started in Remote mode against 127.0.0.1. `main` now records `ConnSettings` as loaded from disk; Setup save writes those back unless the operator changed that field on the Setup tab (`ConnEdits`), then restores the live session values for the reconnect. Test: `save_keeps_profile_attach_settings_unless_edited_in_setup`.
3. **Updating from the TUI relaunched the GUI, or a TUI that could not get the terminal back (important).** The relaunch paths were GUI-only (AppImage without `--tui`, `app_dir/ohf-gui`, `open -a`, Inno `/relaunch=1` → `ohf-gui.exe`), and on .deb/Arch the detached helper started `ohf-tui` as a background job after the shell had taken the terminal back. New `AppController::set_update_relaunch(bool)` (default `true`) is passed to `apply_verified_update(.., relaunch, ..)`. With `false` the update applies, nothing restarts (no relaunch helper, no `/relaunch=1`, `OHF_UPDATER_SKIP_RELAUNCH=1` for the macOS swap helper), and the detail says to start the program again. `ohf-tui` turns it off, exits on `update_restart_requested`, and prints the detail after restoring the terminal. Tests: `tarball_update_without_relaunch_applies_and_asks_user_to_restart`, `inno_args_add_relaunch_only_when_requested`.
4. **Newest chat/log lines hidden when earlier lines wrapped (important).** Scroll limits counted logical lines while the paragraphs wrap. `scroll_top_for_bottom_offset` now uses `Paragraph::line_count` (ratatui feature `unstable-rendered-line-info`; no `Cargo.lock` change). Test: `newest_chat_message_stays_visible_when_long_messages_wrap`.

**Fixed — minor (`dea5720`, with tests):**
5. **One keystroke could key PTT, install an update or drop a link.** On the Setup tab, `t` and `u` (when an update is available) now need a second press within 3 s (`CONFIRM_WINDOW`), and so does `s` / Ctrl+S while a link is up. Any other key cancels. Test: `radio_affecting_setup_keys_need_a_second_press`.
6. **Diagnostics export held the `AppState` and daemon-log locks during the zip write.** `ohf-app` now splits it into `capture_diagnostics_snapshot` (under the locks) and `write_diagnostics_bundle` (no locks); `export_diagnostics_bundle_to` combines the two, so `ohf-gui` behaves as before. The TUI uses `commands::export_diagnostics_unlocked`. The write still runs on the TUI's input thread, but telemetry threads no longer stall behind it. Covered by the existing `diagnostics_bundle_packs_json_logs_and_wavs`.
7. **A background-thread panic left the TUI drawing into a restored terminal.** The panic hook now restores the terminal only for a panic on the main (UI) thread. No automated test.
8. **Input line.** The cursor uses display width (emoji/CJK count 2 columns), the line scrolls horizontally to keep the cursor visible (`input_view`), and unbound Ctrl/Alt chords (Ctrl+W, Ctrl+U) no longer type their letter in Command or Setup-edit mode. Tests: `input_view_tracks_display_width_and_scrolls_to_the_cursor`, `unbound_ctrl_and_alt_chords_do_not_type_letters`.
9. **CQ without a callsign.** `/cq`, `/autocq start` and the Rapid QSO `c`/`a` keys refuse to transmit while the callsign is blank or the `N0CALL` placeholder. The `c`/`a` keys previously dropped error outcomes; they now show them. Test: `cq_and_autocq_refuse_to_transmit_without_a_callsign`.
10. **Flaky test found while verifying.** In `tui_attaches_remotely_receives_status_and_ohft_and_dispatches_commands` (from `238aa65`), the fake daemon stopped reading at ABORT. `set_freq_hz` and `abort_link` send from different threads, so ABORT sometimes arrived first and SET_FREQ was never read (about 1 run in 8). The fake now reads until it has seen both; 25 runs in a row passed.

**Status after the fixes:** workspace clippy clean on `random` (`--all-targets --locked -- -D warnings`); 251/251 workspace tests pass on `random` (`--release --locked`). Fixes 1, 4, 5, 8 (Ctrl chords) and 9 were each checked by undoing the fix and confirming the test fails. Only Linux was built; the Windows and macOS parts of fix 3 are checked by CI only.

**Open items:**
1. **Update relaunch on Windows from the TUI:** with `/relaunch=1` dropped, the installer runs silently after the TUI exits. Check on a real install that `/CLOSEAPPLICATIONS` doesn't stall on a console window, and that the printed message appears before the terminal closes when launched from the Start Menu shortcut.
2. **`render()` still holds the state and daemon-log locks for each draw.** That is short, but with large chat histories, consider snapshotting the few fields each tab needs.
3. **End-to-end checks before tagging** (Jason): `ohf-tui` over SSH against the Pi's systemd service (attach, chat, `/qsy`, quit; the service must keep running), and `ohf-tui --local` on Windows from the Start Menu shortcut.

**Patterns to keep for future frontend work:**
- A client may only shut down a daemon it spawned.
- Session-only CLI overrides must never reach a saved profile.
- Anything that restarts the program must know which frontend it is restarting, and a terminal program can't be relaunched by a detached helper.
- Scroll limits must count rendered (wrapped) rows.
- Single keys that transmit, install or drop a link need a confirmation.

## v0.5.1 telemetry & docs (PR #55, `feat/v0.5.1-telemetry-and-docs`) — review results

Reviewed `efafe70` (Claude, 2026-12-13) against Gemini's focus list: FLRIG `rig.get_xcvr` probing, the telemetry schema and Python parity, the diagnostics `cat_rig_name` fallback, and the v0.5.1 / v0.5.2 docs split. All fixes are in `0248756`.

**Verified correct:** `tx_check_report` only logs valid wide-gear reports, with the same bounds as `TxQualityMonitor::record`; the `f64` rounding of `best_evm_db` (via `f32`) gives one decimal; the scorecard `rig_model` fallback; the roadmap's v0.5.1 / v0.5.2 split.

**Fixed:**
1. **TUI docs listed commands that don't exist (important).** `docs/16` and `docs/08` documented `/qsl`, `/report`, `/gear`, `/slot` and `/override`; README/WINDOWS said `/update install`. The list now matches `ohf-tui/src/commands.rs` (`/update-install`, `/diag`, `/busy`, `/ignore-busy`, `/tx-gain`, `/tx-expire`, `/cancel`, `/clear-heard`, `/ptt-test`, ...). When you change slash commands, update docs/16 §5a from the `match` arms.
2. **Setup `u` was documented as "Calibrate TX".** It installs an available update. The text now also says `s` asks for confirmation only while a link is up.
3. **CI-V map.** 0x8E is the IC-7850/7851 and 0x96 the IC-R8600 (was 0x96 → IC-7850/7851). Please re-check the rest of the table against Icom's or Hamlib's defaults if you have a better source.
4. **Rig identity reported with CAT down.** CI-V and Kenwood names come from settings, so a radio that was off still got labelled (default 0x94 → "IC-7300"), and diagnostics auto-filled `rig_model` with it. `CatPoller::status` (Rust and Python) now returns `cat_rig_*` only while CAT is live, and diagnostics auto-fill only from a live link. Tests: `flrig_rig_name_retries_failed_probes_and_follows_reconnects` (end), `diagnostics_bundle_falls_back_to_cat_rig_name_and_exports_tx_check` (CAT-down half).
5. **`startup` `cat_rig_*` was always null** (logged before the first CAT poll). Removed from `startup`; `tx_check_*` and `shutdown` carry it, and the docs say so.
6. **FLRIG probe.** One failed `get_vfo` cleared the name (logs flapped to null) and a timed-out `get_xcvr` was never retried. Now any answer, even a fault, settles the probe; Err is retried up to `FLRIG_XCVR_MAX_TRIES` (3) per connection; a `get_vfo` failure only re-arms the probe. Tests: `flrig_xcvr_reply_parsing_rejects_faults_numbers_and_non_strings`, `flrig_rig_name_retries_failed_probes_and_follows_reconnects`.
7. **Python parity.** Python now has the FLRIG `get_xcvr` probe, `civ_addr_rig_name` / `CivPtt.rig_info`, `narrow_only` in `startup`, and the shutdown summary fields (`cli.shutdown_summary`). Rust `dial_freq_hz` in `tx_check_*`/`shutdown` is now an integer like Python's. Tests: `test_flrig_rig_name_probe_civ_names_and_cat_gating`, `test_shutdown_summary_matches_modemd_fields`.

**Status:** workspace clippy clean and 258/258 workspace tests on `random`; the seven Python suites from the ground rules plus `test_tx_check.py` pass locally. Fixes 4 and 6 were checked by undoing them and confirming their tests fail.

**Open items:** check the rig names on real hardware (FLRIG with a Yaesu, CI-V IC-7300/IC-705, rigctld) in a beta report; consider a one-time `cat_identified` event if analysis needs the rig before the first `tx_check_report`.

## v0.5.2 bandplan profiles (`feat/v0.5.2-bandplan-profiles`) — review results

Reviewed the uncommitted working tree on `feat/v0.5.2-bandplan-profiles` (base `8854037`; Claude, 2026-12-13). Fixes are in the same working tree. Commit `profiles/`, `ohf-proto/src/bandplan.rs` and `ohf-app/src/profiles_sync.rs` with it: the build reads `profiles/*.toml` at compile time.

**Fixed:**
1. **Image transfers blocked on US data frequencies (important).** `req_mode` sent `StreamId::Image` to `EmissionMode::Image`, and the us-fcc data segments list only `data` (legal), so every image burst at e.g. 14.115 MHz was refused. The old Rust and the Python code never mode-checked image. `segment_allows_mode` now lets a data segment carry image. Test: `us_image_stream_allowed_in_data_segments_like_python`.
2. **API file read (important, security).** `SET_PROFILE {"profile_id": "/any/path"}` went through `resolve_profile_arg`, which loads paths, and the TOML parse error echoed the file's contents back to the client. The API now uses the new `resolve_profile_id`, which accepts only valid slugs through the registry. Paths stay limited to the `--profile` CLI flag. Tests: `api_set_profile_narrow_only_and_enforce_bandplan` (path cases), `three_tier_precedence_and_validation`.
3. **Unattended limits could be lifted at runtime (important, safety).** `set_profile` swapped the profile on an `--unattended` daemon, and `unrestricted` marks every segment `unattended = "wide"` (an inline profile could also set `unattended_vhf_above_hz = 1`). `set_profile` now refuses any profile different from the active one while unattended. Re-pushing the identical startup profile, as the GUI does on connect, still works. Test: `unattended_engine_refuses_live_profile_change`.
4. **Modem failed to start with an unknown saved profile (important).** modemd exits 2 on an unresolvable `--profile`, while the app silently showed us-fcc. `SupervisedDaemon::spawn` now passes the ID the app actually resolves (`with_resolvable_profile`) and logs a note. Test: `daemon_gets_resolvable_profile_when_saved_one_is_missing_or_invalid`.
5. **Offline `/narrow on` became a hard lock (important).** With no modem, `set_narrow_only_live` wrote `config.narrow_only` (Setup's permanent option), which the next start passes as `--narrow-only`, i.e. `narrow_locked`. It also claimed "saved" without saving. Offline, it now changes nothing and says so. Test: `offline_narrow_toggle_does_not_become_setup_narrow_lock`.
6. **Stale verified profile shadowed a newer built-in (important).** `load_tier_dir` now skips a Verified profile whose `revision` is older than the built-in one (with a load warning). Custom still always wins. Test: `three_tier_precedence_and_validation` (stale-copy part).
7. **Profile sync.** It replaced the live registry with one loaded before the sync, so a custom profile saved meanwhile was lost, and it never re-pushed an updated active profile to the daemon. The new `AppState::apply_profile_sync_outcome` reloads the live registry and returns the active profile to push (`push_profile_blocking`). Test: `profile_sync_reloads_live_registry_and_pushes_updated_active_profile`.
8. **Explicit `--id-interval-sec` overwritten by profile switches.** The engine now remembers whether the interval came from the profile (`id_interval_from_profile`, the 540 s default) and only then follows the new profile. Added `OpenHFLinkEngine::id_interval_sec()`. Test: `explicit_id_interval_survives_live_profile_switch`.
9. **Python parity.** The supervisor passes `--profile` to whichever daemon it launches, so the Python daemon would have died on an unknown argument. Python now:
   - accepts `--profile` and `--enforce-bandplan`, and warns that it enforces only us-fcc;
   - reports `profile_id`/`profile_name`/`enforce_bandplan`/`bandplan_advisory` in `get_status`;
   - logs `profile_id`/`profile_revision`/`enforce_bandplan` in `startup`, and `profile_id`/`enforce_bandplan` in `shutdown`.

   Tests: `test_profile_flags_and_fields_match_modemd`, `test_link_status_reports_profile_keys` (in `test_tx_check.py`).

**Deliberate Rust/Python difference (documented):** regional profiles, the profile control commands (`SET_PROFILE`, `SET_ENFORCE_BANDPLAN`, `SET_NARROW_ONLY`), bandplan advisories and `--enforce-bandplan` are Rust-only. The Python reference keeps the hard-coded US Part 97 rules, which match `profiles/us-fcc.toml`, and always reports `us-fcc`.

**Status:** workspace clippy clean; 274/274 workspace tests on `random`. The seven Python suites from the ground rules and `test_tx_check.py` pass locally. Every Rust fix was checked by undoing it and confirming its test fails. `test_rust_python_interop.py` needs a locally built `ohf-modemd`, so it runs in CI only.

**Open items (closed by Gemini):**
- **`suggest_for_callsign` comment:** replaced the misleading "digit after 1-letter prefix" comment with the actual rule (ITU allocates `K`/`N`/`W`, `G`/`M`, `F`, `I` blocks wholesale; longest-prefix match lets 2-letter prefixes outscore them) and added `WA7XYZ`/`GB2RS`/`GM4ABC` checks in `callsign_prefix_suggestions_pick_expected_profiles`.
- **Verified sync SHA-256 scope:** documented in `profiles/README.md`, `profiles_sync.rs`, and the GUI tooltip that SHA-256 against `profiles/manifest.json` from the same `main` branch guards against download corruption/truncation while authenticity relies on GitHub HTTPS + repository write controls rather than an offline detached signature.
- **Custom profile overwrite protection on import:** `ProfileRegistry::import_local_file` and `AppController::import_profile_file` now take `overwrite: bool` and return `BandplanError::AlreadyExists(id)` when `custom/<id>.toml` already exists and `overwrite == false`. `/profile import [--force] <path.toml>` refuses overwrite without `--force` (documented in `docs/16` §5a alongside `/profile` and `/narrow`), and `ohf-gui` pops an explicit Overwrite/Cancel confirmation dialog. Tests in `three_tier_precedence_and_validation` and `profile_and_narrow_slash_commands_drive_regional_qsy`.

## v0.5.2 roundtable, shared-channel MAC & bulletins (`feat/v0.5.2-roundtable-mac`) — review results

Reviewed the uncommitted working tree on `feat/v0.5.2-roundtable-mac` (base `f90ffa5`; Claude, 2026-12-13). Fixes are in the same working tree. Commit the new `ohf-l2/src/mac.rs` and `ohf-l2/src/bulletin.rs` with it.

**Fixed:**
1. **Fills from a third station never completed the bulletin (important).** Receivers filed `hdr`/`blk` frames under the frame's `src`, and blocks carried no author, so a fill rebroadcast by a station holding a completed copy went into a separate, header-less entry under the helper's callsign. `hdr` and `blk` now carry an optional `orig` (the author; validated as a non-broadcast callsign, otherwise ignored), and receivers file them under `orig`, falling back to `src` when it is absent. Test: `fill_rebroadcast_by_third_station_completes_authors_bulletin`.
2. **Bulletin/relay CBOR flooded the Rapid QSO feed; group chat shown twice (important).** `AppState`'s `DgramRx` handler pushed every datagram into `qso_feed` and every Chat datagram into the main chat. Bulletin (13) and Relay (14) frames are now skipped there (they surface through `BULLETIN_RX` / `TALKGROUP_RX`), and Chat sent to a `#` group stays out of the main chat (it is in the Roundtable feed). Test: `bulletin_and_relay_frames_stay_out_of_qso_feed_and_group_chat_is_not_duplicated`.
3. **Rate-limited auto-relays were dropped (important).** A relay maturing within `RELAY_MIN_INTERVAL_SEC` (8 s) of the previous one was discarded silently. It is now re-queued for `last_auto_relay + 8 s` with a trace; another station's relay still cancels it. The backlog is capped at `MAX_PENDING_AUTO_RELAYS` (32, oldest dropped with a trace). Test: `rate_limited_auto_relay_is_deferred_not_dropped` (uses `SimClock` on the relay station).
4. **`--talkgroup` crashed the Python daemon (important).** The supervisor passes `--talkgroup` for `default_talkgroups`. `cli.py` now accepts `--talkgroup` (repeatable) and `--relay`, warns that they are Rust-only, and refuses `--relay --unattended` with exit code 2, like `ohf-modemd`. Test: `test_roundtable_flags_accepted_like_modemd` (`test_tx_check.py`).
5. **Bulletins keyed by the 16-bit bid alone (important).** `bid` is a CRC-16, so this station's own bulletin and a cached copy of someone else's could collide: one overwrote the other, and fill requests (whose `orig` was ignored) could be answered with the wrong blocks. `BulletinManager` now keys both maps by `(orig, bid)`; fill requests match on both. `collect_fills` / `send_bulletin_fills` / `BULLETIN_SEND_FILLS` take an optional `orig`; without it the bid must be unambiguous, otherwise the call fails and names the candidates. The GUI passes the bulletin's `orig`; the TUI's `/bulletin fill` passes it when only one known bulletin has that bid. Test: `same_bid_from_two_originators_is_kept_apart`.
6. **A failed assembly could never be retried (nit).** Decompression, size or SHA failures set `completed = true` permanently. They now discard the received blocks, keep the header, leave the bulletin incomplete, and say so in the `error` event, so Request Fills / Rebroadcast All can deliver a clean set. Test: `failed_assembly_discards_blocks_and_stays_retryable`.
7. **Stream IDs 13/14 missing from Python and undocumented (nit).** Python `StreamID` now has `BULLETIN = 13` and `RELAY = 14` (registered for wire compatibility, marked Rust-only), and `docs/06` marks both rows "Rust `ohf-modemd` only". Test: `test_stream_ids_match_rust_registry` compares the whole Rust `StreamId` enum with Python.
8. **`/bulletin req` sent to a hard-coded `#PNWNET` (nit).** With no DST it now uses the bulletin's own destination (`AppState::bulletin_dst`) and errors if that is unknown, matching the GUI. Test: `bulletin_req_defaults_to_the_bulletins_own_destination`.
9. **Bulletin files read whole before the size check (nit).** The new `read_bulletin_file` checks the file size first and caps the read at 64 KiB + 1, so a large file picked by mistake no longer stalls the UI. Test: `bulletin_file_size_is_checked_before_reading` (Unix).

**Deliberate Rust/Python difference (documented):** `#TALKGROUP` roundtable, 1-hop relay (stream 14), multicast bulletins (stream 13), NAV/CSMA and the related control commands (`JOIN_TALKGROUP`, `LEAVE_TALKGROUP`, `SET_RELAY`, `RELAY_LAST`, `BULLETIN_*`) are Rust-only. The Python reference registers both stream IDs and accepts `--talkgroup`/`--relay` (ignored, with a warning) so the GUI supervisor can launch it.

**Status:** workspace clippy clean (including `ohf-gui`); 294/294 workspace tests on `random`. The seven Python suites from the ground rules and `test_tx_check.py` pass locally. Every fix was checked by undoing it and confirming its test fails. `test_rust_python_interop.py` needs a locally built `ohf-modemd`, so it runs in CI only.

**Open items (notes & follow-ups closed by Gemini):**
- **`orig` on `hdr`/`blk` is a wire change.** Receivers without it still work (they fall back to `src`), but older builds of this branch ignore it. Fine before release; do not drop it later.
- **Anyone can claim any `orig`.** Relay envelopes and bulletin frames are not authenticated, as is normal on amateur radio. The SHA-256 check covers the content, not who sent it.
- **Closed — `default_talkgroups` Setup control (GUI + TUI parity):** added shared `ohf_app::config::parse_default_talkgroups_input` / `format_default_talkgroups` (up to 8 normalized `#GROUP` names, rejecting reserved broadcast calls and invalid chars) and wired **Auto-Join Talkgroups** into both `ohf-gui` Setup and `ohf-tui` Tab 4 (`SetupField::DefaultTalkgroups`). Tests: `default_talkgroups_parse_normalizes_dedups_and_rejects_invalid`, `setup_tab_edits_and_validates_fields`.
- **Closed — Unattended multicast bulletin TX:** `send_bulletin` and `request_bulletin_fills` are now hard-refused in `--unattended` mode (incrementing `regulatory_blocks`), matching `send_bulletin_fills` and 1-hop relay so all multicast bulletin TX is attended-only while passive bulletin RX remains enabled; GUI disables the corresponding buttons when unattended. Tests: `flamp_bulletin_multicast_dropped_block_fill_and_sha256_verify`, `roundtable_and_bulletin_api_commands_enforce_strict_types_and_unattended_guards`.

## v0.5.2 coordinated CAT QSY (`feat/v0.5.2-coordinated-qsy`) — review results

Reviewed `ec604cc` (unattended bulletin guard, Auto-Join Talkgroups) plus the uncommitted `QSY_REQ` `0x0B` / `QSY_ACK` `0x0C` work and the new `ohf-l2/src/qsy.rs`. Nine findings, all fixed, each with a regression test that fails with its fix undone:

1. **A session that ended mid-probe left the rig on the target frequency (important).** `service_qsy_timers` (link not CONNECTED) and `reset_session_state_locked` set `qsy_state = Idle` without retuning, and emitted no event, so a GUI approval prompt also stayed up. Now the interrupted state is parked in `qsy_aborted`; `finish_aborted_qsy` rolls a Probing rig back to `old_freq_hz` and emits `rolled_back` (or `cancelled` for the earlier phases) with reason `session_ended`. The narrow/wide mode is left to the disconnect path. Test: `qsy_session_drop_while_probing_rolls_the_rig_back`.
2. **`TuningAfterAccept` had no timeout (important).** If the responder's accept was dropped (TX hold, `/cancel all`, `clear_tx_queue`, a refused TX), the engine stayed non-idle for the rest of the session and all data TX stopped, because the scheduler is gated on `qsy_state.is_idle()`. The state now carries a `deadline` (`QSY_ACCEPT_TX_TIMEOUT_SEC` = 20 s); on expiry the queued accept is removed and `failed` is emitted. Test: `qsy_accept_that_never_goes_on_air_does_not_freeze_the_session`.
3. **QSY qids collided across directions (important).** Both engines allocate qids from 1, and `handle_qsy_req` deduped against `qsy_state.qid()` and `last_committed_qsy_qid`, which mixed our own qids with the peer's. After A's qid 1 committed, B's first proposal (also qid 1) was silently dropped. Now dedupe uses `QsyState::responder_qid()` and `last_committed_qsy: Option<(QsyRole, u16)>`, so only peer-originated qids count. Test: `qsy_qids_from_each_side_do_not_collide_and_commit_guard_clears`.
4. **The responder could commit while the initiator rolled back (important).** The responder committed on the initiator's first `confirm`; if every reply was lost, the initiator rolled back alone and the stations split. Changes:
   - New `QsyAckStage::Commit` (`"commit"`). The initiator sends it when it commits, and answers a repeated `confirm` for a committed qid with it.
   - After committing on `confirm`, the responder keeps a `QsyCommitGuard`. It re-probes with `confirm` (LBT-gated, up to twice) and clears the guard on `commit` or on session traffic from the initiator.
   - If the guard reaches `fallback_sec` without either, the responder also rolls back, with reason "peer did not confirm commit on target frequency".
   - Residual risk (two-generals): if the initiator commits but every `commit` it sends is lost, the responder still rolls back alone. It now takes three or more consecutive losses rather than one.
   - Test: `qsy_responder_rolls_back_when_initiator_never_hears_its_confirm`. The qid test above also checks that a successful QSY does not roll back after the guard window.
5. **Commit evidence included frames sent regardless of QSY state (important, hardening).** Any peer frame except QSY/DISCONNECT committed a probe, including `ID_FRAME` and `CONNECT`/`CONN_ACK`/`CONN_BUSY`. These are now excluded by `is_qsy_commit_evidence`. The review's buffered-old-frequency-audio scenario turned out not to occur: the responder retunes right after its accept goes out, so nothing it sends after the accept is on the old frequency. Test: `qsy_commit_evidence_excludes_id_and_connect_setup_frames`.
6. **Setup QSY policy changes never reached the running daemon (important).** `AppController::set_qsy_config_live` had no callers. TUI Tab 4 (toggle and auto-bands edit) and GUI Setup (checkbox and auto-bands field, pushed via `pending_qsy_cfg_push` after the state lock is released) now call it. It sends `SET_QSY_CONFIG` when a modem is attached (remote-attach included) and only updates the config when offline, without the "Modem is offline" error. Tests: `qsy_setup_policy_is_pushed_to_an_attached_daemon` (ohf-app) and `setup_tab_edits_and_validates_fields` (ohf-tui). Both use the new `ohf_app::testkit::FakeDaemon` with `AppController::attach_connection_for_test`.
7. **The GUI had no way to confirm an advisory QSY (important, parity).** The confirm modal opened only for cross-band targets, so same-band targets with a bandplan advisory (including the +/-5 kHz buttons) hit a dead-end error. Changes:
   - New `OpenHFLinkEngine::propose_qsy_detailed` returns `QsyProposeError { message, needs_confirm }`. `propose_qsy` still returns `String`.
   - `QSY_PROPOSE` replies include `"needs_confirm"`.
   - `AppController::propose_qsy` turns a confirmable refusal into `AppState::pending_qsy_confirm` (`PendingQsyConfirm`). The GUI shows the confirm modal and resends with the original narrow/fallback and `confirmed = true`; the TUI notice points to `/qsy-peer … --confirm`.
   - Tests: `qsy_propose_reports_which_refusals_only_need_confirmation` (ohf-l2) and `qsy_proposal_needing_confirmation_raises_a_confirm_prompt_not_a_dead_end` (ohf-app).
8. **Cancelling a proposal did not tell the peer (important).** `cancel_qsy` in Proposing/TuningAfterAccept now queues `QSY_ACK(reject, reason="cancelled")`. A responder that receives a reject for its own `responder_qid()` drops its prompt or queued accept (emitting `cancelled`, `peer_cancelled`), or rolls back if it is already probing. Test: `qsy_cancel_by_initiator_clears_the_peers_approval_prompt`.
9. **Two band tables disagreed on 60m (nit).** The engine used 5.0–5.5 MHz and `ohf_app::freq_to_band` used 5.25–5.45 MHz. Both now call `ohf_proto::amateur_band_for_freq_hz`, the ADIF 3.1.4 table (60m 5.06–5.45 MHz, 4m 70–71 MHz). Tests: `adif_band_edges` (ohf-proto), and extended `band_classification_and_auto_bands_validation` and `adif_band_covers_160m_through_6m_including_60m_channels`.
10. **Follow-up (Gemini): `QsyCommitGuard` back-to-back QSY race & GUI modal `reason`.** `propose_qsy_inner` now refuses a new proposal while `qsy_guard` is still armed (preventing an expiring guard from rolling back mid-second-QSY), `handle_qsy_req` clears `qsy_guard` upon receiving a fresh peer `QSY_REQ`, and `ohf-gui`'s confirm modal stores `PendingQsyConfirm` directly so `reason` is preserved on resend. Test: `qsy_commit_guard_blocks_concurrent_propose_and_clears_on_fresh_peer_req`. Operator docs in `docs/16-gui-operator-guide.md` and `README.md` updated for all v0.5.2 features.
11. **Full v0.5.2 independent audit follow-ups (2 Critical, 11 Important, 8 Minor — all fixed with regression tests):**
    - `regulatory.rs`: moved `mode_enforcement = "legal"` check ahead of `max_bw_hz == 0` keep-out `continue` so US 17m/12m phone-only and IBP data-only splits can never be bypassed; set `auto_beacon = false` on `28.1995–28.2005 MHz` in `profiles/us-fcc.toml` (+ refreshed `profiles/manifest.json`); added 256 KiB / cardinality caps in `bandplan.rs` and `--max-filesize` in `updater.rs`. Tests: `keepout_segment_still_enforces_legal_mode_restrictions_and_10m_beacon_floor`, `profile_parser_enforces_size_and_cardinality_bounds`.
    - `ohf-l2` (`engine.rs`, `qsy.rs`): included `"QSY_REQ" | "QSY_ACK"` in `transmit_wire`'s `--unattended` interrogation-reply allowlist; blocked live `SET_QSY_CONFIG` mutations in `--unattended` mode; fixed TOCTOU lock-gap races in `cancel_qsy`, `maybe_complete_qsy_tune_after_accept`, and `TuneInitiator`; evaluated Wide QSY checks at 1500 Hz, reset `session_carrier_hz` when widening, and rechunked `in_flight` when narrowing; added UK `4m` (`70.0–71.0 MHz`) QSY support; capped `pending_auto_relays` on initial RX enqueue and pre-validated `send_bulletin_fills`. Tests: `qsy_unattended_narrow_interrogation_responder_completes_qsy_and_blocks_live_config_mutation`, `qsy_wide_from_narrow_slot_evaluates_1500hz_carrier_and_accepts_uk_4m`.
    - `ohf-app` / `ohf-gui` / `ohf-tui` / docs: cleared stale QSY modals and transient HUD fields on disconnect/cancel/session-drop; kept `#TALKGROUP` chat out of `qso_feed`; removed hardcoded `"#PNWNET"` `Request Fills` fallback; added `Open` button on completed GUI bulletins; sanitized `qsy_auto_bands` on daemon launch; fixed stale `Tab 3` parity strings (`Tab 4`), TUI Help `/profile` & `/narrow`, `/qsy-peer 80m n`, `"+5 kHz"` `.trim()`, same-frame `pending_qsy_cfg_push`, and background profile-import UI wakeup; fixed Stream ID `12` (`KISS`) in `docs/06`, `1–6` tabs & v0.5.2 flags in `docs/08`, exact UI labels in `docs/16`, `WINDOWS.md`, and `modemd.env.example`. Test: `disconnect_and_state_drop_clear_stale_qsy_modals_and_sanitize_auto_bands`.

**Final review pass (Claude, through `dce3430`).** Gemini's QSY guard follow-up, the TOCTOU tune/cancel fixes, the regulatory reordering, the profile bounds, the unattended QSY handling, 4m, the frontend cleanup, the TUI tab renumbering (code and docs) and the UK 60m bandlets (all 11 match Ofcom) checked out. The RSGB 2026 plan was not checked line by line (no source document available). Two findings, both fixed:

12. **A wide QSY rollback moved a narrow session off its audio slot (important).** Item 11 made widening reset `session_carrier_hz` to 1500 Hz (in `apply_qsy_narrow_locked` and in `set_narrow_only(false)`), and nothing restored it. A narrow session on the 600 Hz slot that tried a wide QSY and rolled back came back narrow at 1500 Hz. On UK 60m 5357 kHz that RF is outside Bandlet G, so every TX was legal-blocked; elsewhere it could land on another shared-channel QSO's slot. The `set_narrow_only` reset also changed only the local side. Fix: the resets are removed, so the narrow slot survives a wide excursion. Wide TX already runs at 1500 Hz (`transmit_wire`) and the wide QSY checks already use 1500 Hz (`probe_carrier_hz`). The one wide evaluation that read the stored carrier, the status `bandplan_advisory`, now uses 1500 Hz when not narrow. Test: `wide_qsy_rollback_and_narrow_toggle_keep_the_narrow_carrier_slot`. Note: the responder's `session_carrier_hz` comes from the slot it decoded at CONNECT, so the two sides can differ; the test compares each side with its own pre-QSY value.
13. **`us-fcc.toml` changed without a revision bump (nit).** Item 11 edited the file (28.200 MHz beacon floor) and its manifest SHA but kept revision 2026-12-13, which `main` had already published with different bytes. Sync and the registry compare revisions only, so a station that synced the old copy would keep it. Fix: revision 2026-12-14 in the `.toml` and the manifest. New test `changed_profiles_bump_their_published_revision` (ohf-proto) checks the manifest against `PUBLISHED_PROFILE_REVISIONS`, the revisions already on `main`; add each new revision to that table once it merges. `profiles/README.md` now says to bump the revision when changing a profile.

**Rust-only difference (documented here as the ground rules require):** coordinated QSY (`QSY_REQ`/`QSY_ACK`, including the new `commit` stage) exists only in `ohf-modemd`. Python `FrameType` registers `0x0B`/`0x0C` for wire compatibility, and `cli.py` accepts and warns on `--auto-bands` / `--no-qsy-auto-same-band`. A Python peer ignores QSY frames, so a Rust initiator's proposal simply times out after 12 s.

**Status:**
- Workspace: 322 passed, 0 failed, 1 ignored on `random` after the final pass; clippy clean (`--all-targets -D warnings`, ohf-gui included).
- Python: the seven ground-rule suites and `test_tx_check.py` pass.
- Every fix was checked by undoing it and confirming its test fails.
- Nothing was tested in the real GUI or over RF.

**Open items:**
- The two-generals residual in item 4.
- The new `"commit"` stage is a wire change that older builds of this branch reject as malformed. That is fine before release.

## Issue #62 shared-radio interlock (`fix/v0.5.2-shared-radio-interlock`) — review results

Reviewed Gemini's uncommitted fix for KG9NI's field report (ID sent after the link was down; a peer repeating DATA after an abort). Kept as designed: periodic ID only while CONNECTING/CONNECTED (idle DGRAMs and beacons already count as explicit IDs, so the 10-minute rule still holds); the silent-cycle HARQ cap with a jump to the survival gear; the DISCONNECTING hold until the EOT ID is sent after a peer DISCONNECT; the `CWID ON/OFF` TNC command; ABORT on control-socket hangup. Six findings, five fixed with regression tests (each checked by undoing its fix):

1. **The new Winlink test failed every time (important).** The shim writes `OK` before running the deferred `engine.connect()`, so the test saw `Idle`. The test now waits for the link to leave Idle.
2. **Timeouts skipped the end-of-communication ID (important, § 97.119(a)).** `finish_disconnect_to_idle_locked` clears the ID debt, so a dead-peer timeout never identified after un-ID'd session DATA. New `queue_eot_id_locked` / `end_session_after_eot_locked` (Rust) and `_queue_eot_id_locked` / `_end_session_after_eot_locked` (Python) send the owed CW ID or EOT `ID_FRAME` and hold DISCONNECTING until it goes out, is dropped or expires. The peer-DISCONNECT path now uses the same helper; both watchdogs (HARQ and busy-channel) use it. The CW ID uses the `peer_disconnect` reason so it waits for a clear channel (15 s TTL). Tests: `dead_peer_timeout_caps_retries_and_jumps_to_g0_issue_62` (Rust) and `test_dead_peer_timeout_caps_retries_and_jumps_to_g0` (Python) now also require exactly one EOT ID and a DISCONNECTING phase. `test_wave1_safety_compliance` part 3 now expects DISCONNECTING while the channel stays busy, then IDLE once it clears.
   - **Decided (Jason, 2026-12-14): ABORT stays silent.** ABORT, including the control-socket-hangup ABORT, ends immediately with no EOT ID and clears the ID debt, as KG9NI asked: the host is handing the shared radio to another modem. Do not add an EOT ID to ABORT.
3. **LISTEN OFF silently paused much more than inbound calls (important).** It now also gates auto-beacons, datagram SACKs, auto-relays and stale-session DISCONNECT replies. That stays, as the shared-radio interlock, but: the flag is reset to ON when the last TNC control client disconnects (Rust and Python shims); `LinkStatus.accept_inbound_connects` (serde default `true`) reports it; GUI and TUI headers show a `LISTEN OFF` badge. Tests: steps 5 of `winlink_ctrl_hangup_aborts_session_and_cwid_command_wires_engine_issue_62` and of the Python shim test, and `header_shows_listen_off_while_a_tnc_client_has_paused_the_modem` (ohf-tui). The GUI pill has no automated test.
4. **A Pat hangup could abort a session Pat did not own (nit).** Writing to the data socket no longer marks a session Winlink-owned, and an inbound session counts only if the client had LISTEN on. Test: step 4 of both shim tests.
5. **`--max-link-timeouts 1` dropped without trying the survival gear (nit).** The `at_survival_floor` guard is back (Rust and Python); the final-cycle jump to the floor means it costs at most one extra cycle. Tests: `dead_peer_with_one_link_timeout_still_tries_the_survival_floor` (Rust and Python).
6. **Missing Python tests (withdrawn).** The review missed the untracked `modem/tests/test_issue62_shared_radio.py`. It was extended for items 2, 4 and 5.

**Status:** workspace 329 passed, 0 failed, 1 ignored on `random`; clippy clean; all Python suites pass, including `test_issue62_shared_radio.py`. Not tested on the air or with real Pat/linbpq.

### Second pass (Gemini) and Claude's review of it

Gemini's second pass (uncommitted, no notes left here — please add a short entry for each future pass) kept the design and added, in Rust and Python:
- `purge_session_control_tx_locked` / `_purge_session_control_tx_locked`: every session teardown drops session-bound control frames, `ends_disconnect` frames, periodic `ID_FRAME`s (`is_periodic_id`) and any non-manual CW ID, so nothing keys PTT after IDLE.
- `disconnect()` is a no-op while DISCONNECTING (no duplicate DISCONNECT). A second Disconnect no longer forces IDLE; teardown is bounded by `DISCONNECT_MAX_HOLD_SEC` (30 s) and the CW TTL, and ABORT is the immediate way out.
- `PendingCwId.ends_disconnect` (Python: 5th tuple element) replaces the reason-string checks; a manual CW ID that overwrites a disconnect CW ID inherits it so teardown never wedges.
- The EOT `ID_FRAME` of a remote-originated session is flagged `is_interrogation_reply`, so it may go out under § 97.221(c)(2) in unattended mode.
- Inbound CONNECT: the regulatory check now runs before the DISCONNECTING EOT state is cleared, so a rejected unattended call no longer wipes it.
- `set_accept_inbound_connects` pushes a status update when it changes. **Rust/Python difference:** Rust also clears queued auto-relays on LISTEN OFF; Python has no auto-relay, so there is nothing to clear.
- Winlink shims: CONNECT with an invalid callsign returns `WRONG`; `tnc_action_mu` / `_tnc_action_lock` serialize LISTEN, CONNECT and hangup teardown; `tx_pending` makes a CONNECT timeout emit CANCELPENDING even through DISCONNECTING.
- `next_timer_deadline()` reports `cw.expires` once the CW ID is ready, so the bench runner does not spin on a busy channel.

Claude's review found three issues, all fixed with regression tests (each checked by undoing its fix):
1. **A TNC hangup during DISCONNECTING aborted the teardown (important).** Pat/linbpq sending DISCONNECT and then closing the socket while the DISCONNECT (or EOT ID) waited for a clear channel triggered the hangup ABORT: the peer was never told (it kept repeating DATA, #62 symptom 2) and the station skipped its end-of-communication ID. The hangup ABORT now applies only while CONNECTING/CONNECTED; a disconnect already under way finishes. This is not an exception to the silent-ABORT decision above: it is a DISCONNECT the host asked for. Tests: step 8 of `winlink_ctrl_hangup_aborts_session_and_cwid_command_wires_engine_issue_62` and the matching step in the Python shim test.
2. **`connect()` silently took over a live session (pre-existing).** It never checked the link state, so a Pat CONNECT (or a second GUI/API CONNECT) while CONNECTING/CONNECTED replaced the session with no DISCONNECT to the old peer. `connect()` now returns `EngineError::Busy` (Python raises `LinkBusyError`, a `RuntimeError`) unless IDLE or DISCONNECTING; the API servers return it as `ok: false`. Both Winlink shims answer `WRONG` and only claim session ownership after `connect()` succeeds. Tests: step 6b of the Rust shim test and the matching Python step.
3. **This entry was missing (nit).**

## Issue #63 — Linux PipeWire / WirePlumber device selection & persistent TX stream (`feat/v0.5.2-pipewire-audio`)

Implemented on `feat/v0.5.2-pipewire-audio` off `main` (`45f2692`):
- **Linux PipeWire discovery & direct per-stream routing (`ohf-rig/src/pipewire.rs`, `ohf-rig/src/audio.rs`):**
  - When ALSA exposes `"pipewire"`, `probe_audio_devices()` queries live PipeWire endpoints via `pw-dump` (with `pactl -f json` fallback and bounded timeouts; silently skipped on headless ALSA-only hosts) and prepends `Audio/Source` / `Audio/Source/Virtual` / `Audio/Duplex` inputs and `Audio/Sink` / `Audio/Duplex` outputs with `hostapi: Some("PipeWire")` and `index: None` (avoiding legacy numeric index collisions).
  - Unique WirePlumber `node.description` names get reboot-safe IDs `"<description>, PipeWire"` (resolved dynamically to the current `node.name` at open so identical PCM290x USB codecs whose `.2` suffix swaps across reboots still follow WirePlumber's port-pinned names); duplicate un-renamed descriptions fall back to `"pipewire:<node.name>"` with `[<node.name>]` label disambiguation in `ohf-app/src/audio_select.rs`.
  - Direct per-stream routing uses `alsa = "0.9"` (already in `Cargo.lock`, zero new shared libs or env-var mutation) opening `pipewire:NODE="<escaped node.name>"`. Because `pipewire-alsa` silently falls back to the default sink on an unknown `NODE`, `resolve_pipewire_selector()` validates targets against live PipeWire nodes and returns `DeviceNotFound` when missing or ambiguous.
- **Persistent TX output stream (`ohf-rig/src/audio.rs`):**
  - `SoundcardRigBackend::open()` now keeps a persistent `out_stream_thread` open until `close()` across both `cpal` (Windows, macOS, Linux ALSA) and Linux `alsa` PipeWire targets, driven by `TxOutputShared` (atomic fast-path idle zeros for `f32`/`i16`/`u16`, seamless one-shot bursts, continuous `CALIBRATE_TX` with live gain ramp, instant abort-to-silence, and automatic stream reopen on error). Keeps `ohf-modemd`'s Playback slider persistently visible in `pavucontrol` while idle without triggering VOX.
- **TUI parity (`ohf-tui/src/app.rs`, `ohf-tui/src/ui.rs`):** Setup `AudioIn`/`AudioOut` now display `ohf_app::audio_select::audio_selection_text()` and cycle `Default` + `stable_id_in()` matching `ohf-gui`.
- **Rust-only note:** PipeWire node enumeration and persistent TX output stream apply to native `ohf-rig` / `ohf-modemd`; the Python reference daemon (`sounddevice`) is unchanged.
- **Verification:** workspace tests (`--release --locked`) and clippy (`--all-targets --locked -D warnings`) pass on `random`; live `ohf-modemd` verified on `ghostwheel` (PipeWire + WirePlumber + `pactl`): `--list-audio-json` prepends PipeWire nodes, idle daemon holds persistent Playback (`HDMI1`, non-default sink) + Recording streams in `pactl`, SIGTERM exits cleanly in ~400 ms, and missing PipeWire nodes fail with `DeviceNotFound`.

## Issue #67 — VarAC VARA-HF TNC compatibility (`feat/v0.5.2-varac-tnc-support`)

Implemented in both Rust (`ohf-modemd`, `ohf-app`) and Python (`winlink_shim.py`, `cli.py`) off `main` (`915d574`):
- **Default advertised VARA HF version bumped from `4.8.0` to `4.9.3`** (`DEFAULT_TNC_VARA_VERSION = "4.9.3"`, satisfying VarAC's `>= 4.8.8` gate), with an optional override via `--tnc-vara-version` (CLI) and `tnc_vara_version` (`client.toml`, passed by `supervisor.rs` when `winlink_enabled` and non-empty). `format_vara_version_reply()` strips CR/LF and control characters to prevent TNC line injection.
- **`CQFRAME <Source> [<BW>]` TX & RX wired over `StreamId::RawCq` (`0`):**
  - TX validates `<Source>` (2–15 ASCII callsign chars including VarAC `-B`/`-N`/`/` suffixes) and `<BW>` (`500`/`2300`/`2750`, defaulting to `bw_mode` if omitted), rejects `CQFRAME` while `CONNECTING`/`CONNECTED`, and queues a broadcast `"CQ"` datagram carrying `"CQFRAME <SRC> <BW>"` (inheriting LBT BUSY, regulatory checks, TX Hold, and TOT).
  - RX chains `on_dgram_rx_meta` in `WinlinkTncShim`, validates `"CQFRAME <SRC> <BW>"`, filters self-echo, and emits `SN <snr>` + `CQFRAME <SRC> <BW>` on port `:8300` while `listen_enabled && IDLE` (suppressed on `LISTEN OFF` or while connected).
- **Tests:** `winlink::tests::vara_version_override_and_cqframe_tx_rx_over_air_issue_67`, `supervisor::tests::tnc_vara_version_flag_omitted_when_blank_and_passed_when_set`, and `modem/tests/test_issue67_varac_tnc.py`.

Claude's review (2026-12-15) found one issue, fixed in Rust and Python with regression tests (each checked by undoing its fix):
- **The CQFRAME source callsign was trusted on both ends (important).** TX accepted any valid-looking `<Source>`, so the modem broadcast a CQ in another station's name under its own header; RX reported the callsign written in the payload without comparing it with the frame's sender. A mismatch (VarAC set to `NT7S` while the modem runs as `NT7S-1` is fine, but VarAC set to another call is not) produced CQs nobody could answer. New `cq_base_call()` (Rust and Python) drops `-SSID`/`-B`/`-N` and `/` prefixes or suffixes (`VE3/W1AW/P` -> `W1AW`). TX now answers `WRONG` unless the base call of `<Source>` matches the station's own callsign (`local_callsign()`, which MYCALL sets); RX drops a CQFRAME whose base call differs from the frame's `src`. MYCALL aliases with a different base call are not accepted as CQFRAME sources. Tests: the CQFRAME asserts in the Rust command-table test, the spoofed-CQ step in `vara_version_override_and_cqframe_tx_rx_over_air_issue_67`, and the matching steps in `test_issue67_varac_tnc.py`.


## Issue #69 — Live 4-Slot 500 Hz RX (`SET_NARROW_SLOTS`) & Setup Mode Options (`fix/v0.5.2-live-narrow-slots`)

Implemented on `fix/v0.5.2-live-narrow-slots` off `main` (`915d574`) in both Rust and Python:
- **Live multi-slot RX reconfiguration (`ohf-rig/src/detector.rs`, `ohf-rig/src/audio.rs`, `ohf-l2/src/backend.rs`, `ohf-l2/src/engine.rs`, `modem/open_hf_l2/rig_io.py`, `modem/open_hf_l2/link_engine.py`):**
  - Added `MultiSlotBurstDetector::set_narrow_slots()` (Rust & Python) to rebuild the narrowband slot detectors live (`scan_interval_sec`: `0.25 s` single-carrier, `0.35 s` multi-slot; sanitized to `250..=2800 Hz`, max 8 unique slots) while leaving `ChannelBusyDetector`'s learned adaptive noise floor and sensitivity intact.
  - Added `L2RigBackend::set_narrow_slots_hz()` (`SoundcardRigBackend` and `SimRigBackend` implement it, updating `burst_active_flag` atomically under the detector lock; `UdpAudioBackend` leaves the default `None` because it only demodulates single-carrier 1500 Hz bursts). Aligned `L2RigBackend::get_narrow_slots_hz()` default to `Vec::new()` (matching `SoundcardRigBackend` and Python's `BaseRigBackend`).
  - Python `SoundDeviceBackend` and `PipeWireBackend` now always use `MultiSlotBurstDetector` (even when starting with empty slots) with a `_slots_lock` so live slot switching works symmetrically in Python.
- **Control API (`ohf-proto/src/control.rs`, `ohf-modemd/src/api_srv.rs`, `modem/open_hf_l2/api_server.py`):**
  - Added `ControlCmd::SetNarrowSlots` / `"SET_NARROW_SLOTS"` accepting `enabled: bool` (default 4 slots `[600, 1150, 1700, 2250]` or `[]`) or explicit `slots_hz: [f64]` with strict type/range/conflict validation in both Rust and Python.
  - Added `narrow_slots_hz` to `status_change_fingerprint` (Rust) and `_status_change_key` (Python) and broadcast `LINK_STATUS` immediately on `SET_NARROW_SLOTS` and `SET_MONITOR`.
- **Frontend (`ohf-app/src/state.rs`, `ohf-gui/src/ui.rs`, `ohf-gui/src/rf_deck.rs`, `ohf-tui/src/app.rs`):**
  - Added `AppController::set_narrow_slots_live()`, `set_monitor_dgrams_live()`, `set_cw_id_live()`, and `set_narrow_only_setup()` using the serialized `persist_settings_fields` + `LIVE_SETTINGS_LOCK` pattern (matching `set_busy_settings_live` / `set_tx_expire_live`).
  - GUI Setup Mode Options checkboxes (`4-Slot 500 Hz RX`, `Monitor All QSOs`, `CW ID`, `500 Hz Narrow Only`) and TUI Setup toggles (`NarrowSlotsEnabled`, `CwIdEnabled`, `NarrowOnly`) now apply live to the running daemon and persist to `client.toml`, with mismatch hints if an older daemon or `--narrow-only` lock refuses live updates.
  - Fixed `slots_active` in GUI Rapid QSO and RF Deck to reflect actual `!ls.narrow_slots_hz.is_empty()` (instead of conflating `ls.narrow_only` with 4-slot RX), fixed `rf_deck.rs` `narrow_only` to track live `ls.narrow_only` and draw subtle S1–S4 guides whenever 4-Slot RX is active, and distinguished "off in Setup" (with a 1-click `Enable 4-Slot RX` button) vs "enabled in Setup but inactive on the running modem" on Rapid QSO.
- **Tests:** Rust `set_narrow_slots_rebuilds_detectors_while_preserving_busy_baseline` (`ohf-rig`), `set_narrow_slots_updates_status_fingerprint_and_enforces_strict_types` (`ohf-modemd`), `narrow_slots_and_mode_options_push_live_and_persist_to_profile` (`ohf-app`); Python `test_set_narrow_slots_live_and_strict_validation` (`test_m3_review_hardening.py`).

Claude's review (2026-12-15) found five issues, fixed with regression tests (each checked by undoing its fix):
- **Python `UdpAudioBackend` never started receiving (important).** The new slot methods were pasted into the middle of `__init__`, so `_rx_thread` was created and started inside `set_narrow_slots_hz`, after its `return`. The start is back at the end of `__init__`.
- **Changing slots mid-QSO could make the link deaf (important).** A session on an off-center slot (`session_carrier_hz` such as 600 Hz) is only heard by that slot's detector. `set_narrow_slots_hz` (Rust engine and Python `link_engine.py`) now refuses, while the link is not IDLE, any slot list that drops a session carrier more than 50 Hz off 1500 Hz; the API returns `ok: false` with the error and the GUI/TUI show their "did not apply" notice. A 1500 Hz session is always covered by the single-carrier detector, so disabling slots then is allowed.
- **Python UDP backend claimed live slot support (parity nit).** It accepted `SET_NARROW_SLOTS` but still listened at 1500 Hz only; it now uses the base class (`[]` / `None`), like Rust's `UdpAudioBackend`.
- **Reported slots could disagree with the detector (nit).** `SoundcardRigBackend` wrote its slot copy after releasing the detector lock, so two concurrent `SET_NARROW_SLOTS` could finish out of order. New `apply_narrow_slots()` in `ohf-rig/src/audio.rs` writes the copy while the detector lock is held.
- **Out-of-range `--narrow-slots` entries were dropped silently (nit).** New `parse_narrow_slots_arg()` (Rust `ohf-modemd/src/main.rs`, Python `cli.py`) applies the detector's rules (250..=2800 Hz, duplicates within 1 Hz, at most 8) and prints a warning naming the dropped entries. Python no longer crashes on a non-numeric entry; it warns like Rust.
- **Tests:** Rust `set_narrow_slots_refuses_to_drop_live_session_slot_issue_69` (`ohf-l2`), `apply_narrow_slots_updates_reported_list_under_detector_lock_issue_69` (`ohf-rig`), `narrow_slots_arg_reports_entries_the_detector_would_drop_issue_69` (`ohf-modemd`); Python additions to `test_set_narrow_slots_live_and_strict_validation`.


## Unified Global 20m Wide Calling Frequency (`14.145 MHz` USB, `feat/v0.5.2-20m-calling-14145`)

Implemented on `feat/v0.5.2-20m-calling-14145` off `main` (`915d574`) in response to M9IAN's UK RSGB 2026 feedback:
- **Why `14.145 MHz` USB:** `14.105 MHz` sits inside the UK RSGB / IARU R1 `14.101–14.112 MHz` unattended ACDS segment (and on top of VarAC), while `14.115 MHz` falls inside UK RSGB's `14.112–14.125 MHz` "all modes excluding digimodes" segment. `14.125–14.150 MHz` is the sole band overlap of US FCC § 97.305(c) data (`≤14.1500 MHz`), UK RSGB 2026 all-modes (`14.125–14.350 MHz`), and IARU R1/R2/R3; `14.145 MHz` USB (occupied `14.14525–14.14775 MHz`) clears `14.130` Digital Voice, `14.135` R2 EmComm, and `14.140` TransCanada Net while keeping a 2.8 kHz USB passband cleanly below `14.1500 MHz`.
- **Profiles & manifest (`profiles/*.toml`, `profiles/manifest.json`):**
  - Updated all 6 built-in profiles (`us-fcc`, `uk-rsgb`, `iaru-r1`, `iaru-r2`, `iaru-r3`, `unrestricted`) to use `14145000` Hz for 20m Wide calling (keeping `14095000` Hz for 20m 500 Hz Narrow where present, and adding `20m N` to `unrestricted`).
  - Updated `uk-rsgb.toml`'s `14.112–14.125` advisory note to suggest `14.125–14.350 MHz` (e.g. `14.145 MHz`) or `14.101–14.112 MHz` for unattended ACDS.
  - Bumped `revision = "2026-12-15"` on all 6 profiles and updated `profiles/manifest.json` revisions, `updated_utc`, and SHA-256 digests (`PUBLISHED_PROFILE_REVISIONS` in `ohf-proto` kept intact so every bumped revision is verified newer than published `2026-12-13` / `2026-12-14` revisions).
- **Code defaults, tests & docs:**
  - Updated default 20m preset from `14_115_000.0` to `14_145_000.0` in `ohf-proto/src/bandplan.rs` (`default_dial_hz` fallback), `ohf-rig/src/lib.rs` (`BAND_CALLING_FREQS_HZ`), `ohf-app/src/adif.rs`, `ohf-app/src/config.rs` (`ClientConfig::default`), and Python `modem/open_hf_l2/rig_io.py` (`BAND_CALLING_FREQS_HZ`).
  - Updated GUI/TUI QSY hint text, CLI examples, `README.md`, `docs/08-operator-setup-guide.md`, `docs/15-daemon-ipc-and-telemetry.md`, `docs/16-gui-operator-guide.md` (Playbook G updated to `14.145 -> 14.142 MHz` `-3 kHz` so it stays below `14.150 MHz`), and `docs/17-qsl-templates-and-agent-guide.md`.
  - Added cross-profile regression assertions in `ohf-proto/src/bandplan.rs` verifying all 6 built-in profiles resolve `"20m"` to `14.145 MHz` Wide and allow wide `G2` TX cleanly with zero advisories, plus `14.145 MHz` check in `ohf-l2/tests/l2_engine_tests.rs`.

Claude's review (2026-12-15) found no code bugs; two documentation nits are fixed:
- **Playbook G named a GUI button that doesn't exist.** The Coord QSY strip only has `-5 kHz` / `+5 kHz`. The playbook now has the operator type `-3` in the strip's box and click `QSY Peer`, and warns that `+5 kHz` from `14.145` lands on `14.150 MHz` (refused under `us-fcc`) and `-5 kHz` on the `14.140` TransCanada Net. The box's hint text changed from `+5 / 14.120 / 40m` to `-3 / 14.142 / 40m` (14.120 is in the UK no-digimodes segment).
- **The bug-report template** example frequency is now `14.145 MHz`.
Open design question, not changed: the `±5 kHz` quick buttons are poor choices next to the 14.145 channel; offsets taken from the profile's segment edges would serve every band better.

### Follow-up full bandplan audit & Issue #71 (folded into PR #74)

Audited all 12 bands across all 6 shipped profiles against RSGB 2026 / IARU R1/R2/R3 unattended ACDS segments and FT8/FT4/DV/QRP centres of activity, fixing Issue #71 plus all remaining preset collisions:
- **80m Wide (Issue #71):** moved `uk-rsgb`, `iaru-r1`, `iaru-r3`, and `unrestricted` from `3.605 MHz` (inside `3.600–3.620` unattended ACDS) to **`3.635 MHz`** (above `3.620` ACDS and `3.630` DV CoA, below `3.650+` SSB). Updated `uk-rsgb.toml` 80m advisory notes.
- **160m Narrow:** added `160m N` (`1.838 MHz`, inside `1.838–1.840` ≤500 Hz) to `uk-rsgb` and `iaru-r1` alongside `1.840` Wide (shared w/ FT8).
- **20m Narrow:** moved `uk-rsgb`, `iaru-r1`, `iaru-r3`, and `unrestricted` from `14.095 MHz` (inside `14.089–14.099` ACDS / WSPR) to **`14.085 MHz`** (attended `14.070–14.089`, above FT4).
- **17m Wide & Narrow:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `18.112 MHz` (inside `18.111–18.120` ACDS) to **`18.122 MHz`** (below `18.130` QRP CoA), and Narrow from `18.105 MHz` (inside `18.105–18.109` ACDS) to **`18.097 MHz`** (`uk-rsgb`/`iaru-r1`) and **`18.102 MHz`** (`iaru-r3`, where R3 narrow starts at `18.100`).
- **15m Wide & Narrow:** unified **all 6 profiles** onto **`21.165 MHz`** Wide (strictly inside US FCC § 97.305(c) `21.000–21.200` data AND RSGB/IARU R1/R2/R3 `21.151–21.450` all-modes, clear of `21.110–21.120` ACDS, `21.150` IBP beacon, and `21.180` DV CoA); moved `uk-rsgb`/`iaru-r1`/`iaru-r3` Narrow from `21.095` (`21.090–21.110` ACDS) to **`21.085 MHz`**.
- **12m Wide & Narrow:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `24.932 MHz` (`24.931–24.940` ACDS) to **`24.942 MHz`** (below `24.950` QRP CoA) and Narrow from `24.925 MHz` (`24.925–24.929` ACDS) to **`24.923 MHz`**.
- **10m Wide:** moved `uk-rsgb`, `iaru-r1`, and `iaru-r3` Wide from `28.310 MHz` (`28.300–28.320` ACDS) to **`28.322 MHz`** (below `28.330` DV CoA).
- **6m & 4m:** moved all 6 profiles' 6m preset from `50.320 MHz` (edge of FT4/JS8 `50.318` and EME `50.310–50.320`) to **`50.330 MHz`**, and `uk-rsgb` 4m from `70.154 MHz` (4m FT8 calling frequency) to **`70.270 MHz`** (official RSGB 4m MGM CoA).
- **Automated compliance guard (`ohf-l2/tests/l2_engine_tests.rs`):** asserts that **every calling preset in all 6 built-in profiles** passes `evaluate_tx_policy_with_profile(enforce=true)` with zero blocks and zero advisories, AND that **zero HF calling presets in `uk-rsgb`** overlap any unattended ACDS segment (`unattended != None`).
- Updated `profiles/manifest.json` SHA-256s, Rust/Python `BAND_CALLING_FREQS_HZ` (`15m` = `21.165`, `6m` = `50.330`), tests, and `docs/08-operator-setup-guide.md`.



Claude's review of `c74a900` (2026-12-15) found two remaining collisions, fixed on the PR branch:
- **US / R2 / unrestricted 17m and US / unrestricted 12m Wide presets sat in the § 97.221 ACDS subbands (important).** `18.106` and `24.926 MHz` put the signal inside `18.105–18.110` / `24.925–24.930` (the `us-fcc` profile's own `unattended = "wide"` segments). Moved to **`18.095 MHz`** (below `18.100` FT8) and **`24.908 MHz`** (below `24.915` FT8), in the profiles and in the profile-less fallbacks (`ohf-rig` and Python `BAND_CALLING_FREQS_HZ`, `ohf-app/src/adif.rs`). Follow-up (Jason decision, 2026-12-15): moved **`iaru-r2` 12m Wide to `24.942 MHz`** (inside its `24.931–24.990` all-modes data segment, matching `uk-rsgb`/`iaru-r1`/`iaru-r3` and clearing both FT8/FT4 and ACDS).
- **160m Wide sat on FT8 (nit).** `1.840` (uk-rsgb, iaru-r1) and `1.842` (others) overlapped the `1.840–1.843` FT8 slot; all six profiles and the fallbacks now use **`1.845 MHz`**.
- **Tests:** the ACDS-overlap check in `l2_engine_tests.rs` now also covers `us-fcc` (its `wide` segments are the precise § 97.221 subbands; R1/R2/R3/unrestricted mark broad segments, so they are covered by explicit preset asserts). `bandplan.rs` asserts 160m = `1.845` for all six profiles, 17m = `18.095` for us-fcc/iaru-r2/unrestricted and 12m = `24.908` for us-fcc/unrestricted. Profile revisions stay `2026-12-15` (unpublished); manifest digests updated.

## Issues #70 & #72 — Auto-Narrow Gear Sync & GitHub Issue Template URL Mapping (`fix/v0.5.2-auto-narrow-and-issue-url`)

Implemented on `fix/v0.5.2-auto-narrow-and-issue-url` off `main` (`915d574`):
- **Issue #70 (Auto-narrow gear sync in GUI & TUI):**
  - `ohf-gui/src/ui.rs`: added `sync_connect_gear_for_mode()` tracking `last_wide_connect_gear` and `last_narrow_only` against live `ls.narrow_only` (falling back to `config.narrow_only` offline). When `narrow_only` flips `true` (e.g. selecting `40m N` with `Auto-narrow on 500 Hz presets` enabled or clicking `Switch to 500 Hz Narrow`), any wide gear (`G1`–`G7`) in `Chat & Files` immediately snaps to `N1` and the gear dropdown restricts to `G0`/`N1`–`N3`; switching back to Wide restores the previous wide gear (`G2`), while manual narrow picks in Wide mode are preserved.
  - `ohf-gui/src/ui.rs` (`show_rapid_qso_tab`): `qso_gear` now chooses `N2` whenever live `narrow_only` is active, even at `1500 Hz`.
  - `ohf-tui/src/commands.rs`: added `effective_narrow_only()` reading live `ls.narrow_only` (fallback `config.narrow_only`) for `/cq`, `/autocq`, and `/log` ADIF submode so `/qsy 40m n` followed by `/cq` sends `N1` instead of `G2`.
- **Issue #72 (GitHub Issue URL field mapping for all 3 templates):**
  - `ohf-app/src/diagnostics.rs` (`build_github_issue_url`): mapped query parameters per `ReportKind` to match the actual `id:` fields in `.github/ISSUE_TEMPLATE/`:
    - `Bug` → `bug_report.yml`: `version`, `rig`, `band_mode`, `summary`
    - `Enhancement` → `feature_request.yml`: `problem` (transfers the user's entered text)
    - `TrialReport` → `trial_report.yml`: `rig`, `path`, `metrics`, `notes` (also fixed dropped summary/version on Field Trial reports!)
- **Tests & verification:** `github_issue_urls_match_actual_issue_template_field_ids_issue_72` (`ohf-app`, asserts exact query keys for all 3 `ReportKind`s unconditionally and also cross-checks against `.github/ISSUE_TEMPLATE/*.yml` `id:` definitions when running in a full checkout/CI), `sync_connect_gear_switches_between_wide_and_narrow_on_preset_mode_change_issue_70` (`ohf-gui`), and `cq_uses_narrow_gear_when_live_session_narrow_only_is_active_issue_70` (`ohf-tui`). Verified on `random`: `cargo test --workspace --release --locked` **347 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean. Rust-only changes (no Python files modified).

### Claude's review of the #70 / #72 fixes (2026-12-15)

Six findings, none blocking; all fixed in the working tree of `fix/v0.5.2-auto-narrow-and-issue-url`:

1. **TUI heard-list log (`l` on Rapid QSO) still used `config.narrow_only`** for the ADIF submode, so after `/qsy 40m n` it logged OHF2800 while `/log` logged OHF500 (`ohf-tui/src/app.rs`). Now uses the live mode. Test: `heard_list_log_key_uses_live_narrow_submode_issue_70`.
2. **A running Auto-CQ kept its start gear** after an auto-narrow preset switch, so every later CQ went out as e.g. G2 in a narrow session. New `AppState::narrow_auto_cq_gear_if_needed()` moves a wide Auto-CQ gear to N1 (with an AUTO-CQ chat line) on each `LinkStatus`, in `set_narrow_only_live`, and before each Auto-CQ fires; narrow gears are left alone when going back to Wide. Test: `running_auto_cq_moves_off_wide_gear_when_session_goes_narrow_issue_70`.
3. **GUI gear round trip:** `sync_connect_gear_for_mode` saved the Wide-mode gear only when it was wide, so a manual N2 in Wide came back as the stale G2 after Wide → Narrow → Wide. It now saves whatever gear was selected on the Wide → Narrow transition. The existing test gained the round-trip cases.
4. **Parity rule:** the "live `narrow_only`, else Setup's" check was in `ohf-tui` and inlined twice in `ohf-gui`. It is now `AppState::effective_narrow_only()` in `ohf-app`, used by `/cq`, `/autocq`, `/log`, the heard-list log, the GUI Chat & Files and Rapid QSO tabs and the GUI Setup tab.
5. **Field Trial URL:** the template's `rig` field is "Transceiver, Power & Antenna", so the report form's band & power text now goes into `rig` as well as `path`. The issue #72 test asserts it.
6. **The template `id:` cross-check never ran on `random`:** `build_on_random.sh` only synced `native/` and `profiles/`, so `tmpl_dir.is_dir()` was false and the check was skipped silently. The script now also syncs `.github/ISSUE_TEMPLATE/`. Verified: renaming `notes` to `session_notes` in `trial_report.yml` makes the test fail with "emits unknown query param 'notes'".

Verified on `random`: workspace tests **349 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean. Undo-check: reverting each of fixes 1, 2, 3 and 5 makes its test fail for the expected reason.


## PR #66 (K5PO / `@krossphire`) — Opt-in, Receiver-Only PSKReporter Spotting (`cursor/upstream-pskreporter`)

Prepared for Claude's full code review on `cursor/upstream-pskreporter` (merged `main` at `v0.5.2-beta.4` / `43c4112` via `3807705`, resolving one adjacent-test conflict in `ohf-app/src/supervisor.rs`):
- **Scope (`git diff main`):** 11 files, +2,714/-1 lines — Rust-only feature (`ohf-modemd/src/pskreporter.rs` + `main.rs`, `ohf-app/src/config.rs`, `parity.rs`, `supervisor.rs`, `ohf-gui/src/ui.rs`, `ohf-tui/src/app.rs` + `parity.rs`, `packaging/linux/modemd.env.example`, `docs/08-operator-setup-guide.md`, `docs/16-gui-operator-guide.md`).
- **Design decisions already confirmed by Jason & implemented by K5PO:**
  - Opt-in (`--pskreporter`, off by default), receiver-only, IPFIX/UDP to `report.pskreporter.info:4739`.
  - Per-spot canonical mode names: `OHF2800` (wide) and `OHF500` (narrow), with `--pskreporter-mode` as an optional override (default empty).
  - Narrowband SNR normalized by subtracting `NARROW_SNR_OFFSET_DB` (7.8 dB) for `OHF500` spots before rounding/clamping to `i8`.
  - Simulated `--backend udp` skips live reporting to `report.pskreporter.info:4739` in both supervisor and `ohf-modemd` (allowing loopback/custom hosts and non-4739 ports like `14739`).
  - `UiFeature::PskReporterSpotting` wired into both GUI and TUI Setup tabs; receiver callsign validated via `is_valid_callsign()` and rejects `N0CALL`; DNS cached with 2 s bounded shutdown wait.
- **Uncommitted fix ready for review (`native/crates/ohf-modemd/src/main.rs`):** replaced the fixed `60 ms` sleep in `tests::pskreporter_callback_chains_existing_on_spot_rx` (which flaked on macOS ARM64 CI) with a 2 s deadline poll loop matching `pskreporter.rs`.
- **Verification on `random`:** `cargo test --workspace --release --locked` **382 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean.
- **Note for review:** This branch has `maintainerCanModify: true` on K5PO's fork, so after Claude's review we can commit and push cleanly to PR #66 (keeping all of K5PO's commits and attribution).

### Claude's review of PR #66 (2026-12-15)

Eight findings (three important); all fixed in the working tree of `cursor/upstream-pskreporter`, on top of Gemini's flake fix:

1. **Python daemon crashed with PSKReporter on (important).** `build_daemon_args` passes `--pskreporter*` to whichever daemon the supervisor launches, and the Python `ohf-daemon` (strict `parse_args`) exited with "unrecognized arguments" (the same trap as `--profile` earlier). `open_hf_l2/cli.py` now accepts all eight flags and logs that spotting is ohf-modemd-only. Test: `test_python_daemon_accepts_supervisor_pskreporter_flags` (`tests/test_gui_telemetry_and_cat.py`).
2. **The systemd env example broke the service (important).** The unit expands `$EXTRA_ARGS` unquoted; systemd splits at spaces and keeps `\"` literal, so `--pskreporter-antenna \"EFHW 40-10m\"` reached clap as `"EFHW` + `40-10m"`. The example now uses `--pskreporter-antenna=EFHW-40-10m` and says values cannot contain spaces.
3. **SSIDs went to PSKReporter (important).** Senders were reported as e.g. `NT7S-7` and the receiver as `K5PO-1`; PSKReporter keys on the callsign, so those spots would not show up for NT7S or K5PO. Senders and the receiver are now reported by base call (dedupe already keyed on it). This changes K5PO's original behaviour: the tests that expected `NT7S-7` / `K5PO-1` now expect `NT7S` / `K5PO`.
4. **Pending spots were dropped on stop.** The worker now drains the channel and sends the pending batch once when it stops (Save & Start, restart, SIGTERM), still bounded by the 2 s `stop()` wait. The flush body is now `flush_pending()`. Test: `stop_flushes_pending_spots_instead_of_dropping_them`.
5. **Grids:** `normalize_grid` now accepts 8- and 10-character locators and sends the first 6 (it paused reporting before). The "paused" startup line is on stderr like the other PSKReporter lines.
6. **Setup warnings were GUI-only.** New `ClientConfig::pskreporter_setup_warnings()` (callsign/N0CALL, invalid grid, no CAT and no manual dial frequency, UDP backend skip) is shown by the GUI Setup tab and in the TUI's PSKReporter row; `ClientConfig::uses_cat_dial_freq()` replaces the CAT check that was copied in `supervisor.rs` and the GUI.
7. **IPFIX sequence number** now counts the receiver data record in every datagram too (RFC 7011 §3.1 counts all Data Records). Not compared against WSJT-X; if PSKReporter ever complains, revert to counting sender records only.
8. **Duplicated UDP-backend rule:** `ohf_proto::pskreporter` now holds `DEFAULT_HOST`/`DEFAULT_PORT`, `udp_backend_blocks_live_reporting` and `normalize_grid`; ohf-modemd re-exports them and ohf-app uses them.

Also: `native/build_on_random.sh` now creates the remote `.github/ISSUE_TEMPLATE` only when it syncs it (an empty folder there made the issue #72 test fail for checkouts without `.github/`).

Verified on `random`: workspace tests **385 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean. Python: `test_gui_telemetry_and_cat`, `test_tx_check`, `test_tx_queue_safety` pass. Undo-check: reverting fixes 1, 3, 4, 5, 6 and 7 each makes its test fail for the expected reason.

### Independent audit follow-up fixes on PR #66 (Gemini, 2026-12-15)

Two independent review subagents audited the full `main..HEAD` diff (core IPFIX/UDP backend + UI/supervisor/docs) and found zero blocking bugs plus 10 edge-case/UX items, all fixed uncommitted on `cursor/upstream-pskreporter`:
1. **Shared callsign & metadata sanitization (`ohf-proto/src/pskreporter.rs`):** moved `extract_base_call`, `is_valid_callsign` (now also rejecting placeholder `N0CALL` for both senders and receivers), `normalized_station_callsign`, and `sanitize_text_field` (maps `\r`/`\n`/`\t` → space, strips control/NUL chars) into `ohf-proto` so `ohf-modemd`, `ohf-app`, `ohf-gui`, and `ohf-tui` enforce identical validation.
2. **Bounded `SpotDeduper::pending` + 20-min staleness TTL & no paused-mode thread leak (`ohf-modemd/src/pskreporter.rs`):** added `PENDING_MAX_ENTRIES = 512` (oldest-first eviction) and `PENDING_MAX_AGE = 20 min` pruned on `submit()` and `flush_pending()`; when paused due to invalid callsign or missing grid, `PskReporter::start_with_transport` now logs the paused message and returns `None` without binding a socket or spawning a polling thread.
3. **DNS cache TTL (60 min) & IPv6 support (`ohf-modemd/src/pskreporter.rs`):** `UdpTransport` now refreshes `cached_target` after `DNS_CACHE_TTL` (1 h) so 24/7 headless nodes follow collector IP changes, and lazily binds `[::]:0` for IPv6 targets like `::1` (matching `ohf-proto`). Also added `MIN_RF_FREQ_HZ = 100 kHz`, `rng.next_u32().max(1)` for RFC 7011 Observation Domain ID, case-insensitive `OHF500` check, and shutdown channel drain continuing past `Shutdown`.
4. **Hyphen-safe CLI passing & non-finite/case-insensitive guards (`ohf-app/src/supervisor.rs`, `config.rs`):** `build_daemon_args` now passes `--pskreporter-*=<val>` (preventing `clap`/`argparse` exit 2 on hyphen-leading values like `-3 dB loop`), `uses_cat_dial_freq()` matches `"udp"` case-insensitively, and `manual_freq_hz` checks `is_finite() && > 0.0`.
5. **Remote mode, GUI host label, TUI wrapped warnings & fallbacks (`ohf-app/src/config.rs`, `ohf-gui/src/ui.rs`, `ohf-tui/src/app.rs`, `ohf-tui/src/ui.rs`):** `pskreporter_setup_warnings()` emits a dedicated remote-host notice when `daemon_mode == Remote`; `ohf-tui` keeps the table row compact (`ON (N warnings — see below)`), renders full yellow wrapped warnings in the bottom Setup status box, and displays `(fallback: <val>)` for blank Antenna/Rig rows when QSL/preset fallbacks are active.
6. **Tests & docs (`ohf-modemd/src/main.rs`, `pskreporter.rs`, `test_gui_telemetry_and_cat.py`, `modemd.env.example`, `docs/`):** strengthened `pskreporter_callback_chains_existing_on_spot_rx` to assert `SENDER_TEMPLATE_ID` + `b"NT7S"`; added `pskreporter_include_hdr_only_wires_burst_telemetry_without_double_spotting`, `filter_rejects_n0call_sender_and_sub_lf_freq_and_handles_compound_ssid`, `deduper_prunes_stale_pending_spots_and_caps_pending_queue`, IPv6 loopback + DNS TTL refresh assertions, and hyphen-leading flag tests in Rust + Python; updated `modemd.env.example` (CAT/`--freq-hz` note) and docs (`4-, 6-, 8- or 10-character` grids, TUI `S`, Remote mode).

Verified on `random`: `cargo test --workspace --release --locked` **390 passed, 0 failed, 1 ignored**; `cargo clippy --workspace --all-targets --locked -- -D warnings` clean; Python `test_gui_telemetry_and_cat.py` passed.


## Issue #62 follow-up — Connected-session BUSY semantics & teardown (`fix/v0.5.3-connected-busy-and-eot`)

Gemini's change (KG9NI v0.5.3-beta.1 report): Connected ARQ traffic stops waiting on full-passband BUSY, `dead_peer_busy_timeout` drops straight to IDLE with no delayed EOT ID, clean teardown DISCONNECT / EOT ID is `session_bound` with a 5 s hold cap (`DISCONNECT_MAX_HOLD_SEC`), and an IDLE stale-DISCONNECT reply keeps 30 s (`STALE_DISCONNECT_MAX_HOLD_SEC`).

### Claude's review fixes (2026-12-16)

1. **Session traffic deferred to bursts on *any* slot (important).** `is_burst_active()` is true for any detector (every 500 Hz slot plus Wide), and session-bound control frames (SACK, CONN_ACK, QSY_REQ, teardown) were newly gated on it. A QSO on another slot of the same passband delayed our SACKs, and 36 s of its traffic tripped `dead_peer_busy_timeout` on a healthy link — the #62 failure again. New backend call `is_burst_active_near(carrier_hz, narrow)` (Rust trait default and Python base fall back to `is_burst_active()`); the soundcard backends answer from the detectors' `active_burst_spans()` (`(carrier + CFO, narrow)`), using `burst_overlaps_session` (half widths 250 Hz narrow / 1250 Hz Wide, so adjacent default slots 550 Hz apart never overlap). The engine's session gates (control drain + transmit gate, `service_tx_queue`, peer-disconnect CW ID, watchdog, section 5) use `session_burst_active` on `session_carrier_hz`. Sim backends: `SimRigBackend::set_burst_span` (Rust), `forced_burst_span` (Python).
2. **Wide sessions keep passband LBT.** A Wide session occupies the whole passband, so BUSY there is in-band. `connected_data_held()` / `_connected_data_held()`: narrow session → own-slot burst only; Wide session → `is_tx_held()`. Session width = `narrow_only || control_gear.is_narrow()`. KG9NI's contacts were narrow (N1/N3), so the field case is covered. The "waiting on BUSY" status list shows Connected Wide DATA again.
3. **Skipped EOT ID is now auditable.** When `dead_peer_busy_timeout` ends a session that owed a § 97.119 EOT ID, the engine traces `[ID] EOT station ID skipped: channel occupied N s (dead_peer_busy_timeout)` and the `dead_peer_busy_timeout` log event carries `eot_id_skipped`.
4. **Bench B5 (`lbt_qrm_busy_hold`)** is a Wide scenario, so after fix 2 it measures a real hold again; `docs/benchmark-scenarios.md` row now says so.

Tests: Rust `connected_session_defers_only_to_bursts_on_its_own_slot_issue_62`, `dead_peer_busy_timeout_traces_skipped_eot_id_issue_62` (Gemini's `connected_session_bypasses_passive_busy_…_issue_62` now runs as a narrow session on 1700 Hz); Python equivalents in `test_issue62_shared_radio.py`.

Verified on `random`: workspace tests **393 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean (`cargo fmt --check` did not run: random has no rustfmt component, and CI does not check formatting). Python: the three #62 files plus `test_phase3`, `test_wave2_l2_reliability`, `test_wave4_l2_v2`, `test_header_consistency`, `test_m2_review_hardening`, `test_m3_review_hardening` pass. Undo-check (Rust and Python): reverting fix 1, 2 or 3 each makes its new test fail on the expected assertion.

### Follow-up fix (Gemini, 2026-12-16)

- **EOT slot anchoring:** `end_session_after_eot_locked` no longer resets `session_carrier_hz` to `1500 Hz` while `Disconnecting` still has a pending EOT `ID_FRAME` / CW ID (`finish_disconnect_to_idle_locked` resets it when done), and session-bound `PendingControl` frames check `is_burst_active_near(item.carrier_hz, item.gear_id.is_narrow())` directly in Rust and Python. Regression check added in `connected_session_defers_only_to_bursts_on_its_own_slot_issue_62` and `test_connected_session_defers_only_to_bursts_on_its_own_slot`.

## PR #79 — PSKReporter JSONL, narrow CQ `N1`, narrow Empirical-Bayes CIR (`fix/v0.5.3-pskreporter-cq-and-narrow-cir`)

### Claude's review fixes (2026-12-16)

1. **`ohf-qso` default gear `N2` → `N1`** (`qso_cli.py` `DEFAULT_QSO_GEAR`, `--gear` default and help, `docs/08` example and prompt) to match the GUI/TUI narrow CQ. Test: `test_ohf_qso_defaults_to_rugged_n1` in `test_qso_beacon_aprs.py`.
2. **Gear rule lives in `ohf-app`:** `ohf_app::rapid_qso_gear(narrow_only, active_slot_hz, wide_gear)` (+ `NARROW_QSO_GEAR`) replaces the copies in `ohf-gui` (`rapid_qso_gear` is now a thin wrapper with Wide default `G2`) and in both `ohf-tui` `/cq` and `/autocq` (Wide default `initial_gear`). Test: `rapid_qso_gear_tests` in `ohf-app/src/state.rs`.
3. **Narrow SNR shift vs ACM — checked, no threshold change.** Measured with the Python estimator (40 seeds per point, AWGN), old → new estimate at the narrow upshift points: true 6.5 dB (N1) 7.48 → 6.90; 11.5 dB (N2) 12.12 → 11.93; 15.5 dB (N3) 16.01 → 15.93. The old estimate read high; the new one is closer to the true SNR the ladder thresholds were set from, so upshifts now happen nearer their design points (N1 about 0.6 dB later, N2/N3 effectively unchanged). Revisit only if field logs show narrow links sitting a gear low.
4. **Python narrow EB estimator test:** `test_narrow_eb_lmmse_cir_parity_with_rust` in `bench/tests/test_wave3_l1_v2.py` mirrors the Rust `narrow_eb_lmmse_shrinks_empty_taps_and_preserves_multipath_taps` (unbiased +2 dB SNR, empty taps shrunk, lag-+2 tap kept).
5. **Startup JSONL logs the effective PSKReporter target:** new `pskreporter::effective_target(host, port)` (blank host → `DEFAULT_HOST`, port 0 → `DEFAULT_PORT`) is used by `PskReporterConfig` and by the `startup` / `skipped_udp` events in `main.rs`. Test: `effective_target_matches_what_the_reporter_sends_to`.
6. **Removed the unused `PskReporter::start`** (kept alive by `#[allow(dead_code)]`); `start_with_event_sink` is the one entry point.

Verified on `random`: workspace tests **398 passed, 0 failed, 1 ignored**; clippy `-D warnings` clean (no rustfmt on random, so formatting is unchecked). Python: `test_wave3_l1_v2`, `test_qso_beacon_aprs`, `test_header_consistency`, `test_m3_review_hardening`, `test_phase3` pass. Undo-check: dropping the off-center-slot rule, the blank-host fallback, the `ohf-qso` N1 default, or the Python narrow EB branch each makes its new test fail.

## PR #81 — File-transfer abort, message RF frequency, editable Rapid QSO CQ (`feat/v0.5.3-ux-polish-and-file-abort`)

### Claude's review fixes (2026-12-17)

1. **Abort carries the next epoch.** STREAM_RESUME abort meta is now `{rx_offset: 0, abort: true, side, epoch}`, where `epoch` is the stream epoch the *next* transfer uses. On a peer TX abort the receiver sets `rx_epoch = epoch ^ 1` with `rx_closed = true`, and on a peer RX abort the sender sets `tx_epoch = epoch`. Before this, the sender flipped its epoch without telling the receiver. Two cases then put the next file on the receiver's closed epoch, and every chunk of it was dropped: aborting the 2nd+ file before any data arrived, and aborting twice in a row.
2. **Local RX abort closes the stream** (`rx_closed = true`, epoch kept, peer told `rx_epoch ^ 1`). Late bursts of the aborted file are dropped instead of being spliced into the next one.
3. **Receiver adopts a new epoch on an open stream.** `deliver_stream_data` (Rust) and the Python mirror reopen when `ep != rx_epoch` even if not closed. A sender only flips after a fully ACKed transfer or an abort, so this recovers a lost abort frame.
4. **Mixed bursts:** `purge_stream_tx_locked` / `_purge_stream_tx_locked` drop the aborted stream's subframes from an in-flight DATA_BURST and re-queue the other streams' subframes. Previously only an all-file burst was dropped, so chat+file bursts kept retransmitting stale file bytes.
5. **Older peers:** new CONNECT/CONN_ACK capability `stream_abort` (`CAP_STREAM_ABORT`, always advertised). While connected, an abort toward a peer that lacks it is refused with an error the GUI/TUI shows; older peers read the frame as a resume request and clear the wrong side.
6. **Transfer cards:** STREAM_ABORT marks *every* unfinished card in that direction, because the daemon drops the whole Stream #2 queue. The old handler marked only the newest card, leaving the file on the air "sending" forever.
7. **CQ parity and placeholders:** GUI `cq_input` (main CQ / Auto-CQ) now starts from `format_rapid_qso_cq`, the same text the TUI `/cq` and `/autocq` send. `{CALL}` / `{GRID}` now match in any case.
8. **PSKReporter mismatch:**
   - `LinkStatus.pskreporter_active` now means "daemon started with `--pskreporter`" (paused reporting is not a mismatch, because a restart does not fix it).
   - The shared wording lives in `ClientConfig::pskreporter_running_mismatch_warning`, used by both GUI and TUI.
   - The warning is skipped in Remote mode.

Tests:
- Rust:
  - `stream_abort_gates_on_peer_cap_carries_epoch_and_strips_mixed_burst_pr81` (engine.rs)
  - `file_after_tx_abort_is_delivered_whatever_the_epoch_history_pr81` (l2_engine_tests.rs)
  - `stream_abort_marks_every_queued_card_and_cq_placeholders_ignore_case_pr81` and `pskreporter_mismatch_warning_only_when_restart_helps_pr81` (ohf-app lib.rs)
- Python: `test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81` (two-station, mirrors both Rust engine tests).
- The existing `file_stream_abort_tx_and_rx_keep_session_connected_and_allow_next_file` no longer asserts `true` from B's RX abort. Nothing had arrived, and a stream that is merely closed no longer counts as activity.

Verified on `random`:
- Clippy `-D warnings` is clean.
- Workspace tests: 410 passed, 0 failed, 1 ignored.
- Python ground-rule suites pass; the only other Python failures are the four known local-environment ones.
- Undo-check: reverting the receiver epoch handoff, the mixed-burst strip, the all-cards loop, or the Python equivalents makes the matching new test fail.

**NVIS bench gate is now a multi-seed mean** (`weak_signal_overdriven_pa_and_moderate_fading_acm_regressions`, `qso_efficiency_tests.rs`).
- The old gate was a single seeded run of `nvis_40m_3hz_20db` that had to reach ≥ 2000 bps.
- Adding the `stream_abort` capability makes CONNECT/CONN_ACK 13 bytes longer, which reshuffled that one fading run from 2393 to 1616 bps.
- Seed sweep 1007–1018: before the capability, mean 1774 bps with 1/12 seeds ≥ 2000; after, mean 1732 bps with 2/12 ≥ 2000. Both land on the same discrete rate levels, so the old gate passed on a lucky seed.
- The new gate runs seeds 1007–1014. Every run must complete with a good SHA-256 and stay under the Genie-L2 bound, and the mean must be ≥ 1650 bps (before 1806, after 1853 for those 8 seeds).
- Any change to frame bytes reshuffles single-seed results. Recalibrate this gate from a seed sweep, never from one run.

### Claude's fixes after the independent review of `4c5287a` (2026-12-17)

**Stale `rx_aborted` (Rust + Python).**
- `rx_aborted` is now cleared on session reset and whenever a FIN completes a transfer.
- Before this, a completed file whose FIN SACK was lost had its retransmitted final burst answered with a STREAM_RESUME abort. The sender then showed "Aborted by peer" for a file that had arrived.

**Abort frames are reliable and idempotent.** Control frames are still sent once; aborts now get their own retry layer.
- `unacked_aborts` / `_unacked_aborts`:
  - An abort is re-sent with the same seq after `2 × ack_timeout_sec` (counted from when it leaves the control queue), up to `MAX_ABORT_RETRIES = 3` times.
  - A SACK with that `ack_seq` stops the retries. A newer abort of the same stream side replaces an older one.
  - Session reset or leaving CONNECTED clears the list.
- Duplicates are detected by **seq**, not by epoch: `peer_abort_seqs` / `_peer_abort_seqs` keeps the last 16 applied `(stream_id, seq)`. A re-send is SACKed but never re-applied, and fires no callback.
  - Do not go back to epoch-based duplicate detection. With a 1-bit epoch, "already applied" looks the same as "the receiver has not seen anything of the transfer just queued". The two Rust two-station abort tests depend on that difference.
- On the receiver, a peer TX abort whose `next` epoch we are already receiving on (open on `next`), or that leaves us closed on `next ^ 1`, changes no stream state. The callback still fires. This stops a late abort from killing the peer's next file, and stops a completed file from being re-marked as aborted.
- A peer RX abort that arrives while our own TX abort for that stream is still unacknowledged is stale (it crossed ours). We re-send our abort and keep whatever we queued since.
- `abort_stream("tx")` flips `tx_epoch` only if the current epoch carried a transfer: data queued, sent or in flight, or a completed file. A repeat abort with nothing sent since re-sends the same epoch, so a lost first copy cannot make the second one look like the receiver's "next" epoch.

**The capability is a header bit.**
- `FLAG_STREAM_ABORT_CAP = FLAG_URGENT` (0x10) is set on CONNECT and CONN_ACK. URGENT has no meaning on those frames and neither engine reads it there, as with `FLAG_WIDE_N1_BRIDGE`.
- The `"stream_abort"` string is no longer added to our own `caps`, so CONNECT is back to its old size.
- `peer_caps_with_flags` / `_peer_caps_with_flags` adds `CAP_STREAM_ABORT` to `peer_capabilities` when the bit, or the legacy string, is present.

**Notices.**
- Every `last_notice` write in ohf-app and ohf-gui goes through `AppState::set_last_notice`, which bumps `last_notice_seq`. Do not assign `last_notice` directly.
- The TUI records `last_notice_seq` *before* running a command (`run_command` / `set_command_notice`). A notice raised during the command (for example "Cannot send file" from `/file`) therefore wins over the command's own "Queued …" banner.

**Other fixes.**
- **CQ sync is shared:** `sync_auto_cq_text` moved from ohf-gui to `ohf_app` (re-exported from `lib.rs`), and its test moved with it.
- **NVIS gate:** the 8-seed mean must be ≥ 1700 bps (seeds 1007–1014 measured 1806 now that CONNECT is its old size). Each seed must also reach ≥ 1300 bps (lowest measured: 1384), so a collapse on one or two seeds cannot hide in the mean.

Tests:
- Rust: `abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81` (engine.rs), `notice_raised_during_command_supersedes_its_banner_pr81` (ohf-tui ui.rs), `sync_auto_cq_text_updates_after_wizard_and_preserves_manual_edits` (moved to ohf-app lib.rs).
- Python: `test_abort_flag_cleared_duplicates_ignored_and_lost_aborts_retried_pr81`.
- `test_stream_abort_epoch_cap_gate_and_mixed_burst_pr81` now also waits for A's aborts to be SACKed, and no longer asserts that our own capabilities contain the string.
- Undo-check: reverting any one of these makes the new Python test fail: FIN clear, reset clear, seq dedupe, the receiver epoch guard, the crossed-abort re-send, the retry, SACK clearing, or the no-flip-on-idle rule.

## v0.5.4 SIMD DSP kernels (`feat/v0.5.4-simd-perf`)

### Claude's review fixes (2026-12-17)

**Results are CPU-dependent, so there is a scalar switch.**
- The AVX2+FMA and NEON kernels round differently from the scalar f64 reference. Before this branch, DSP output was bit-identical on every platform. Now it differs in the last bits between x86 with AVX2, aarch64 and scalar-only CPUs.
- Seeded benches (the NVIS 8-seed gate in `qso_efficiency_tests.rs` and the other goodput floors) draw different numbers on each.
- `ohf_phy::simd::set_force_scalar(bool)` and the `OHF_SIMD=scalar` (or `off` / `0` / `false`) env var force every dispatcher, x86 and aarch64, onto the scalar reference.
- Use the switch for reproducible bench and interop runs. Calibrate gates with SIMD on, because that is what ships.
- Every new SIMD dispatch site must go through `has_avx2_fma()` (x86) or `simd_enabled()` (aarch64), never `is_x86_feature_detected!` directly.

**ARM64 CI.**
- The new `test-linux-arm64-rust` job in `ci.yml` runs clippy and `cargo test --workspace --release` on `ubuntu-24.04-arm` for every PR.
- Before this, the NEON code was first compiled and tested in the release jobs at tag time.
- The argmax kernel test accepts a different index only when it is a genuine tie within rounding, since NEON forms |x|² with FMA.

**Other fixes.**
- **NaN parity:** `c64_real_axpy` and `c64_axpy` no longer skip a zero scale. `0 * Inf` / `0 * NaN` must still poison the output, as in the scalar loops they replaced.
- **Size bound:** `soft_symbols_from_llrs` checks the 128-point limit with a real `assert!`; it was `debug_assert!` before, so a release build would overrun the buffer.
- **Dead code:** the unused `mask0_indices` / `mask1_indices` tables are gone. `build_bit_labels` documents the MSB-first binary ordering that the demapper and soft-symbol code rely on.

Tests (ohf-phy):
- `axpy_zero_scale_keeps_nan_parity` and `force_scalar_is_bit_identical_to_reference` in `simd.rs`.
- `soft_symbols_refuse_more_than_128_points` in `constellations.rs`.

## v0.5.4 C ABI (`libohf` / `ohf.h`, `feat/v0.5.4-c-abi-ffi`)

### Claude's review fixes (2026-12-17)

`FfiRigBackend` (in `ohf-ffi`) is what a third-party host uses to drive a **real radio**, so it must
behave like `SoundcardRigBackend`, not like the zero-latency simulators:

1. **No stale abort latch.** `transmit()` clears `abort_flag` at the start of every burst, and
   `set_tx_inhibit(false)` clears it too. Before, TX Hold ON→OFF (or an Abort) while idle latched the
   flag and silently swallowed the next burst. Test:
   `idle_tx_hold_toggle_or_abort_does_not_swallow_next_burst`.
2. **The host can be told to stop a burst.** `on_tx_audio` is synchronous, so Abort / TX Hold / stop
   fire the new `on_tx_abort` callback (once per burst, from the requesting thread). The host can also
   poll `ohf_engine_tx_abort_requested()`. Hosts must also enforce their own PTT timeout. Test:
   `abort_and_tx_hold_signal_host_to_stop_blocking_playback`.
3. **Real-radio timing by default.** The `ohf_engine_config_t` fields `rx_turnaround_sec` (0.38),
   `post_sack_yield_sec` (1.8) and `ptt_lead_sec` (0.12, abortable) mirror the soundcard backend. Set
   them to 0 only for in-process loopback (`c_smoke.c` and the Rust tests do). Tests:
   `engine_config_applies_real_radio_timing_defaults_and_overrides`,
   `ptt_lead_precedes_audio_and_is_abortable`.
4. **Narrow slots.** The config fields `narrow_slots_hz` / `num_narrow_slots` plus
   `ohf_engine_set_narrow_slots_hz()` and `get/set_narrow_slots_hz` overrides. NULL/0 keeps
   single-carrier mode. Test: `engine_hears_narrow_bursts_on_configured_off_center_slots`.
5. **CI builds `-p ohf-ffi` alone.** It is built without ohf-rig `hardware`, which is the shipped
   configuration. CI asserts `libohf.so` has no `libasound` DT_NEEDED and links the static smoke test
   with rustc's `--print native-static-libs`.
6. **`build_sdk.py` derives the static-link system libraries from rustc.** They feed `ohf.pc`
   `Libs.private` and the README, and are no longer hand-written. The Windows release job now also
   links and runs `c_smoke` against `ohf.lib` with `/DOHF_STATIC /MT`.
7. **Docs and README use `$ORIGIN/lib` / `@executable_path/lib` rpaths**, not the cwd-relative `lib`.

**Rules for this crate:**
- When you add an `ohf_engine_config_t` or `ohf_engine_callbacks_t` field, append it at the end and
  update `ohf.h`, `ohf_engine_config_default`, the `None` callbacks table, and `c_smoke.c` together.
  The struct sizes are checked for equality.
- Any `L2RigBackend` hook that the soundcard backend overrides for real-radio behaviour (timing,
  abort, slots) must be considered for `FfiRigBackend` too.
- SDK archives are named by `build_sdk.sdk_archive_stem()` with `-sdk` **last**
  (`open-hf-2800-<ver>-<target>-sdk.tar.gz`). No release asset other than the runtime package may
  end in a runtime suffix (`-linux-<arch>.tar.gz`, `-macos-<arch>.tar.gz`, ...), because station
  update helpers pick by suffix (issue #84). Test:
  `test_sdk_archive_names_never_match_runtime_asset_suffixes_issue_84`.

## v0.6.0 Deep-SNR `OHFD30/60/120` (`feat/v0.6.0-deep-snr`)

### Claude's review fixes (2026-12-18)

1. **Python daemon accepts `--ohfd` / `--no-ohfd` / `--ohfd-center-hz` / `--ohfd-save-captures`.**
   ohf-gui always passes them, so without parser entries `ohf-daemon` exited at startup. OHFD
   stays ohf-modemd-only and is ignored with a note. Tests:
   `test_python_daemon_accepts_supervisor_ohfd_flags` (Python) and
   `build_daemon_args_ohfd_tokens_match_python_parser` (`ohf-app`, pins the exact tokens).
2. **A refused overlapping TX reports itself.** The soundcard `transmit()` and
   `transmit_long_beacon()` now share `transmit_burst()`, which returns this call's own outcome.
   - An engine `transmit()` refused while a beacon is on air sets `last_tx_keyed = false`,
     `last_tx_aborted = true`, so `account_tx` retries it.
   - The beacon path never writes the shared `last_tx_*` flags.
   - The UDP backend gained `transmit_long_beacon()`, which returns false under TX Hold, instead
     of the `tx_fn` always returning true.
   - Tests: `refused_engine_tx_during_ohfd_beacon_reports_aborted_and_beacon_keeps_status`
     (`ohf-rig`, needs ALSA's `null` PCM and skips without it) and
     `ohfd_beacon_reports_tx_hold_and_keeps_engine_tx_status`.
3. **`OHFD_TX` goes through `OpenHFLinkEngine::check_ohfd_tx_allowed()` and identifies only as this
   station.** The gate checks unattended mode, TX Hold, a transmitter already active, an idle link,
   no busy-held TX, a busy channel, and the bandplan policy for a narrow emission at the beacon
   carrier. The callsign (plus any `ExtendedCall` suffix) must be the local callsign or a
   registered alias (`is_own_base_callsign`). Test:
   `ohfd_tx_identifies_only_as_own_station_and_requires_idle_link` (`ohf-modemd`).
4. **`with_extended_timeout` no longer panics when `--tx-timeout` > 125 s.** It uses
   `min(125).max(max_tx_sec)`. Test: `watchdog_extended_timeout_with_tot_above_125s_keeps_configured_tot`.
5. **SSID callsigns.** `send_ohfd_payload` splits `NT7S-7` into `callsign: "NT7S"`, `ssid: 7`
   (`split_callsign_ssid`). The daemon parses `BASE-SSID` with `CallsignAddress::parse`, and an
   explicit `ssid` field still overrides it. Test: `ohfd_tx_splits_station_ssid_into_native_field`.
6. **`save_captures` works.** Each scan writes a rolling capture to `<log_dir>/ohfd_debug/`, pruned
   to `MAX_DEBUG_CAPTURES`, and shares `write_ohfd_capture()` with `OHFD_DUMP_CAPTURE`. Test:
   `save_captures_writes_rolling_scan_windows`.
7. **Dedup uses a 3 Hz carrier tolerance (`OhfdDedup`)** instead of rounded 2 Hz buckets, which
   re-reported a frame whenever rescan jitter crossed a bucket edge. Test:
   `dedup_suppresses_rescan_jitter_across_bucket_edges_but_keeps_distinct_frames`.
8. **`ohfd_payload_from_json` is strict.** Missing or `null` fields take their defaults, but wrong
   types and out-of-range values are errors; nothing is clamped or masked. Test:
   `ohfd_payload_from_json_rejects_out_of_range_and_mistyped_fields`.

**Rules for OHFD:**
- Anything that keys the transmitter outside the engine's own TX path must pass
  `check_ohfd_tx_allowed` (or an equivalent engine gate) and must identify as this station.
- Never read the shared `last_tx_*` flags for a transmission made on a thread other than the
  engine's. Use the per-call `BurstOutcome`.
- Every new daemon CLI flag that `build_daemon_args` emits needs a matching (possibly ignored)
  entry in `modem/open_hf_l2/cli.py`.

## v0.6.0 iGate fan-out (`ohf-igate`, PR #87, `feat/v0.6.0-igate`)

### Claude's review fixes (2026-12-18)

1. **APRS-IS sources must be APRS-IS-valid.** `aprs_is_callsign` (alphanumerics and `-`, 9
   characters at most) is used for OHFD sources, TNC2 relay sources and the igate's `qAO` call.
   Portable (`NT7S/P-11`) and long calls are skipped instead of being sent, dropped by the server
   and still counted. ExtendedCall status text uses `full_callsign`, which already has the suffix.
   Test: `aprs_sources_aprs_is_would_reject_are_skipped`.
2. **No Mic-E relay.** `StreamId::Aprs` carries only the info field and the relay writes
   `APOHF1` as the destination, so `` ` `` / `'` frames are rejected. Test:
   `mic_e_tnc2_frames_are_not_relayed`.
3. **`TcpAprsIsTransport` drains server lines before each send.** EOF, a read error, or more
   than 90 s of silence drops the connection, so the next packet goes out on a fresh login. Test:
   `tcp_transport_reconnects_after_server_close_without_losing_the_next_packet`.
4. **Fan-out dedup is per sink and includes `seq`.** The key is `(sink, call, schema, seq,
   band)`. Distinct balloon frames inside 120 s are all delivered, and a sink that failed is
   retried even if another sink accepted the frame. Tests:
   `distinct_seq_frames_inside_window_are_all_delivered`,
   `failed_sink_is_retried_even_when_another_sink_accepted`.
5. **Live callsign.** `IgateConfig::callsign_source` (the engine's `local_callsign`) is read per
   message, and a change re-logs APRS-IS (`AprsIsTransport::set_login_callsign`). The OHFD
   reporter callsign is also read per decode. Test: `live_callsign_change_updates_login_and_qao_path`.
6. **SondeHub `datetime` is the frame start.** `ServerEvent::OhfdRx` / `OhfdDecodeEvent` gained
   `frame_start_utc`, estimated from `start_sec` and the scan window end and rounded to the
   second. `time_received` stays the decode time. Tests: `frame_start_utc_backs_off_from_window_end_and_rounds_to_second`
   and the SondeHub payload test.
7. **The passcode status comes from the daemon.** `LinkStatus::igate_aprs_passcode_set` and an
   igate pause notice in `igate_last_error` are set by `L2ApiServer::set_igate_daemon_status`.
   GUI and TUI use `ohf_app::config::aprs_passcode_status`, and `aprs_passcode_env_set`, which read
   the client's environment, is gone. `OHF_APRS_PASSCODE` and the flags are documented in
   `modemd.env.example` and `docs/08-operator-setup-guide.md` (section H). Tests:
   `link_status_reports_daemon_igate_passcode_and_pause_reason`,
   `aprs_passcode_status_uses_daemon_report_not_client_env`.

**Rules for `ohf-igate`:**
- Never count an upload as sent if the destination will reject it. Validate it against that
  network's rules before sending.
- Anything that depends on the station callsign must read it live, because it changes with TNC
  `MYCALL`.
- Secrets live only in the daemon's environment. Clients learn their state from `LINK_STATUS`,
  never from their own environment.

## PR #90 (`fix/v0.6.0-qsy-acm-coaching`): Claude's review fixes (2026-12-19)

1. **Wide control gear G0 is kept.** `reset_wide_acm_locked` maps only `N1`/`N2`/`N3` to G1,
   like Rust startup and Python `set_narrow_only(False)`. `GearId::is_narrow()` also counts G0,
   so don't use it to decide what is valid on the wide ladder. Test:
   `wide_reset_keeps_configured_g0_control_gear_and_maps_n_gears_to_g1`.
2. **A redundant BW500 keeps the narrow ACM position.** The Rust #89 test and the Python test
   now cover a second `set_narrow_only(true)` while already narrow.
3. **`regulatory_abort` sessions are not completed** in `SessionEfficiencySummary`. Test:
   `regulatory_abort_session_is_not_completed`.
4. **Docs.** The QSY `fallback_sec` default is 30 s in `docs/06` and `docs/16`.
5. **Not changed:** the "replaced" end reason. The engine clears `last_disconnect_reason` at
   every new session, so when the monitor misses IDLE between sessions the real reason is
   already gone. "replaced" is the most it can know.

## PR #92 (`fix/v0.6.0-beta3-m9ian-findings`): Claude's review fixes (2026-12-19)

1. **Rail-clip detector rewritten (`ohf-rig/src/rail_clip.rs`, Python `rig_io.detect_upstream_rail_clipping`).**
   The first version false-positived on 426 of 2000 clean 16-bit sines, and on 293 of 400 at 1500 Hz.
   - The new test counts samples within half an LSB of each polarity's peak against an equally
     wide band just below it, `max(5% RMS, 3 LSB)`. The window counts as clipped at 20+ rail
     samples and a ratio of 2.5 or more.
   - Windows with 95% or more of their energy in the 4 strongest spectral peaks are skipped
     (`skipped_tonal`). A quantized tone whose period is a whole number of samples has too few
     distinct values for any histogram test, so a clipped *pure* tone is deliberately not
     reported.
   - Results: 0 false positives on 4,400 clean tones, noise and tone mixes, and 0 misses on 80
     clipped-noise cases from 1 to 3 sigma, at 48 and 44.1 kHz.
   - **Post-review fix (Gemini):** Normalized `near_rail_samples` by `eff_bins = max(width / LSB_16, 1.0)`
     so the 1-LSB rail bin compares apples-to-apples against the 18–21-LSB near-rail band. Without
     normalization, M9IAN's real ~2.3σ WAVs scored 0.47–0.97× (5/5 missed); with it, 5/5 caught
     (9.67–15.23×) and 0/5 GM0DYU false positives (`rail = 2`).
   - The detector moved from `ohf-l2` to `ohf-rig`, where `realfft` already lives, so `Cargo.lock`
     is unchanged. `RxRailClipReport` / `RxAudioProbe` stay in `ohf-l2`.
   - Tests: `clean_tones_and_noise_are_never_reported_as_upstream_clipping`,
     `attenuated_clipped_noise_is_detected_at_48k_and_44k1`,
     `m9ian_level_2p6_sigma_clipped_noise_is_detected`,
     `tone_dominated_windows_are_skipped_not_judged`, `python_parity_vector_counts_match`
     (expects rail 1149 / near-rail 142, `density_ratio > 150.0`, asserted in Python too), and
     Python `test_upstream_rail_clipping_detector_pr92`.
2. **The probe reads raw device samples.** `SoundcardRigBackend` fills the probe buffer from
   `mono_samples` before the `SincResampler`, because resampling rings around flat tops: 20 of 20
   clipped 44.1 kHz captures were missed after resampling. The cpal callback wiring has no
   automated test, since it needs a capture device.
3. **Python parity.** Python has `BaseRigBackend.probe_rx_audio` and `_RxHealthMixin.probe_rx_audio`
   / `_clip_probe_feed`, and `cli.py` reports `clipping_upstream` with the same log fields. Test:
   `test_probe_rx_audio_reports_rail_clip_from_raw_blocks_pr92`.
4. **The QSY retry counts from the end of `QSY_REQ` TX.** `rearm_qsy_proposal_after_req_tx_locked`
   runs when a REQ finishes transmitting (matching `req_qid == qid`). It sets the next retry, and
   a deadline of at least one retry interval, from that point. A due retry is postponed while the
   previous REQ is still queued (`qsy_req_still_queued_locked`), and skipped when `< retry_sec`
   remains before `deadline` so retry #2 isn't abandoned mid-TX. Tests:
   `qsy_retry_waits_for_queued_req_and_rearms_from_req_tx_end`, and the integration test
   `qsy_proposal_on_n1_control_gear_waits_past_wide_deadline`, which covers the engine wiring of
   `qsy_proposal_timing`.
5. **Docs.** `docs/08` section 8 documents the HARD-CLIPPED upstream warning and `rail_check: skipped_tonal`.

## PRs #91–#96, #98 (v0.6.0-beta.3 release batch): Claude's review fixes (2026-12-19)

1. **PR 95: the Windows daemon job no longer kills on close.** With `KILL_ON_JOB_CLOSE`, a crashed
   or force-killed `ohf-gui` closed the job and the daemon's stdin together, so `ohf-modemd` was
   terminated before its stdin-EOF dead-man could drop PTT (a CAT-keyed rig stuck on the air). The
   job now has no limit flags (`daemon_job_limit_flags`). `SupervisedDaemon::stop` calls
   `TerminateJobObject` only after the 4 s graceful stop times out. The daemon's managed `rigctld`
   is still in the daemon's own kill-on-close job. Test:
   `daemon_job_is_not_kill_on_close_so_stdin_deadman_can_unkey` (the Windows calls themselves are
   untested on Linux CI).
2. **PR 93: abort-retry deferral now in Python too.** `_service_abort_retries` skips while
   `_in_flight` is set, like Rust. This cannot starve retries: `run_tick` / `_run_tick` handle the
   SACK (clearing in-flight) before the retry check, and arm the next data frame later in the
   same tick. Test: `test_abort_retries_defer_while_in_flight_is_active_pr93`.
3. **PR 91: Python 30 m calling dial is 10.145 MHz**, matching Rust. Test:
   `test_band_calling_freqs_match_rust_ohf_rig_table_pr91` parses the Rust
   `BAND_CALLING_FREQS_HZ` and compares the whole table. The ohf-bench scenarios still simulate at
   10.133 MHz; that is a valid 30 m frequency, not a calling preset.
4. **PR 93: BUSY guard band.** `sync_busy_ohfd_guard` pushes the exclusion to the backend only
   when it changes (`applied_busy_exclude`). Previously every `emit_status` locked the BUSY
   detector. `effective_busy_exclude_band` also drops the exclusion when a narrow slot's signal
   (±200 Hz) overlaps the guard band, so that slot is never BUSY-blind. The default slots keep the
   guard. Test: `busy_ohfd_guard_is_pushed_only_on_change_and_never_blinds_an_overlapping_slot`.
5. **PR 93: the OHFD pause check is cheap.** `ohf-modemd` polls
   `OpenHFLinkEngine::ohfd_scans_should_pause` (one state lock plus the RX-health snapshot) instead
   of `get_status()` on every audio block. Test:
   `ohfd_scans_should_pause_matches_link_status_predicate`, an equivalence test; the per-block
   saving itself has no test.
6. **PR 93: new `UiFeature::PerBandTxGain`**, wired in `GuiParity` and `TuiParity`.

**Deliberate Rust/Python difference (documented):** the narrow-mode OHFD BUSY exclusion is
Rust-only, because the Python reference has no OHFD receiver. It is commented in
`effective_busy_exclude_band` (ohf-l2) and `ChannelBusyDetector` (`rig_io.py`).

## PR #100 (v0.6.0-beta.4 OHFD drive backoff / payload power / Stop TX): Claude's review fixes (2026-12-19)

1. **OHFD abort is beacon-scoped and never lost before keying.** `OhfdTxFn` now takes the
   beacon's own abort flag (`OhfdService::tx_abort_flag`, reset by `try_begin_tx`). The soundcard
   `transmit_long_beacon(audio, abort)` re-checks it when `transmit_burst` claims the transmitter,
   after publishing `beacon_owns_tx`; `OHFD_ABORT` sets the flag first, then calls
   `SoundcardRigBackend::abort_long_beacon`, which only acts while `beacon_owns_tx` is set (so it
   can never abort an engine L2 frame) and never touches the engine's `last_tx_*` flags. Tests:
   `ohfd_abort_is_scoped_to_the_beacon_and_never_lost_before_keying_pr100` (ohf-rig; skips if the
   ALSA `null` device is missing) and `ohfd_abort_stops_active_tx_and_rejects_when_idle` (modemd).
2. **UDP backend models OHFD air time.** `UdpAudioBackend::transmit_long_beacon` holds `tx_active`
   for the frame's real duration (polling the abort flag, TX Hold and shutdown every 20 ms) and
   delivers the audio only afterwards; an abort drops the frame undelivered. Engine transmits are
   refused as "not keyed, aborted" (retried) while a beacon is on air, as on the soundcard backend.
   Test: `ohfd_beacon_holds_air_time_and_abort_drops_it_pr100`.
3. **Older daemons cannot silently ignore the backoff.** New `LinkStatus.ohfd_tx_backoff_supported`
   (set by `decorate_status` when OHFD is active, serde default `false`). `send_ohfd_payload` refuses
   a non-zero backoff to a daemon that does not advertise it, with a notice (0 dB still goes out).
   Tests in `ohfd_tx_splits_station_ssid_into_native_field` (ohf-app) and
   `ohfd_tx_applies_tx_backoff_db_and_rejects_invalid_values` (modemd).
4. **Python `file_transfer.py` received names match Rust `sanitize_filename`** (split on `/` and
   `\`, reject `.`/`..`), for saved files and FILE_RX events. Test:
   `test_file_rx_sanitizes_windows_paths_like_rust_pr100` (test_m3_review_hardening).
5. **New `UiFeature` variants** `OhfdTxDriveAndPower`, `OhfdTxAbort`, `RigNominalPower`, wired in
   `GuiParity` and `TuiParity` (TUI rig power is the existing Tab 5 TX Power (dBm) field).
6. **Status poll sees OHFD changes.** The poll loop fingerprints the *decorated* status
   (`poll_status_and_key`), and the fingerprint now includes `ohfd_tx_active`, `ohfd_tx_count`,
   `ohfd_rx_count` and `ohfd_last_error`, so TX ACTIVE / Stop TX update within one 1 s poll.

## PR #97 (RX audio watchdog, TX audio error telemetry, mid-CQ QSY hardening): Claude's review fixes (2026-12-19)

1. **An unconfirmed PTT key still transmits.** `set_ptt(true)` returning `Ok(false)` (CI-V ACK
   missed or `1C 00` NAK'd on a VOX-keyed rig, rigctld non-`RPRT 0`, Kenwood CAT write failure)
   plays the burst as before PR #97 and as Python's soundcard `transmit` does (it ignores the
   result); only a driver `Err` refuses the burst with a TX audio error. One `ptt_unconfirmed`
   warning per run of unconfirmed keys (broadcast as a DaemonAlert). `PttWatchdog` now stays armed
   on `Ok(false)` so the stuck-key timeout still covers that burst. Test:
   `unconfirmed_ptt_key_still_transmits_and_warns_once_pr97` (ohf-rig).
2. **The RX audio tap has its own queue.** Each captured block goes to a dedicated `ohf-rig-tap`
   worker through its own bounded queue (`RX_TAP_QUEUE_CAPACITY`), not behind the detector
   queue, so a detector backlog never drops waterfall/OHFD audio (OHFD frames are coherent
   27.5–110 s captures). Tap drops count in `rx_audio_drops`. Test:
   `rx_tap_keeps_flowing_when_detector_is_stalled_pr97`.
3. **Preset QSY orders the narrow/wide switch by direction.** Narrow TX is legal on any segment
   and the engine services its TX queue as soon as a QSY completes, so `select_calling_preset`
   sends `SET_NARROW_ONLY true` *before* `SET_FREQ` (reverting it if the QSY fails) and
   `SET_NARROW_ONLY false` *after* it. The 2.5 s Auto-CQ settle is re-anchored to the QSY's
   completion in both `set_freq_hz` and `select_calling_preset`, which now share
   `send_set_freq_and_apply`. Test: `select_calling_preset_orders_narrow_switch_by_direction_pr97`.
4. **A failed preset QSY restores the Auto-CQ gear** that the optimistic narrow switch forced to
   N1 (same test).
5. **RX stall alerts are rate-limited.** The daemon logs every `rx_audio_stall` to JSONL but
   broadcasts it as a DaemonAlert at most once per 5 minutes (`AudioAlertThrottle`); the client
   still sees every stall/recovery transition through `LinkStatus`. Test:
   `rx_stall_alerts_are_rate_limited_but_other_alerts_are_not_pr97` (modemd).
6. **Recorded Rust/Python differences (deliberate):** the Rust engine ends a DGRAM/beacon as
   `failed` with reason `TX audio error: …` when `backend.last_tx_error()` is set; Python reaches
   the same `failed` state through its `tx_exc` path (reason `TX error: …`), because the Python
   backend raises where the Rust backend records. The RX stall/silence watchdog, stream reopen,
   TX-refused-during-CAT-QSY guard and `ptt_unconfirmed` warning are Rust-soundcard-only; the
   Python soundcard backend has none of them.

## PR #101 (v0.6.1 Open Specification OHF-001..004): Claude's review fixes (2026-12-19)

1. **Waveform conformance is tolerance-based.** OHF-001 §7.4 now defines the RRC and Kaiser
   filters exactly; `l1_v2_vectors.json` publishes `filter_taps` and a 64-sample
   `usb_audio_excerpt` per burst. OHF-004 requires the excerpt within `1e-6` (or EVM ≤ −35 dB);
   `usb_audio_q1e9_sha256` is informative only (it pins the Rust reference). `verify_cleanroom.py`
   rebuilds both filters from the formulas and synthesizes the whole G1 burst from the tables.
2. **CBOR encoding is specified** (OHF-003 §3.4): definite lengths, shortest heads, keys in the
   order the spec lists them (not RFC 8949 sorted order). The verifier checks key order and
   re-encodes every CBOR body byte-exactly. Keep `CBOR_KEY_ORDER` in the verifier in step with
   the spec tables when adding keys.
3. **Bulletin vector goes through `TxBulletin::prepare`**, so `bid` and `sha8` follow the spec
   formula; the verifier checks `bid = max(1, crc16(orig || title || sha8))`.
4. **Compression vectors are frozen and decode-only** (`FROZEN_ZSTD_HEX` / `FROZEN_ZLIB_HEX` in
   `ohf-l2/tests/spec_conformance.rs`), so a zstd or flate2 bump no longer breaks the drift guard.
5. **The verifier reads preamble and filler LFSR parameters from the tables** instead of
   hard-coding them.

## PR #102 (v0.6.1 opt-in ML telemetry collector & Cloudflare ingest): review notes (2026-12-20)

Reviewed `feat/v0.6.1-ml-telemetry` at `153998e` against `main` (`4550a89`). Do the fixes on
`feat/v0.6.1-ml-telemetry`. Every fix gets a regression test that fails without the fix.

**Verified correct:**
- Both opt-ins default OFF in `ClientConfig`, GUI Setup, TUI Setup, `/mltelem`, and `ohf-modemd`.
  Supervisor emits `--no-ml-telemetry` when disabled. Audio requires the JSONL opt-in as well.
- Disabled service creates neither `ml_install_id.txt` nor `ml_callsign_salt.txt` until Preview
  or opt-in. Salt is 256-bit hex, written `0600` on Unix, and the privacy test checks it never
  appears in the preview ZIP. Callsigns become `anon_` + 12 hex of salted SHA-256; grids keep
  4 characters. `ohfd_rx` `payload` / `raw_hex` and `file_rx_complete` are dropped.
- `UiFeature::MlTrainingTelemetry` is wired in both `GuiParity` and `TuiParity`.
- Overlap-save 48→12 kHz matches single-shot (`max_err < 1e-12`). BUSY clips are 3.0 s at 12 kHz.
- Simulated `--backend udp` refuses a non-loopback upload URL. `stop()` cancels curl via the
  stopped flag and only spools; it does not wait on the network.
- `cw_notched_bins` is recorded on PHY results; the un-notched fallback reports `0`.
- Local checks on this review VM: `ohf-modemd` ML telemetry unit tests 6/6; `ohf-app`
  URL/supervisor tests 2/2; TUI Setup tests including `/mltelem` 5/5;
  `node --test tools/telemetry-ingest/test/worker.test.mjs` 5/5.
- Diagnostics packs JSONL / failed WAVs / OHFD debug from `log_dir`; it does not pack
  `ml_callsign_salt.txt`. URL userinfo/query/fragment are stripped in the diagnostics snapshot.

**Must fix:**

1. **Python `ohf-daemon` exits on the new supervisor flags (startup break).**
   `build_daemon_args` always appends `--no-ml-telemetry` when the opt-in is off (the default),
   and `--ml-telemetry` / `--ml-telemetry-audio` / `--no-ml-telemetry-audio` /
   `--ml-telemetry-url=...` when it is on. `modem/open_hf_l2/cli.py` does not accept any of
   those tokens. Confirmed:
   `build_daemon_parser().parse_args(["--supervised","--callsign","NT7S","--no-ml-telemetry"])`
   exits 2 with `unrecognized arguments: --no-ml-telemetry`. The other four tokens also exit 2.
   CI Python job `test_gui_telemetry_and_cat.py` stayed green because it never launches
   `ohf-daemon` with the new supervisor flags.
   GUI/TUI still fall back to Python `ohf-daemon` when `ohf-modemd` is missing
   (`discover_daemon` tries `ohf-daemon` and `.venv/bin/ohf-daemon`). This is the same class of
   bug as `--ohfd` / `--pskreporter` / iGate flags, which the Python parser already accepts and
   ignores. Accept (and ignore, with a one-line warning if telemetry was requested) every
   supervisor ML token. Add `test_python_daemon_accepts_supervisor_ml_telemetry_flags` next to
   `test_python_daemon_accepts_supervisor_ohfd_flags` in
   `modem/tests/test_gui_telemetry_and_cat.py`, covering both the default `--no-ml-telemetry`
   line and the enabled `--ml-telemetry --ml-telemetry-audio --no-ml-telemetry-audio
   --ml-telemetry-url=...` lines.
   Also add a `build_daemon_args` unit test that the emitted tokens match that parser, like
   `build_daemon_args_ohfd_tokens_match_python_parser`.

2. **Default ingest host does not resolve.** `DEFAULT_ML_TELEMETRY_URL` is
   `https://ohf-telemetry.nt7s.com/v1/telemetry`. On 2026-12-20,
   `curl https://ohf-telemetry.nt7s.com/health` failed with `Could not resolve host`. An
   operator who opts in with the default URL will queue bundles and record upload errors until
   the Worker, R2 bucket, and DNS exist. Deploy that endpoint before merging, or keep the
   collector OFF and refuse Upload Now until a reachable URL is configured. Ship a default
   hostname only after `/health` answers.

**Should fix:**

3. **Audio opt-in still carries callsigns in the waveform.** JSONL hashing does not apply to
   WAV samples. Failed-burst clips are the received USB audio of an OHF burst; a decoder can
   read `src`/`dst` from the header. The 3 s BUSY / clear clips can also contain voice, CW, or
   other digital modes. The GUI hover text mentions nearby band signals; say plainly that
   audio clips can identify stations, and keep the second opt-in. Prefer documenting this in
   Setup, `/mltelem`, and the ingest README.

4. **Audio opt-in silently turns failed-WAV saving back on.** In `ohf-modemd` `main.rs`,
   `effective_save_failed_wavs = (cli.save_failed_wavs || ml_telem_audio) && !cli.no_save_failed_wavs`.
   An operator who turned Save Failed WAVs off still gets `failed_bursts/*.wav` written locally
   when ML audio is on. If that is required for the collector, say so in Setup; otherwise
   collect clips without changing the operator's failed-WAV setting. Add a CLI/supervisor test.

5. **Invalid endpoint URL can still be saved.** GUI Setup paints a warning; `setup_valid`
   ignores the ML URL, so Save & Start and Save Only still call `save_config` with whatever
   is in the field. TUI Setup rejects a bad URL in the editor. `/mltelem` has no URL setter.
   Supervisor forwards a non-default URL as `--ml-telemetry-url=...` with no validation.
   Daemon `validate_endpoint_url` accepts any string starting with `https://`, including
   `https://` with an empty host. `is_valid_ml_telemetry_url` also accepts `https://` URLs
   that contain userinfo (`@`). Use one shared validator on Save, in the supervisor, and in
   the daemon before the first POST. Reject `https://` URLs that contain userinfo.

6. **Ingest Worker is an unauthenticated public write endpoint.** Anyone who can POST a ZIP
   with the expected headers can fill the R2 bucket. ZIP acceptance is `PK\x03\x04` plus an
   EOCD scan, so a non-archive can pass. `X-OHF-Has-Audio: 1` is client-controlled and raises
   the cap from 512 KiB to 3 MiB even for JSONL-only bodies. README asks for a Cloudflare WAF
   rate-limit rule; `wrangler.toml` does not create one. CI never runs
   `node --test tools/telemetry-ingest/test/worker.test.mjs`. Add that step to
   `.github/workflows/ci.yml`. Tighten ZIP checks if the training pipeline will unzip
   untrusted objects (reject path traversal names, cap uncompressed size).

7. **`CurlHttpPostTransport` has no test.** Upload tests inject `MockPostTransport`. Add a
   loopback HTTP test that a real curl POST of a spool ZIP succeeds, a non-2xx is retried,
   and `stop()` kills an in-flight curl without waiting for `--max-time`.

8. **Operator docs were not updated.** README, `WINDOWS.md`, GUI operator guide, and
   `packaging/linux/modemd.env.example` do not mention `--ml-telemetry`, the audio opt-in, or
   Preview. Headless installs need an `EXTRA_ARGS` example. Record here that ML telemetry,
   `acm_step`, session-log `spot_rx`, and `cw_notched_bins` are **native `ohf-modemd` only**;
   the Python engine still emits spots only through `on_spot_rx` and does not write
   `acm_step`. That split is acceptable if it is commented in both daemons and in this file.

9. **`busy_snapshot` scrubbing is numeric/bool pass-through.** `scrub_busy_map` copies every
   numeric or boolean key (and nested maps) from the session event, plus validated
   `branch` / `votes` / `band` / `reason`. Nested strings are dropped. Prefer an explicit
   key allowlist so a future field has to be reviewed before it is uploaded. Keep the
   `secret_leak` test, and add one live `busy_levels_snapshot()` fixture so `branch` tokens
   such as `wideband+tonal+peak` stay accepted.

10. **Install id file mode.** `load_or_create_install_id` uses `fs::write` (typically `0644`).
    The salt uses `0600`. Match the salt for the install id as well; it is a long-lived
    correlator sent in `X-OHF-Install-Id` and stored in R2 custom metadata.

**Not changed / residual:**
- Preview is allowed while upload is still disabled, so the operator can inspect a bundle
  before opting in. That creates the salt and install id on disk; the privacy test covers
  the disabled-start case.
- Each daemon start opens a new `ohf_session_*.jsonl`, so the in-memory session offset
  starting at 0 is correct for the current file. A crash before `stop()` can lose the
  unflushed tail of that session (idle flush is 30 minutes).
- `hash_callsign` keeps 48 bits. With a per-install secret salt this is a local pseudonym.
- Worker `/health` reports schema from `SUPPORTED_SCHEMA`; ingest compares the header to
  that same value.

## PR #114 (UW coherence on mid-burst CFO steps and 25-tap preamble CIR fallback, #113): review notes (2026-12-22)

Reviewed `fix/v0.6.1-eq-coherence-and-ssb-filter-cir` at `d411e91` against `main` (`5d827f7`).
Do the fixes on `fix/v0.6.1-eq-coherence-and-ssb-filter-cir`. Every fix gets a regression test
that fails without the fix. Live receive is `HARQPhyModem` / Rust `ohf-phy`. `ohf_bench.py`
and `bench/tests` still decode with `BenchModem`.

**Verified correct:**
- `estimate_uw_cirs` coherence is now `Re(sum(h_k* · h_{k+1})).max(0) / sum(|h_k||h_{k+1}|)`
  in `native/crates/ohf-phy/src/equalizer.rs` and `BenchModem._estimate_uw_cirs`. The hum
  canceller uses the same `Re()` form in `hum.rs` and `_cancel_uw_mains_hum`.
- PRE25 (`estimate_preamble_wide_cir`, 25 taps, lags −8..+16) is wired on the Rust and
  `phy_bridge` fast path and HARQ path. Fast path tries the 15-tap UW equalizer first, then
  PRE25 if CRC fails or `evm_db + est_snr_db > 2.5`. PRE25 replaces a passing UW decode only
  when both passband edges are rolled off ≥ 3 dB, coherence ≥ 0.985, and EVM improves by
  > 1.5 dB. HARQ evaluates PRE25 only after the UW candidate fails CRC.
- Follow-up `d411e91` covers the AGC `g_k` floor, CW-notch transfer onto preamble symbols,
  SRO-aligned preamble extraction, and the ISI-free residual window `[16..24]`.
- Local checks on this review VM: `modem/tests/test_issue113_eq_hardening.py` 3/3, including
  the N3 −1.83 Hz step, noiseless and +16 dB G4 through the HB9AK taps, AGC 0.15 drop,
  CW +500 Hz, 150 ppm SRO, and RV0-fail then RV1. Rust
  `mid_burst_cfo_step_narrow_n3_decodes_cleanly`,
  `sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir`, and
  `preamble_wide_cir_guards_degenerate_single_block_and_lag16_isi` passed
  (`cargo test -p ohf-phy --release --locked`).
- Same synthetic N3 −1.83 Hz step decoded on both `HARQPhyModem` and `BenchModem`
  (EVM −20.11 dB). The coherence fix is on the shared UW estimator, so the bench decoder
  gets that part.
- Same noiseless G4 burst through the HB9AK 2.4 kHz taps: `HARQPhyModem` decoded, EVM
  −32.57 dB, SNR 40.45 dB.

**Should fix:**

1. **`BenchModem.decode_baseband` never uses the 25-tap preamble CIR.**
   `estimate_preamble_wide_cir` exists at `bench/open_hf_bench/modem.py` line 756, and
   `phy_bridge.py` calls it. Payload decode in `decode_baseband` still calls only
   `_equalize_and_decode_blocks` (lines 1324–1337). `decode_usb_audio` goes through that
   same function, so `ohf_bench.py rx` and `bench/tests` stay on the 15-tap path.
   Confirmed on the noiseless G4 + HB9AK burst that `HARQPhyModem` decoded: `BenchModem`
   returned `payload_ok=False`, EVM −11.39 dB, SNR 15.68 dB. The PR text claims
   bench/modem reference parity. Wire the same PRE25 rescue, SRO preamble window, and
   notch-omega transfer into `decode_baseband`, and add a bench test that the noiseless
   HB9AK G4 burst decodes there too.

2. **Reported coherence, ACM, and the PRE25 gate still use `|sum|`.**
   Equalizer and hum coherence now use `Re()`. These still use magnitude:
   - `measure_uw_channel_metrics`: `equalizer.rs` line 172 (`num_c.norm()`),
     `bench/open_hf_bench/modem.py` line 390
   - tracker `uw_coherence`: `sync.rs` line 718, `bench/open_hf_bench/sync.py` line 555
   ACM caps wide gears when `doppler_coherence` is below 0.85 or 0.935
   (`ohf-l2/src/acm.rs` lines 242–250, `engine.rs` lines 2117–2122; Python `acm.py`
   lines 137–145). PRE25 is skipped when tracker coherence is below 0.96
   (`modem.rs` line 869, `phy_bridge.py` line 551). The PR diagnosis is that `|sum|` is
   blind to a constant per-block phase rotation. On a synthetic wide G4 burst with a
   −1.83 Hz step at +20 dB, `HARQPhyModem` decoded and reported `doppler_coherence`
   0.975, above the 0.935 ACM ceiling. On the synthetic N3 step the same reported
   metrics fell to about 0.84, so that synthetic case does not reproduce the WAV figure
   of 0.9993. Switch the reported metric and the tracker to `Re()` as well, or document
   why ACM and the PRE25 gate should keep `|sum|`. Add a test that a residual mid-burst
   rotation drops the coherence ACM reads.

**Also fix:**

3. **`modem/tests/test_issue113_eq_hardening.py` is not in CI.**
   The Python job in `.github/workflows/ci.yml` runs an explicit script list and does not
   include this file. The matching Rust tests run under `cargo test --workspace`. Add the
   Python file to that job, next to the other PHY regression scripts.

**Not re-run / residual:**
- On-air `#113` WAV EVM numbers, the 27-scenario scorecard, and the XARA head-to-head
  were not remeasured. Those WAVs are not in the tree.
- Workspace clippy and full `cargo test --workspace` were not re-run locally. At notes
  time, CI on `d411e91` had succeeded for Python L2, Linux Rust tests/clippy, ARM64
  Rust and smoke, Windows, Arch, and Linux x86_64 smoke. macOS ARM64 was cancelled.
  Release publish was skipped.
- Hum cancellation divides the header/payload symbol stream by a fitted `g(t)`. PRE25
  preamble symbols are sampled without that cancellation. An 8% and a 20% 60 Hz AM
  probe did not trip the canceller (`hum_freq_hz=0`), so that mismatch was not
  reproduced.
- PRE25 returns `coh=0.99`, which keeps `use_tv` false. That is gated on quasi-static
  coherence and on `g_coh >= 0.95`.

## PR #116 (OHF500 narrow throughput Phase A): review notes (2026-12-22)

Reviewed `feat/v0.6.1-ohf500-narrow-throughput` at `47b7970` against `main` (`d2e208e`).
Do the fixes on `feat/v0.6.1-ohf500-narrow-throughput`. Every fix gets a regression test
that fails without the fix. Live L2 is Python `modem/open_hf_l2` and Rust `ohf-l2`.
CI runs `modem/tests/test_wave4_l2_v2.py`.

**Verified correct:**
- Narrow ladder sizes match the PR text, and a max burst with 11-character callsigns
  stays inside the updated limits: G0 96 B × 1 = 144 blocks / 17.54 s; N1 128 B × 3 =
  384 B / 156 blocks / 18.74 s; N2 160 B × 5 = 800 B / 152 blocks / 18.34 s; N3
  224 B × 6 = 1344 B / 162 blocks / 19.34 s. `MAX_BURST_SUBFRAMES` is 16, so six N3
  subframes fit the existing burst format. Header `n_payload_blocks` is a u8.
- Follow-up `47b7970` guards match the code. A narrow session SACK upgrades from N1
  only when the session is bound, the SACK is positive, `force_robust` is clear, the
  outbound SNR report is fresh, and local ACM is already at the target. Stateless
  DGRAM ACKs and HARQ NACKs stay at N1. A lost N2/N3 SACK steps down to N1 or G0, and
  a further duplicate from N1 or G0 holds G0 until a newer outbound report.
  `handle_connect` calls ACM with no SNR, and narrow initial feedback does not upshift
  when `rx_snr_db` is missing. CONN_ACK stamps the outbound report when SNR is present.
  Wide Classic still takes the second CONN_ACK tick; narrow does not.
- Local checks: `modem/tests/test_skywave_acm_fixes.py` passed, including
  `test_narrow_500hz_fast_acm_and_adaptive_sack_stepdown`. Rust
  `narrow_500hz_adaptive_sack_upgrades_and_steps_down_on_force_robust` and
  `narrow_500hz_fast_initial_jump_and_single_ack_headroom_upshift` passed.

**Should fix:**

1. **Deep-fade rechunk no longer finishes under the CI test timings.**
   `test_issue11_urgent_preemption_and_deep_fade_burst_rechunk` in
   `modem/tests/test_wave4_l2_v2.py` uses a wide G4 session, drops SNR to +2 dB, and
   sets `ack_timeout_sec=0.5` with `max_harq_attempts=2`. On `main` it delivers all
   1500 bytes. On `47b7970` it stops at `rx=896/1500`. CI Python job
   `Python L2, TNC, KISS & Compliance Tests` failed on that assertion. The PR text
   says `test_wave4_l2_v2.py` passed.

   The G2 RV3 retry is decoded and the receiver delivers 896 bytes. The sender has
   already given up on that sequence and rechunked to G0. Each later G0 frame is
   offset 0, length 96. The receiver SACKs it, and the SACK arrives after the sender
   has used both HARQ attempts and allocated a new sequence. SACK handling requires
   `inf.seq == ack_seq` (`link_engine.py` lines 5046–5051), so the late SACK is
   ignored and `tx_acked_offset` stays 0. The sender keeps transmitting offset 0.
   The receiver already has `rx_offset` 896, and the overlap skip at lines 4051–4055
   only keeps a partial overlap, so a frame that ends at or before `rx_offset` adds
   no bytes. A 45 s wait and a 120 s wait both stayed at 896.

   The same PR-head sim completed 1500/1500 with `ack_timeout_sec=6.0` and 2 attempts,
   and with `ack_timeout_sec=4.0` and 5 attempts. `ohf-modemd` defaults
   `--ack-timeout` to 6.0. The stall is demonstrated for the CI test timings. Make
   that test pass again: keep a SACK window that covers the longer G0 over, or let a
   late OK SACK for the just-abandoned sequence advance the sender. Rust uses the
   same G0 profile through `gear_profile()`, and the same seq match is in
   `engine.rs`. The failing test is Python-only; Rust CI on this head succeeded.

2. **Wide fallback now uses the larger G0 and N1 bursts.**
   `gear_profile()` returns the narrow ladder for G0 and N1, and the wide
   `GEAR_LADDER` entries were updated to the same sizes. A wide session that falls
   back to G0 now sends 96 B in 17.54 s. On `main` that G0 burst was 48 B. Wide N1
   is now 128 B × 3 = 384 B in 18.74 s. `ml_acm.rs` `expected_cycle_sec` changed the
   G0 and N1 payload and cycle times for both narrow and wide sessions. The Classic
   wide upshift branch is unchanged. The PR sentence "Wide-mode ACM behavior is
   completely unchanged" does not cover these fallback burst sizes. The deep-fade
   failure above is that wide fallback path. Say which wide G0/N1 sizes are intended,
   and keep the scorecard claim in item 3 tied to a rerun.

**Also fix:**

3. **Scorecard, XARA, and the "all Python suites passed" lines were not reproduced
   here.** The 27-scenario scorecard, the XARA table, workspace clippy, and full
   `cargo test --workspace` were not re-run on this review VM. Re-run them on the
   head that includes the deep-fade fix, and update the PR text if the wide
   scorecard numbers move.

**Not re-run / residual:**
- CI on `47b7970`: Python L2 failed on the deep-fade test. Linux Rust tests/clippy,
  ARM64 Rust and smoke, Windows, Arch, and Linux x86_64 smoke succeeded. macOS ARM64
  was cancelled. Release publish was skipped.
- `HEADER_COMBINE_TTL_SEC` rose from 25 s to 45 s in Rust `ohf-phy` and Python
  `HARQPhyModem`, for every gear. The combine slot is still `(narrow, carrier/50 Hz)`
  and does not include callsign or sequence. Combine still requires a successful
  header LDPC decode. No false combine was reproduced. The longer TTL is what lets a
  19.34 s narrow retry still meet a header that failed on the previous over.
- On-air throughput versus VARA 500 was not remeasured.

## `feat/ohfd-decode-and-web-tx` review (`319f8d7`, after `50a75f4`)

Independent review of `feat/ohfd-decode-and-web-tx` at
`319f8d7f0111d970b7973e3000fe47e0a9e78a98` (16 files, `50a75f4..319f8d7`).
Review only: the feature branch was not edited. No pull request exists for
this branch, and CI runs only on pull requests to `main` and pushes to
`main`. `random` did not resolve from the review host. Checks below ran on
`cursor`, which is not `ghostwheel`.

**Verified on this head:**
- `cargo test -p ohf-igate -p ohf-decode --release --locked`: 11
  `ohf-decode` tests and 14 `ohf-igate` tests passed.
- `cargo clippy -p ohf-igate -p ohf-decode --release --locked --all-targets -- -D warnings`
  passed. Cargo still warns that `ohf-igate` lists unused `chrono`; that
  warning is outside these two packages' clippy deny set.
- Committed `web/ohfd-tx/ohfd_encode.wasm` passed the golden-vector and
  range-reject checks in `test_wasm.mjs`.
- `ohfd-decode --wav /tmp/test.wav --dial 14.085M --pretty` decoded the
  WASM test WAV as `NT7S-2`, OHFD30, weather payload, SNR −17.9 dB.
- The same frame also decoded from 44.1 kHz, 48 kHz, and 192 kHz WAVs,
  from sample-aligned UDP, and from Linux IPv4 multicast.
- The 5-field PSKReporter receiver template `0x9A92` with scope count 1
  matches `ohf-modemd`. `--rx-call` keeps the SSID for APRS-IS and
  SondeHub. PSKReporter strips the SSID to the base call. The APRS
  passcode is read only from `OHF_APRS_PASSCODE`.
- On this Linux host, binding the multicast group address works. Leaving
  `sin_len` at 0 is safe on current macOS: XNU overwrites `sa_len` from
  the `bind` length.

**Should fix:**

1. **UDP and RTP drop sample alignment on every packet.** `stdin` keeps a
   carry buffer for a partial sample (`main.rs` lines 658–701).
   `run_udp_mode` decodes each datagram on its own
   (`native/crates/ohf-decode/src/main.rs` lines 865–869) and
   `decode_real_bytes` discards a trailing partial sample
   (`native/crates/ohf-decode/src/audio.rs` lines 233–241). The same
   −18 dB OHFD30 WAV decoded over UDP when packets were 960 bytes, and
   produced 0 decodes when packets were 961 bytes. A clean copy of that
   frame still decoded with 961-byte packets, but reported SNR fell from
   −1.2 dB to −17.5 dB. Keep one carry buffer in `run_udp_mode`, append
   each payload, and decode only whole frames. Do the same for `cf32`.
   Add a regression that fails when an odd-length UDP packet is decoded
   without carrying the leftover byte.

2. **Windows multicast binds `0.0.0.0`, so simultaneous band instances
   share traffic.** The skimmer guide says one instance per HF band can
   run at once. The Unix path binds the group address. The non-Unix path
   binds the port on every interface and then joins the group
   (`main.rs` lines 792–797), so every instance on port 5004 receives
   every joined group. On Windows, set `SO_REUSEADDR`, bind the multicast
   group address, then join the group.

3. **Shutdown drain gives up before one SondeHub or APRS send can
   finish.** `ohfd-decode` waits 5 seconds (`main.rs` line 39, used at
   line 539). The igate worker can spend 15 seconds in one SondeHub
   `curl` (`fanout.rs` line 244), and APRS-IS connect timeout is 10
   seconds. `drain_and_stop` sends `Shutdown` with a blocking `send`,
   then waits, and on timeout sets the stop flag and detaches
   (`fanout.rs` lines 456–468). The worker loop exits when the stop flag
   is set and drops whatever is still queued. A full 256-slot channel can
   also stall shutdown before the 5 second timer starts. Make the drain
   budget cover one SondeHub timeout plus one APRS connect, bound the
   `Shutdown` send, and on timeout keep draining until the deadline
   instead of setting the stop flag immediately. Add a test where the
   sink blocks longer than the drain timeout.

**Also fix:**

4. **PSKReporter sequence numbers start at 1.** `ohf-modemd` starts at 0,
   and its test expects the first packet to carry sequence 0. This client
   starts at 1 (`native/crates/ohf-decode/src/pskreporter.rs` line 346).
   RFC 7011 sequence numbers count data records already sent, so the
   first packet is 0. The template, scope count, 5-byte frequency, and
   `1 + included` increment otherwise match modemd. Initialize `seq` to 0.

5. **RTP locks onto the first audio SSRC and never lets go.** If
   `--rtp-ssrc` is omitted, the first non-RTCP packet wins
   (`main.rs` lines 845–856). A `radiod` restart changes SSRC, and the
   decoder then ignores the new stream until the process is restarted.
   Payload type is logged and otherwise ignored. If no packets for the
   locked SSRC arrive for a few seconds, unlock and accept the next audio
   SSRC. Reject payload types other than L16 unless the user sets
   `--format`.

6. **PSKReporter shutdown can drop the last batch.** `stop()` waits 2
   seconds (`pskreporter.rs` lines 525–538). DNS uses `to_socket_addrs`
   with no timeout. If resolve or send is slow, the worker is detached
   and pending spots are lost. A WAV batch depends on this final flush,
   because the normal flush interval is about 5 minutes. Give the final
   flush a bounded DNS timeout and wait long enough for that flush, or
   send the last datagram on the calling thread during `stop()`.

**Residual:**

7. **The committed WASM is not the binary this tree rebuilds.**
   `web/ohfd-tx/build_wasm.sh` looks for `rust-lld` only under
   `~/.rustup`. With `wasm-ld` on `PATH`, a rebuild succeeded, passed the
   same golden vectors, and produced a 6408-byte module. The committed
   file is 6312 bytes. The code section is 4986 bytes rebuilt versus 4890
   bytes committed. Search `RUSTUP_HOME` and `PATH`, and check the
   rebuilt hash in CI.

8. **WASM is outside CI.** Once a pull request exists, workspace tests
   will cover `ohf-decode`. Nothing in CI builds or runs `web/ohfd-tx`.

9. **Pending PSKReporter spots coalesce by call and band, and a later
   mode is kept only if its SNR is higher.** `should_report` treats a
   mode change as reportable after 5 minutes, but a spot still waiting to
   flush can hide an OHFD30-to-OHFD60 change. Replace the pending spot
   when mode or frequency changes, not only when SNR rises.

## PR #125 (MYCALL HARQ NACKs, ACM session reset, SNR-aware tx_check, #123/#124): review notes (2026-12-23)

Reviewed `fix/v0.6.1-mycall-harq-acm-reset-txcheck` at `b151a26` against `main` (`69ca604`).
Do the fixes on `fix/v0.6.1-mycall-harq-acm-reset-txcheck`. Every fix gets a regression test
that fails without the fix. Review only: the feature branch was not edited. Live L2 is
Python `modem/open_hf_l2` and Rust `ohf-l2`. `random` did not resolve from the review host.
Checks below ran on `cursor`, which is not `ghostwheel`.

**Verified correct:**
- Session frames (`DATA`, `DATA_BURST`, `SACK`, `CONNECT`, `CONN_ACK`, `DISCONNECT`,
  `STREAM_RESUME`, `QSY_REQ`, `QSY_ACK`) stamp `session_local_addr()` into the L1
  `BurstHeader`. `ID_FRAME`, `BEACON`, `DGRAM`, and `CONN_BUSY` keep primary `local_addr`.
  The committed tests decode a patched gateway DATA burst as `HB9AK-1` and an ID burst as
  `HB9AK-13`.
- An unpatched `CONN_ACK` with L2 src `HB9AK-1` and L1 `HB9AK-13` is learned as
  `peer_l1_callsign`. A later corrupted DATA burst with that L1 callsign queues a HARQ
  NACK to `HB9AK-1` (`ack_seq=53746`, `next_rv=1`) and, in Rust, skips third-party NAV.
  Session reset clears both HARQ keys and `peer_l1_callsign`. Salvage of a partial
  `DATA_BURST` learns the same L1 callsign.
- `acm.reset_to` runs on session reset after `set_extended_narrow(false)`. Wide sessions
  restore the configured initial gear, or `G2` when that gear is not on the wide ladder.
  Narrow-only sessions restore `N1` when the configured gear is wide or Phase B (`N4`,
  `N2H`). Rust `reset_to` also clears `consecutive_lower_recs`.
- `TxQualityMonitor` counts a report as strong only when SNR is present, finite, `>= 20 dB`,
  and `snr + evm >= 3.5`. Ten such reports with best EVM worse than `-20 dB` set
  `poor_suspected`. The `#124` weak-path case (`+5.5 dB` SNR, `-0.5 dB` EVM, 25 reports)
  stays `not_confirmed` with `strong_reports = 0`. A clean `+20.5 dB` / `-18.5 dB` path
  also stays neutral. A later report better than `-20 dB` clears the warning.
- Setup Step 4 no longer prints Rust `Debug` (`no_reports`, `Some(...)`). The HUD pill
  uses `poor_suspected`, with a hint fallback containing `distorting` for older daemons.
  `TxCheckStatus` adds `#[serde(default)]` `strong_reports` and `poor_suspected`.
- Local checks: `modem/tests/test_tx_check.py` all passed, including the new MYCALL /
  HARQ / ACM and weak-SNR cases. Rust `tx_quality::tests` 3/3,
  `engine::tests::mycall_l1_header_uses_session_alias_and_learns_peer_l1_callsign_for_harq_nack`,
  `engine::tests::session_reset_clears_stale_acm_gear_and_ewma`, and
  `golden_l2_parity` 4/4 passed (`cargo test -p ohf-l2 --release --locked`).
- CI on `b151a26` at notes time: Python L2, Linux Native Rust, ARM64 Rust, Linux ARM64
  smoke, Linux x86_64 smoke, and Arch smoke succeeded. Windows x64 was still running.
  macOS ARM64 was still queued.

**High:**

1. **After `peer_l1_callsign` is learned, a failed primary-callsign ID burst is treated as
   the session peer and NACKed.** The sender still stamps primary `local_addr` on
   `ID_FRAME` (`native/crates/ohf-l2/src/engine.rs` lines 6508–6511;
   `modem/open_hf_l2/link_engine.py` lines 2799–2800). The `#124` gateway is unpatched, so
   every burst, including session DATA, carries L1 `HB9AK-13`. The client learns that
   callsign from `CONN_ACK`. `HDR_ONLY` then matches `is_peer_l1_call` and queues a SACK
   NACK (`engine.rs` lines 8981–8990; `link_engine.py` lines 5014–5030). Header-only
   beacons return earlier (`engine.rs` lines 8717–8718) and are not affected. A payload
   CRC failure on the gateway's periodic ID is affected.
   Confirmed on this head: `HB9BRJ` connected to `HB9AK-1`, learned `HB9AK-13` from an
   unpatched `CONN_ACK`, then a corrupted `ID_FRAME` with L1 `HB9AK-13` and seq `4242`
   queued a NACK to `HB9AK-1` (`ok=false`, `next_rv=1`). A failed burst from `W1AW` did
   not NACK. The committed regression injects only a corrupted DATA burst, so this path
   stays green.
   `handle_sack` applies a NACK only when `ack_seq` matches the in-flight seq
   (`engine.rs` lines 11621–11625), so a mismatched ID seq is usually ignored after the
   extra transmission. The harm is unsolicited half-duplex TX on the same weak MYCALL
   links this PR is fixing, and a collision if that ID seq equals the in-flight seq.
   On `HDR_ONLY`, NACK a learned L1 callsign only when that burst can still be a session
   frame. One workable rule: remember the L1 callsign and seq of session frames already
   decoded from this peer, and do not NACK a learned-L1 `HDR_ONLY` whose seq was last
   seen on a non-session frame from that callsign. Also stamp the session alias on
   in-session `ID_FRAME` L1 headers if Part 97 ID can stay on the L2 `ID_FRAME` src, so a
   patched peer's failed ID no longer shares the session L1 callsign. Add a regression
   that fails on current `b151a26`: after learning `HB9AK-13`, a corrupted ID burst with
   that L1 callsign must not queue a SACK.

**Medium:**

2. **A SACK with EVM and no SNR still counts as a strong report.**
   `TxQualityMonitor::record` treats `snr_db = None` as strong
   (`native/crates/ohf-l2/src/tx_quality.rs` lines 64–70;
   `modem/open_hf_l2/tx_quality.py` lines 71–72). Current `send_sack` always writes `snr`
   (`engine.rs` line 7063; `link_engine.py` line 4141), so a current peer is fine. An
   older peer that reports EVM without SNR brings back the `#124` false `CHECK ALC` on a
   weak path. Count a missing SNR as not strong, or require SNR before a report can set
   `poor_suspected`. Add a test that 10 poor-EVM reports with `snr_db=None` leave
   `poor_suspected` false.

3. **Successful-frame NAV still keys off L2 src, not the learned L1 callsign.**
   `HDR_ONLY` uses `is_peer_l1_call` (`engine.rs` lines 8921 and 8983). After a full
   decode, `from_our_peer` is still `peer_addr.format_call() == frame.src`
   (`engine.rs` lines 9111–9114). Session frames from an unpatched MYCALL gateway have
   L2 src equal to the alias, so DATA/SACK are fine. A decoded `DGRAM` or other
   primary-src frame from that same gateway is treated as third-party. Use
   `is_peer_l1_call` on the successful path as well, or document that only session-src
   frames skip NAV.

**Low:**

4. **Learning `peer_l1_callsign` does not check `session_id`.** The addressed-to-us path
   learns whenever state is `CONNECTING`/`CONNECTED`, L2 src is the peer, and L1 differs
   (`engine.rs` lines 9115–9121; `link_engine.py` lines 5103–5113). A delayed frame from
   the same peer with a stale session id can still rewrite the learned L1 callsign.
   Require the same session-id check the salvage path already uses
   (`engine.rs` lines 8798–8802).

5. **Operator docs still disagree on when `CHECK ALC` appears.**
   `docs/08-operator-setup-guide.md` line 103 and the GUI HUD list in
   `docs/16-gui-operator-guide.md` line 187 require `>= +20 dB` SNR and `>= 3.5 dB`
   SNR/EVM divergence. Setup Step 5 in `docs/16-gui-operator-guide.md` line 151 says only
   `>= +20 dB SNR` with consistently poor EVM. `docs/14-part97-spectrum-compliance.md`
   lines 247–248 still say the hint appears after 10 reports worse than `-20 dB`, with no
   SNR gate. Align those three passages with the code.

6. **TUI still shows only `tx_check.state`.** `ohf-tui/src/ui.rs` lines 364–368 print
   `TXCHK: not_confirmed` and never the new Setup wording, `poor_suspected`, or
   `CHECK ALC`. GUI Setup and the HUD were updated. Put the same operator text on the TUI
   status line, or record an explicit TUI opt-out.

**Residual:**
- The `#124` comment on the issue said the distortion hint would be gated at `>= 15 dB`
  SNR. The code and the updated docs use `20 dB`. That is consistent with the AWGN
  argument in `tx_quality.rs`, and it still covers the `+5.5 dB` field reports.
- Narrow Short-SACK carries `session_id` and no L1 callsign (`ohf-phy/src/framing.rs`
  lines 412–422). MYCALL L1 matching does not apply to that compact ACK. The `#124`
  wide-session HARQ miss is the path this PR changes.
- Workspace clippy and full `cargo test --workspace` were not re-run locally. CI Linux
  Native Rust Tests, Clippy, Interop & Resource Budgets succeeded on `b151a26`.
- The three `#124` diagnostics ZIPs were not re-decoded. The HARQ, ACM, and weak-SNR
  cases were checked with the committed regressions and the ID-burst probe above.

## PR #128 (ohf-scorecard auto-split, single-sided TX grading, idle-gap exclusion): review notes (2026-12-23)

Reviewed `feat/ohf-scorecard-auto-sessions-tx-idle` at `661f25b` against `main` (`81e3dcf`).
Do the fixes on `feat/ohf-scorecard-auto-sessions-tx-idle`. Every fix gets a regression test
that fails without the fix. Review only: the feature branch was not edited. Live L2 is
Python `modem/open_hf_l2` and Rust `ohf-l2`. `random` did not resolve from the review host.
Checks below ran on `cursor`, which is not `ghostwheel`.

**Verified correct:**
- `split_session_log` cuts on our `CONNECT`/`DISCONNECT`, keeps duplicate `CONNECT`
  retries within 45 s, ignores an overheard third-party `CONNECT`, keeps a pre-`CONNECT`
  `DGRAM` in its own slice, and records per-slice dial frequency. The committed split
  test covers those cases.
- A silent pause longer than `--max-idle-gap` (default 30 s) is excluded from
  `transfer_time_sec`. QRN, beacons, and third-party frames do not fill that pause.
  A HARQ stall with `HDR_ONLY` failures every 15 s stays fully counted. `--max-idle-gap 0`
  restores the raw span. A single rebased RX burst keeps its PHY duration.
- Single-sided RX grading times the forward bursts from `eval_rx` and labels
  `<PEER> -> <ME>`. A split bidirectional session with both legs `>= 500 B` emits
  `_tx` and `_rx`.
- Zip loading prefers a traffic-bearing `ohf_session_*.jsonl`, skips
  `ohfd_decodes_*.jsonl` and a newer startup-only log, and does not let
  `report.json` `narrow_only` override wide bursts.
- A wide session that fell back to `G0` stays `OHF2800` when graded from synthesized
  SACK SNR. Digital twin keeps `max_idle_gap_sec = 0` so the replay timeline stays
  aligned with the raw SNR trace.
- Local checks: `cargo test -p ohf-bench --release --locked` passed (4 lib tests,
  4 capacity, 6 channel, 2 coaching, 17 QSO-efficiency). The PR text says 27/27;
  that count matches the integration tests other than the two coaching tests.
  `cargo clippy -p ohf-bench --release --locked --all-targets -- -D warnings` was clean.
- CI on `661f25b` at notes time: Linux Native Rust Tests, Clippy, Interop & Resource
  Budgets; Linux ARM64 Rust Tests & Clippy; Linux ARM64 smoke; Linux x86_64 smoke;
  and Arch smoke succeeded. Python L2, Windows x64, and macOS ARM64 were still running.

**High:**

1. **A partial SACK is graded as delivery of the whole burst, and the selective retry is
   counted again.** `synthesize_peer_rx_from_tx_log` treats `sack_partial` and
   `sack_late_rechunk` as full success and copies the matched TX `wire_bytes` into
   `payload_bytes` (`native/crates/ohf-bench/src/scorecard/bundle.rs` lines 1042–1066).
   On a partial SACK the engine ACKs only the bitmap bits, queues the missing subframes,
   and clears `in_flight` (`native/crates/ohf-l2/src/engine.rs` lines 11686–11733). The
   retry is a new frame with a new seq (`engine.rs` lines 1744 and 1872). The sender log
   has no ACK bitmap, so the grader cannot see which bytes actually landed.
   Confirmed on this head: a 1600 B `DATA_BURST` with `sack_partial`, then a 400 B retry
   on the next seq with `sack_ack`, synthesized 2000 payload bytes and graded
   `bytes_delivered = 1952`. A full ACK of the same 1600 B burst grades 1576 B. The
   committed test `sack_synthesis_handles_partial_late_rechunk_repeated_seq_rv3_and_wide_g0_scale`
   locks the over-count in: it asserts the partial burst is 907 B and the following
   400 B retry is also delivered (`tests/qso_efficiency_tests.rs` lines 633–637).
   Do not count a `sack_partial` burst as fully delivered. Count only bytes the later
   retry ACK confirms, or log the acked subframe bytes on `acm_step` and grade those.
   Treat `sack_late_rechunk` the same way unless that late SACK is known to cover the
   whole rechunked payload. Add a regression where a partial SACK plus a new-seq retry
   delivers the original burst size, not the sum of both TX records.

**Medium:**

2. **The 250 B filter drops a real short QSO whenever the same daemon log also holds a
   larger transfer.** After grading, `grade_on_air_sessions` keeps a report only when
   `bytes_delivered >= 250` if any report is that large
   (`bundle.rs` lines 1399–1404). The PR describes this as dropping tiny
   connect/disconnect handshakes. The committed multi-session fixture's first QSO
   includes a 100 B `DATA` frame and is dropped for that reason
   (`qso_efficiency_tests.rs` lines 474 and 509). Confirmed: a 180 B payload QSO
   followed by a 1600 B QSO produced two slices and one graded row, the 1576 B
   transfer. Filter handshake-only slices that have no data-bearing frame, and keep
   any QSO that actually delivered application data.

3. **`DISCONNECT` never clears `in_session`, so a later connectionless `DGRAM` is
   dropped.** The disconnect arm sets the slice end to disconnect+15 s and leaves
   `in_session` true (`bundle.rs` lines 806–814). A `DGRAM` after that window does
   not open a new slice, because a new slice starts only when `in_session` is false
   (`bundle.rs` lines 798–803). Confirmed: a 900 B session `DATA_BURST`, disconnect,
   then a 320 B `DGRAM` 30 s later produced one slice whose RX list was only
   `DATA_BURST`. Clear `in_session` when the disconnect window closes, and start a
   new slice on later connectionless traffic. Add that `DGRAM` case to the split test.

4. **Paired `--log-b` grading does not split a multi-QSO daemon log.**
   `grade_on_air_sessions` returns one report whenever `log_b` is present
   (`bundle.rs` lines 1296–1299). Confirmed: two RX QSOs of 180 B and 1600 B, graded
   with the matching sender log, produced one row, `bytes_delivered = 1732`,
   `transfer_time_sec = 14.2`. Split both logs on the same session boundaries, or
   refuse a paired multi-QSO log and tell the operator to split it.

5. **`--no-split` on a bidirectional QSO grades only one direction.** The split path
   emits both legs when each side is at least 500 B (`bundle.rs` lines 1335–1359).
   The unsplit path uses `grade_single_leg_or_auto_tx`, which synthesizes TX only
   when `tx_bytes > rx_bytes` (`bundle.rs` lines 1440–1453). Confirmed: a session
   with a 1600 B TX burst and a 1600 B RX burst emitted `_tx` and `_rx` with split
   on, and with `split_sessions = false` emitted one RX row
   (`W7AW -> NT7S`, 1576 B). Use the same bidirectional rule when split is off.

6. **Single-sided TX grading needs native `acm_step` records, which Python session
   logs do not write.** Synthesis returns `None` unless `acm_step` carries peer SNR
   (`bundle.rs` lines 973–985). Native `ohf-modemd` documents that `acm_step` is
   implemented only in the Rust daemon (`native/crates/ohf-modemd/src/main.rs`
   lines 939–941). A Python sender log with a decoded SACK and no `acm_step` was
   refused with the old "sending station's log" error. Either emit the same
   `acm_step` SACK fields from Python, or document that sender-only grading works
   only for native `ohf-modemd` logs.

7. **Operator docs still say one-ended grading refuses the sender log.**
   `docs/18-channel-benchmark-and-scorecard-guide.md` lines 153–154 still require
   the receiving station's bundle and say the sender log is refused. The CLI table
   on line 291 does not list `--no-split` or `--max-idle-gap`, and it does not say
   `--json-out` is now an array. `grade_on_air_qso` still carries the old
   receiving-log comment (`bundle.rs` lines 1212–1218). Update the guide and that
   comment to match the new CLI.

**Low:**

8. **`score --json-out` now always writes a JSON array.** `main` wrote one report
   object. This head writes `Vec<OnAirGradeReport>`
   (`native/crates/ohf-bench/src/bin/ohf-scorecard.rs` lines 331–334). Scripts that
   read a single object will break. Keep a single object when there is one report,
   or document the array as a breaking change.

9. **Mixed chat-plus-file isolation runs only on the receiver stream.**
   `extract_mixed_qso_bulk_file_rx` looks at RX `stream_id` 1 and 2
   (`bundle.rs` lines 1222–1259). TX log records do not carry `stream_id`
   (`engine.rs` lines 6591–6607; `ParsedTxEvent` in `bundle.rs` lines 77–87).
   Confirmed: a sender-only log with two chat SACKs and two 1600 B file SACKs
   produced one TX row and no `_file` row. Log `stream_id` on TX, or isolate the
   file from the synthesized RX view.

10. **Synthesized TX grades invent the channel metrics the capacity rungs use.**
    Each synthesized RX event sets `delay_spread_ms = 0`, `coherence = 0.99`,
    `doppler_hz = 0.5`, and an empty `h_profile_db`
    (`bundle.rs` lines 1068–1072). Confirmed on a full-ACK 1600 B TX grade:
    mean delay 0.00 ms and mean Doppler 0.50 Hz. Shannon and PPV then run as if
    the path were flat. Mark those rungs as unavailable for SACK-synthesized
    grades, or copy the peer's reported channel fields if the SACK path can
    supply them.

11. **`ohf-scorecard twin` still grades the unsplit log and cannot fit a
    sender-only log.** Twin calls `grade_on_air_qso_with_options` with
    `split_sessions: false` and the original `log_b` (`twin.rs` lines 33–44;
    `ohf-scorecard.rs` line 373). Confirmed: a two-QSO receiver log fit as one
    transfer, 2452 B in 604.6 s, including the idle gap between QSOs. A sender
    log without a peer RX view still fails, which the existing sender-only test
    asserts. Split before the twin fit, and use the same SACK synthesis `score`
    uses when only the sender log is present.

**Residual:**
- The `#124` field-trial ZIPs named in the PR (`095456Z.zip`, `151254Z.zip`) were
  not re-graded on this host.
- Workspace clippy and `cargo test --workspace` were not re-run locally. CI Linux
  Native Rust Tests, Clippy, Interop & Resource Budgets succeeded on `661f25b`.
- Idle-gap exclusion still depends on activity timestamps. A protocol stall longer
  than 30 s with no logged TX, RX, SACK, `HDR_ONLY`, or CW ID would be excused.
  The committed stall test uses 15 s `HDR_ONLY` spacing, which stays inside the
  default gap.

## PR #152 (v0.7 Wave 1 multi-RV HARQ Turbo Soft-IC and erasure-aware QRN/CW LLRs): review notes (2026-12-26)

Reviewed `feat/v0.7-phy-harq-turbo-erasure` at `e7314ca` against `main` (`4fd0a2e`).
Do the fixes on `feat/v0.7-phy-harq-turbo-erasure`. Every fix gets a regression test
that fails without the fix. Review only: the feature branch was not edited. The change
is receiver-side `ohf-phy` only (5 files, +1552/−102). Live L2 is Python
`modem/open_hf_l2` and Rust `ohf-l2`. `random` did not resolve from the review host.
Checks below ran on `cursor`, which is not `ghostwheel`.

**Verified correct:**
- Pass 0 still decodes the stored linear MMSE LLRs and returns immediately when CRC-32
  passes. Multi-RV turbo runs only after Pass 0 fails and `rv_count >= 2`. The stored
  HARQ buffers keep the Pass-0 LLRs; turbo output is used for that decode attempt.
- Observation storage stays bounded at 4. Eviction prefers the lowest-SNR observation
  in the same RV slot and keeps that observation's Pass-0 LLRs in `evicted_llrs`.
  The committed test covers the bound and RV1 arriving without RV0.
- The all-converged LDPC / bad CRC-32 guard skips the ±20 hard lock, so a fully
  converged wrong decode is not frozen.
- QRN blanking emits no erasure mask on a clean capture. Short interpolated spikes get
  a small severity, and zero-blanked crashes get `1.0`. Symbol projection accounts for
  mask offset, SRO anchor, and rate ratio, and returns zeros for NaN or a non-positive
  rate. Header and payload both project the mask onto the symbol grid.
- Continuous unkeyed carriers still take the coherent phasor path and emit no CW
  `excess_isr`. The committed long-burst off-bin test covers 420.37, −317.83, and
  608.19 Hz.
- TV-MMSE scales both `H` and `y` by `sqrt(w)`. DD-CIR skips a mid-block whose erased
  fraction is high and inflates observation noise by `1/w`.
- Independent replay of the PR's targeted cases, same seeds as the committed tests:
  G5 32-APSK QRN crashes at 18 dB decode on this branch and fail on `main`; the
  with/without codeword counts are 10/10 vs 2/10. The 20 WPM keyed-CW case is the same
  10/10 vs 2/10, and `main` fails the modem decode. Joint multi-RV turbo rescues 3/16
  G4 RV0+RV1 seeds where 1-pass linear HARQ rescues 0/16, and `main` with
  `turbo_passes = 3` also rescues 0/16. A clean G4 burst at 20 dB still decodes, with
  blanked fraction 0 and EVM −19.78 dB on both trees.
- `ohf-scorecard sim --suite extended` is 27/27 PASS on this branch. The three claimed
  deltas match `main` on this host: `lbt_qrm_busy_hold` 1789 → 2051 bps, `n_GL2`
  60.8% → 70.5%, transfer 35.78 → 31.20 s, forward bursts 6 → 5;
  `periodic_qsb_20s` `n_GL2` 50.8% → 53.1%, `n_ShRX` 12.34% → 12.54%, `mean_evm_db`
  −5.64 → −7.57; `summer_40m_qrn_18db` `mean_evm_db` −17.17 → −17.53.
- Local checks: `cargo test -p ohf-phy --release --locked` passed (57 lib, 9 golden,
  1 C parity, 1 spec). `cargo clippy -p ohf-phy --all-targets --locked -- -D warnings`
  was clean. `cargo test --workspace --release --locked` passed: 730 passed, 0 failed,
  1 ignored. `cargo clippy --workspace --all-targets --locked -- -D warnings` exited 0.
  The PR text says 740 passed; that count was not reproduced on this host.
- CI on `e7314ca` at notes time: Linux Native Rust Tests, Clippy, Interop & Resource
  Budgets succeeded. Linux ARM64 tests, Linux x86_64 packages, Linux ARM64 packages,
  Arch packages, and Python L2/TNC/KISS/compliance also succeeded. Windows x64 and
  macOS ARM64 smoke tests were still in progress.

**Medium:**
- Wide static FFT-FDE does not down-weight the erased observation. `use_tv` is false
  when `n_data > 48` and coherence is above 0.992. On that path the blanked or
  CW-hit symbol still enters the block FFT at full weight, and the code only divides
  that data symbol's post-EQ variance by `w_i` (`equalizer.rs` lines 1410–1416,
  1552–1558, and 1876–1906). A blanked UW symbol is not weighted at all, because the
  weight is read only for data indices `n_uw + k * n_block + i`. Neighboring data
  symbols that absorb the FFT leakage keep full LLR confidence. TV-MMSE does scale
  the observation. The committed G5 QRN modem decode happened at coherence 0.993, so
  it used this FFT path and still passed; a lighter UW-crash probe also decoded on
  both `main` and this branch. The hole is the missing observation weight, not a
  failed rescue on those two probes. Fix: apply the same `sqrt(w)` observation weight
  to the FFT-FDE input symbols, including UW symbols, or switch the block to TV-MMSE
  when any symbol in the block is erased. Add a regression where a zero-blanked UW
  symbol leaves neighboring data LLRs over-confident without the fix.
- Multi-RV turbo hard-locks a converged codeword even when CRC-32 has already failed.
  `all_conv_bad_crc` skips the lock only when every codeword converged
  (`harq.rs` lines 417–461). If some codewords converged and CRC-32 failed, those
  codewords are fed back as ±20 and later turbo passes cannot revise them. A false
  LDPC convergence on one codeword then stays locked. Fix: keep extrinsic LLRs for
  every codeword until CRC-32 passes, and add a regression where one falsely
  converged codeword must remain revisable.

**Low:**
- The QRN and keyed-CW tests are named and messaged as 16-APSK
  (`modem.rs` lines 2458, 2532, 2574, and 2642), but both encode `GearId::G5`, which
  is 32-APSK R3/4. The PR text correctly says 32-APSK. Rename the tests and the
  assert strings.
- `fading_tv_mmse_dd_cir_and_joint2_harq_turbo_handle_erased_crashes_cleanly` accepts
  an RV0-only decode (`modem.rs` lines 2794–2808). It does not require the joint2
  RV0+RV1+RV2 path named in the test. Force RV0 and RV1 to fail, or assert
  `harq_combined` and `harq_rv_count`.
- On the 20 WPM keyed-CW probe, deep key-up interiors were not all exact `0.0`
  (about 15% of interior symbols above `1e-3`, max `excess_isr` 0.036). Key-down
  interiors stayed marked (mean 0.021), which matches the residual model in the PR.
  The unit test only checks 256-symbol keying. Extend that test to 20 WPM and assert
  a bound on deep key-up `excess_isr`.
- `periodic_qsb_20s` still PASSes, and the claimed `n_GL2` and EVM gains reproduced,
  but goodput fell from 1023.5 to 978.2 bps and transfer time rose from 78.16 s to
  81.78 s versus `main`. Record that trade, or keep the previous goodput if the
  extra turbo work is what lengthened the transfer.

**Residual:**
- The Python decoder does not include this receiver DSP. Wire format is unchanged, so
  a Python receiver still decodes the same bursts and does not get the QRN, keyed-CW,
  or multi-RV turbo gains.
- Windows x64 and macOS ARM64 CI had not finished when these notes were written.
- The PR's 740 workspace-test count was not reproduced here; this host counted 730
  passed and 1 ignored, with 0 failures.

## PR #152 recheck (`feat/v0.7-phy-harq-turbo-erasure` @ `cf047c9`)

Rechecked the follow-up commit `cf047c9` (`fix(phy): address PR #152 review`) against
the `e7314ca` notes above. The feature branch was not edited.

**Addressed:**
- Wide erased bursts with a UW CIR now switch to heteroscedastic TV-MMSE when any
  symbol weight is below 0.85 (`equalizer.rs` `should_use_tv_mmse`). The PRE25
  FFT-FDE fallback, used only when `tap_pdp` is empty, spreads a blanked UW erasure
  onto the adjacent boundary data LLRs. The new test
  `zero_blanked_uw_symbol_does_not_leave_boundary_data_llrs_overconfident` passed.
- Multi-RV turbo no longer hard-locks a converged codeword while CRC-32 has failed.
  Feedback stays on damped extrinsic LLRs. The new test
  `multi_rv_turbo_revises_falsely_converged_codeword_when_crc_fails` passed, and the
  independent G4 replay still rescues 3/16 seeds versus 0/16 for 1-pass linear HARQ.
- The QRN and keyed-CW tests are renamed to 32-APSK. The fading test now requires
  RV0 and RV0+RV1 to fail and asserts `harq_rv_count == 3`. Both passed.
- The 20 WPM key-up gate was raised from `2.5 * p_bg` to `4.5 * p_bg`. On the same
  modem probe, deep key-up interior `excess_isr` is now exact 0.0. The committed
  20 WPM bound passed. QRN and keyed-CW modem decodes still succeed, with 10/10
  versus 2/10 codewords.
- Extended scorecard remains 27/27 PASS. `lbt_qrm_busy_hold` is still 2051 bps.
  `summer_40m_qrn_18db` `mean_evm_db` is −17.87. `periodic_qsb_20s` goodput is
  1022 bps and transfer time is 78.27 s, so the `e7314ca` goodput drop no longer
  reproduces. `n_GL2` is 55.4% and `mean_evm_db` is −7.29.
- `cargo clippy -p ohf-phy --all-targets --locked -- -D warnings` was clean.
  Clean G4 at 20 dB still decodes with EVM −19.78 dB.

**Still open:**
- The fading-test assert text says RV0 should fail at 5 dB, but the channel is
  built at 6.5 dB (`modem.rs` lines 2774–2776 and 2793–2794). The test itself
  passed.
- Linux ARM64 smoke test on `cf047c9` failed in
  `ohfd_repeat_infinite_cycle_survives_transient_errors_and_wraps_past_first_cycle`
  (`ohf-app` `sent_count` 4 versus 5). That commit does not touch `ohf-app`. The
  same ARM64 smoke test passed on `e7314ca`, Linux Native Rust Tests passed on
  `cf047c9`, and five local release reruns of the failing test passed. Treat it as
  an unrelated flake unless a rerun fails again.
- Windows x64, macOS ARM64, Linux x86_64, Arch, Linux ARM64 NEON tests, and
  Python tests succeeded on `cf047c9`. The remaining red check is the Linux
  ARM64 smoke-test flake above.

## PR #156 (v0.7 Wave 1 L1/L2 wire freeze: G1H, Short-SACK hysteresis, DGRAM retry): review notes (2026-12-27)

Reviewed `feat/v0.7-wire-freeze-g1h-sack-dgram` at `1338f63` against `main` (`58734cd`).
Do the fixes on `feat/v0.7-wire-freeze-g1h-sack-dgram`. Every fix gets a regression test
that fails without the fix. Review only: the feature branch was not edited. The change
is 47 files, +2005/−184. Live L2 is Python `modem/open_hf_l2` and Rust `ohf-l2`.
`random` did not resolve from the review host. Checks below ran on `cursor`, which is
not `ghostwheel`.

**Verified correct:**
- L1 `G1H` is `(narrow_mode=0, wire_idx=8)`, internal `GearId::G1H = 16`, FFI
  `OHF_GEAR_G1H = 16`. `from_wire` rejects idx > 15 and mode mismatches. The modem
  still rejects `spec.narrow_mode != narrow`, so a legacy receiver fails the header
  rather than decoding `G1H` as `N1`. Compact SACK `G1H` is
  `(FLAG_NARROW=0, FLAG_NARROW_V2=1, rec_g_i=0)`.
- Handshake sets `peer_wide_g1h` from `FLAG_WIDE_G1H` or CBOR `wide_g1h`. Session
  reset clears it. `allow_wide_g1h` requires a bound non-zero session, wide mode,
  and `peer_wide_g1h`. Stateless DGRAM SACKs downgrade `G1H` to `G1`. Short-SACK
  maps `G1H` to `G1`. `ml_acm` stays on the 9-rung legacy wide ladder.
- Narrow Short-SACK hysteresis drops to Robust BPSK below 6.5 dB and, once Robust
  or after a Legacy G0 SACK, requires ≥ 8.5 dB to return to Fast QPSK. Rust and
  Python both implement the post-G0 hold.
- Opt-in DGRAM retry clones bit-identical L2 bytes and sends L1 `rv=3`. The
  committed test decoded both bursts and matched payloads. `is_retry` re-arms only
  an existing `pending_ack_dgrams` entry. ABORT, TX_CLEAR, and DGRAM_CANCEL clear
  the timers. Duplicate `(src, seq)` suppresses a second delivery and re-SACKs
  with `force_robust`. TX Hold returns from the tick before the retry timer, so a
  3 s hold did not burn `retries_left`.
- `g1h_bridges_g1_to_g2_gap_in_virtual_time_qso` reproduced the claimed point:
  +9.5 dB PEP, +3.3 dB average RX SNR, 736 bps, 70.1% Genie-L2,
  `gears={"G1": 1, "G1H": 3, "G2": 1}`.
- Extended scorecard is 27/27 PASS on classic and ml for both `main` and this
  branch. Classic actual mean is 2464.4 bps on `main` and 2464.3 bps here.
  `awgn_weak_5db` stays 354 bps and `sub_zero_g0_fallback` stays 126 bps.
  `weak_500hz_pota_qrp` moved 117 → 116 bps. Genie-L2 ceilings rose on a few
  scenarios (`awgn_weak_5db` 573 → 719) because the scorer now knows `G1H`;
  actual goodput on those rows did not change.
- Local checks: `python3 spec/verify_cleanroom.py` passed (17 gears, 18 L2
  frames). `cargo test --workspace --release --locked` passed: 736 passed,
  0 failed, 1 ignored, including the new v0.7 wire-freeze test.
  `cargo clippy --workspace --all-targets --locked -- -D warnings` exited 0.
  Python suites `test_skywave_acm_fixes.py`, `test_m3_review_hardening.py`,
  `test_header_consistency.py`, `test_wave4_l2_v2.py`, `test_phase3.py`,
  `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`,
  `test_m2_review_hardening.py`, `test_v062_efficiency_parity.py`, and
  `test_wide_throughput_v062.py` all passed.
- CI on `1338f63` at notes time: Linux Native Rust Tests, Clippy, Interop &
  Resource Budgets; Linux ARM64 NEON tests; Python tests; Linux x86_64, Linux
  ARM64, Arch, and Windows x64 packages succeeded. macOS ARM64 was cancelled.
  The macOS log was not available.

**High:**
- The new OHF-003 text says the DGRAM dedup window is 300 s, but both stacks
  still default `dgram_dedup_ttl_sec` to 120 s (`engine.rs` line 377,
  `link_engine.py` lines 488 and 544; spec `OHF-003-l2-link-protocol.md` line
  178). The API allows `retry_timeout_sec` up to 60 s and `max_retries` up to 3,
  so four attempts can span about 240 s. Default 6 s / 10 s timeouts stay inside
  120 s. A Python probe with TTL 1.0 s delivered the same `(src, seq)` twice
  after the window expired. Fix: set the default TTL to 300 s on both stacks, or
  change the spec to 120 s and cap the retry span so the last attempt still
  lands inside the window. Add a conformance check that the spec number and the
  default match.

**Medium:**
- QSY and a wide/narrow switch do not clear an armed DGRAM retry timer.
  `set_dial_freq_hz` (`engine.rs` lines 5228–5250) only re-services the TX
  queue. The timer path cancels a retry only when the dial moved by more than
  500 Hz (`engine.rs` lines 8788–8798; `link_engine.py` lines 4063–4073), while
  queued TX is dropped at ≥ 100 Hz (`engine.rs` lines 14093–14101;
  `link_engine.py` lines 2296–2301). After a 200 Hz or 600 Hz QSY, Python left
  `pending_ack_dgrams` armed, put no second burst on air, then cleared the
  entry with no `on_dgram_ack`. A 600 Hz QSY traced
  `[DGRAM] Canceled retry seq=44 (dial or mode changed)`. The PR text says QSY
  and mode change clean the retry timers. Fix: clear pending retry state at QSY
  and mode change, use the same 100 Hz stale threshold as the TX queue, and emit
  `on_dgram_ack(ok=false)`. Add a regression for a 200 Hz QSY during an armed
  retry.
- `send_datagram` / `send_datagram_with_retry` transmit whatever `gear_id` the
  caller passes (`engine.rs` lines 4547–4548; `link_engine.py` line 1655). An
  idle Python send with `gear_id="G1H"` keyed a wide G1H burst while
  `peer_wide_g1h` was false. A default idle send still used G1. OHF-001 line 53
  says `G1H` is only transmitted in a connected wide session after
  `FLAG_WIDE_G1H`. Legacy receivers reject the header, so this fails closed, but
  the wire-freeze rule is not enforced on the DGRAM path. Fix: refuse or
  downgrade `G1H` unless the current session negotiated it, and reject an
  explicit `G1H` DGRAM to a peer whose capability is unknown.
- Compact SACK decode treats reserved wide+`FLAG_NARROW_V2` codes `1..=7` as
  `G1`..`G7` (`frames.rs` lines 625–629; `frames.py` lines 425–430). OHF-003
  line 125 marks those codes reserved. Fix: decode them as unknown and ignore
  `rec_gear` for ACM.
- Duplicate wide `FLAG_ACK_REQ` DGRAM step-down is indirect. `force_robust`
  clears `fast_ok`, then the reply gear becomes `control_gear`
  (`engine.rs` lines 7763–7771 and 7894–7924). The committed test expects G1
  because the default `control_gear` is G1. A Python probe with
  `control_gear="G2"` sent the first SACK on G2 and the duplicate re-SACK on
  G2 again. The PR text says the duplicate steps wide G2 down to G1. Fix: on a
  wide connectionless duplicate, step the re-SACK down explicitly, independent
  of `control_gear`.

**Low:**
- The 16-entry `pending_ack_dgrams` cap evicts the oldest armed retry with no
  `on_dgram_ack` (`engine.rs` lines 8993–9002; `link_engine.py` lines
  4200–4206). Emit a failure event for the evicted seq.
- After TTL retain, the 256-entry dedup map still evicts the oldest live key
  (`engine.rs` lines 10458–10473). A retry of that evicted `(src, seq)` is
  delivered again inside the window. Evict only expired keys, or document the
  re-delivery.
- A `session_id == 0` SACK whose `ack_seq` matches `recent_ack_req_dgrams`
  completes the DGRAM ACK without checking that `frame.src` is the datagram
  destination (`engine.rs` lines 13348–13365; `link_engine.py` lines
  5497–5512). A Python probe injected a SACK from `K1ABC` for a datagram sent
  to `W1AW`; the sender reported `ok=true` from `K1ABC` and dropped the retry
  state. `main` already matched DGRAM SACKs by seq alone. This PR also cancels
  the new retry timer on that match. Require `frame.src` to equal the pending
  datagram destination.
- Chase retry always uses L1 `rv=3` even when the first burst used `rv` 1 or 2
  (`engine.rs` lines 4573 and 8820). Clamp the first RV to 0 when retries are
  enabled, or document that auto-retry is RV0-only.
- `spec/verify_cleanroom.py` lines 992–1002 builds Short-SACK `rec_gear` as
  `gear_index & 0x0F`. `G1H` catalog index is 16, so that mask is 0 (`G0`).
  Rust and Python packers map `G1H` to nibble 1 (`framing.rs` lines 436–439).
  Current golden Short-SACK cases use only `N2H` and `N0`, so CI misses this.
  Use the same `G1H` → 1 rule before adding a `G1H` Short-SACK vector.
- `GearId::from_wire` has no unit test in `ohf-proto` (`constants.rs` lines
  257–269; the crate tests only band edges). Coverage is the PHY modem test.
  Add a table test for the OHF-001 wire pairs.
- The Short-SACK `G1H` test asserts the unpacked gear is `G1`
  (`modem.rs` lines 2884–2898) and does not assert that the packed nibble is 1.
- `docs/15-daemon-ipc-and-telemetry.md` lines 160 and 176 still describe
  `gear_idx` as `0..=10`. This PR adds FFI/catalog index 16 for `G1H`. Update
  the telemetry table.

**Residual:**
- A matching-session `G1H` DATA burst or a SACK `rec_gear=G1H` sets
  `peer_wide_g1h` without a handshake flag (`engine.rs` lines 13141–13149,
  13641–13643, and 13790–13792). The committed test requires that promotion
  after a legacy `CONN_ACK`. This matches the existing Narrow-V2 recovery path:
  a peer that transmitted `G1H` can receive `G1H`. Keep it only if that recovery
  is intended; otherwise require the handshake flag before any `G1H` TX.
- `ml_acm` never recommends `G1H`. The PR documents that until Wave 1 PR 3.
  `ohf-ml-datagen` now builds the wide bank from the 10-rung `GEAR_LADDER`.
- macOS ARM64 CI was cancelled on `1338f63`; the other package and test jobs
  succeeded.

## PR #156 recheck (`feat/v0.7-wire-freeze-g1h-sack-dgram` @ `bb25608`)

Rechecked follow-up commits `c269a59` (`Address Grok PR #156 review findings`)
and `bb25608` (`Match base callsign on connectionless DGRAM SACK for MYCALL
SSID aliases`) against the `1338f63` notes above. The feature branch was not
edited. `c269a59` is the review-fix commit. `bb25608` only changes the
connectionless DGRAM SACK source match after Python CI on `c269a59` failed
`test_tnc_mycall_alias_pending_and_ping_pong`: an exact `CallsignAddress`
match rejected a SACK from base call `K5CG` for a DGRAM sent to `K5CG-10`.

**Addressed:**
- Default `dgram_dedup_ttl_sec` is 300 s on both stacks (`engine.rs` line 377;
  `link_engine.py` lines 488 and 544). `spec_conformance.rs`
  `dgram_dedup_ttl_default_matches_ohf_003_spec` checks the default and the
  OHF-003 300 s / 256-entry text. OHF-003 line 178 now documents oldest-first
  eviction and possible re-delivery after more than 256 live keys.
- QSY of ≥ 100 Hz and a wide/narrow switch cancel armed DGRAM retries and emit
  `on_dgram_ack(ok=false)` (`engine.rs` lines 7019–7057 and 8864–8883). A
  Python probe kept `pending_ack_dgrams` after a 50 Hz QSY and cleared seq 14
  with `ok=false` after a 200 Hz QSY. The committed Rust and Python tests cover
  the 200 Hz case and the mode toggle.
- `send_datagram` / `send_datagram_with_retry` refuse `G1H`
  (`engine.rs` lines 4549–4554; `link_engine.py` lines 1656–1658). Explicit
  `gear_id="G1H"` raises. A Python probe with `control_gear="G1H"` also failed
  a default send, which is fail-closed.
- Compact SACK decode omits `rec_gear` for reserved wide+`FLAG_NARROW_V2`
  codes `1..=7` (`frames.rs` lines 625–629; `frames.py` lines 426–428). Both
  stacks have a loop test for those codes.
- A duplicate wide `FLAG_ACK_REQ` DGRAM re-SACK steps to G1 even when
  `control_gear` is G2. The committed tests assert G2 on the first SACK and G1
  on the duplicate.
- The 16-entry `pending_ack_dgrams` cap emits `on_dgram_ack(ok=false)` for the
  evicted seq (`engine.rs` lines 9132 and 21985–22012). The Rust test arms 17
  retries and asserts seq 300 is gone with one failure event.
- Connectionless DGRAM SACKs now require the source base callsign to match the
  pending destination, unless the destination is broadcast (`engine.rs` lines
  13453–13459; `link_engine.py` lines 5576–5582). A Python probe left seq 10
  armed after a `K1ABC` SACK for a DGRAM to `W1AW`, then completed it on a
  `W1AW` SACK. `K5CG` completed a DGRAM to `K5CG-10`.
- Auto-retry clamps the first burst to RV0 (`engine.rs` line 4587;
  `link_engine.py` line 1681). The Rust test decodes Attempt 1 and asserts
  `rv == 0` after the caller passed `rv=1`.
- Clean-room Short-SACK packing maps `G1H` to nibble 1
  (`verify_cleanroom.py` line 999). `GearId::from_wire` has the OHF-001 table
  test `gear_id_from_wire_matches_ohf_001_table`. The Short-SACK `G1H` test
  asserts packed nibble 1 (`modem.rs` lines 2898–2902). `docs/15` lines 160
  and 176 now say `gear_idx` is `0..=16`.
- Local checks on `bb25608`: `python3 spec/verify_cleanroom.py` passed.
  `cargo test --workspace --release --locked` passed: 740 passed, 0 failed,
  1 ignored. `cargo clippy --workspace --all-targets --locked -- -D warnings`
  exited 0. The unused `chrono` note on `ohf-igate` is a cargo
  unused-dependency warning, not a rustc deny. Python suites
  `test_skywave_acm_fixes.py`, `test_gui_telemetry_and_cat.py`,
  `test_m3_review_hardening.py`, `test_header_consistency.py`,
  `test_wave4_l2_v2.py`, `test_phase3.py`, `test_wave1_safety_compliance.py`,
  `test_wave2_l2_reliability.py`, `test_m2_review_hardening.py`,
  `test_v062_efficiency_parity.py`, and `test_wide_throughput_v062.py` all
  passed, including the TNC MYCALL alias PING/PONG case.

**Still open:**
- The SACK source check matches base callsign only, so a SACK from `K5CG-11`
  completed a Python DGRAM sent to `K5CG-10`. `_is_addressed_to_us` still
  requires exact callsign and SSID (`engine.rs` lines 1147–1154;
  `link_engine.py` lines 712–715). The looser match is what restores the
  MYCALL alias PING/PONG path, because the alias station SACKs as `K5CG`.
  A third-party different base call is still rejected. Tighten to the local
  alias set only if a same-base third SSID must not complete the ACK.
- `test_skywave_acm_fixes.py` line 937 comments that the block covers 16-entry
  eviction, but the Python body never arms 17 retries or asserts the failure
  event. The Rust regression does. Add the Python assertion.
- The Python alias regression pops the TX queue and matches against
  `recent_ack_req_dgrams` without asserting `pending_ack_dgrams`
  (`test_skywave_acm_fixes.py` lines 1022–1026). The Rust alias case does
  clear pending seq 203.
- Linux ARM64 smoke test on `bb25608` first failed in
  `ohfd_repeat_infinite_cycle_survives_transient_errors_and_wraps_past_first_cycle`
  (`ohf-app` `sent_count` 4 versus 5 at `lib.rs` line 3074). These wire-freeze
  commits do not touch `ohf-app`. The same test failed on PR #152 ARM64 smoke,
  and eight local release reruns of the failing test passed. The ARM64 smoke
  rerun on `bb25608` then succeeded.
- CI on `bb25608` is now green. Linux Native Rust Tests, Clippy, Interop &
  Resource Budgets; Linux ARM64 NEON tests; Python tests; Linux x86_64, Arch,
  Windows x64, and the macOS ARM64 rerun all succeeded. The first macOS ARM64
  job was cancelled.

## PR #159 (OHFD band hopping and pre-QSY flush): review notes (2026-12-27)

Reviewed `feat/ohfd-band-hopping` at `01560e7` against `main` (`75d562f`).
Do the fixes on `feat/ohfd-band-hopping`. Every fix gets a regression test
that fails without the fix. Review only: the feature branch was not edited.
The change is 1 commit, 12 files, +3031/−85. Checks below ran on this review
host with cargo/rustc 1.100.1.

**Verified correct:**
- Default hop mode is Coordinated UTC, default dwell 180 s, default settle 3 s,
  and global `tx_enabled` defaults to false. Per-band TX defaults on 40m/20m
  stay gated by that global flag (`ohfd_hop.rs` lines 186–187, 253–266, 411).
- Start refuses offline modem, disabled OHFD RX, missing live CAT, non-IDLE
  link, active TX, empty RX band set, and TX hop with `N0CALL`, unattended, or
  TX Hold (`state.rs` lines 5859–5954). The controller test covers the CAT gate,
  first `SET_FREQ`, manual `set_freq_hz`, VFO spin, single-shot refusal,
  bandplan reload, and link activation (`lib.rs` lines 3161–3288).
- Hopper QSY goes through `select_calling_preset_internal(..., Some(gen))`,
  which skips the QSY if the hop generation changed or hopping is no longer
  active, and refuses CAT QSY while TX is active (`state.rs` lines 7093–7114).
  In-flight hop `OHFD_TX` sends `OHFD_ABORT` if hopping was cancelled
  (`state.rs` lines 6460–6468). Single-shot OHFD TX is refused while hopping
  (`state.rs` lines 5118–5124).
- Listen-first TX placement waits `settle + 12 s` plus stagger and skips a
  burst that cannot leave a 15 s post-TX guard (`ohfd_hop.rs` lines 721–741).
  The unit test checks OHFD30 in 180 s and OHFD120 rejected in 120 s
  (`ohfd_hop.rs` lines 1080–1092).
- Pre-QSY flush tags the final scan with the old dial and sample time, clears
  ring/decimator/dedup, and discards 2 s of post-QSY audio (`ohfd.rs` lines
  835–869). The modemd test decoded `AA7US` once and required RF near
  14.1476 MHz, not 40m (`ohfd.rs` lines 1591–1688). That test passed locally.
- GUI and TUI both declare `UiFeature::OhfdBandHopping` (`ohf-gui/src/ui.rs`
  lines 7431–7432; `ohf-tui/src/parity.rs` lines 118–119).
- Local `cargo test --workspace --release --locked`: **747 passed, 0 failed,
  1 ignored**. The 7 new tests all ran and passed. Local
  `cargo clippy --workspace --all-targets --locked -- -D warnings`: exit 0.
  The only clippy output was the existing `ohf-igate` unused `chrono`
  dependency warning. These match the PR claim.
- GitHub CI on `01560e7` is not fully green. Linux Native Rust Tests, Clippy,
  Interop & Resource Budgets; Linux ARM64 NEON tests; Python tests; Linux
  x86_64, Arch, Windows x64, and Linux ARM64 smoke tests succeeded. The
  macOS ARM64 smoke job was cancelled at 2026-12-27 9:53 AM PT after waiting
  15 minutes with no runner assigned (`runner_id` 0, no steps). The release
  publish job was skipped. No macOS rerun was present when this note was
  written.

**High:**
- Coordinated UTC filters the canonical 10-band ring by the local Maidenhead
  solar period, then falls back with `slot % active.len()` (`ohfd_hop.rs`
  lines 531, 547–579). Default 20m/17m/15m/10m RX is night-disabled
  (`ohfd_hop.rs` lines 186–192). The PR says solar filtering makes hopping
  stations land on the same band together. At 2026-12-21 18:00Z, `CN85` is Day
  and `JO62` is Night. On a 20m UTC slot a default Day station stays on 20m,
  while a default Night station’s active set is only 40m and 30m and falls
  back to 30m. The alignment test uses `CN85` for both stations and only
  checks shared 40m/20m slots (`ohfd_hop.rs` lines 928–1012). Use one shared
  band rule for Coordinated UTC, or drop the same-band claim and document that
  each station follows its own solar mask. Add a two-grid regression that
  fails on the current fallback.
- Manual QSY and physical VFO motion stop hopping without aborting an on-air
  hop burst. `set_freq_hz` calls `stop_ohfd_hop(..., false)` and then sends
  `SET_FREQ` with no TX check (`state.rs` lines 3694, 3717). LinkStatus VFO
  detection calls `ohfd_hop.stop` and does not abort TX (`state.rs` lines
  1664–1671). `is_manual_qsy` is armed during `Transmitting` (`ohfd_hop.rs`
  lines 823–836). `stop_ohfd_hop` can abort TX, but every caller passes
  `false`. GUI Stop Hop and TUI `[h]` / `/ohfd hop stop` also pass `false`
  (`deep_snr_tab.rs` line 1320; `ohf-tui/src/app.rs` line 994;
  `commands.rs` line 714). `abort_ohfd_tx` does send `OHFD_ABORT`
  (`state.rs` lines 5165–5168), and the global Abort path does too
  (`state.rs` lines 3250–3261). A VFO spin or typed QSY during a hop burst
  can leave the transmitter keyed after the dial moved. Abort hop TX before
  any manual CAT change, and refuse `SET_FREQ` while OHFD TX is active, matching
  `select_calling_preset_internal`.

**Medium:**
- The OHFD worker updates `last_dial_hz` only on a detected QSY, disable, or
  timeout flush (`ohfd.rs` lines 810, 825, 864). The ordinary audio path
  updates `last_sample_time` and never writes `last_dial_hz` (`ohfd.rs` lines
  871–918). Slow tuning in steps under 100 Hz therefore accumulates against
  the last hop frequency. A total shift of 100–149 Hz flushes the ring and
  discards 2 s, while the hopper stays running because manual-QSY tolerance is
  150 Hz (`ohfd_hop.rs` line 49; `ohfd.rs` line 31). Update `last_dial_hz` on
  every sub-threshold block, and add a regression that walks 40 Hz steps
  without flushing.
- `dial_changed` treats any `Some <-> None` CAT transition as a QSY
  (`ohfd.rs` lines 605–610). A brief missing `dial_freq_hz` flushes the ring
  and discards 2 s even when the operator never left the band. Ignore a
  transient `None` unless CAT is actually lost.
- If the daemon accepts hop `OHFD_TX` but `ohfd_tx_active` stays false for
  10 s, the hopper returns to Listening (`state.rs` lines 6187–6193). A later
  dwell expiry can then attempt QSY. Hopper QSY is refused only after TX is
  already active (`state.rs` lines 7111–7114). Keep the dwell in Transmitting
  until the daemon reports TX start or a hard timeout, and do not QSY while a
  hop TX command is outstanding.
- A failed hopper `SET_FREQ` returns without stopping the hop
  (`state.rs` lines 7166–7175). Status keeps the new target band while the rig
  is still on the old dial. After settle and grace, the mismatch is reported as
  a manual VFO change. Stop hopping immediately on a failed hopper QSY and say
  that the CAT tune failed.
- GUI Start Hop with TX enabled starts on one click (`deep_snr_tab.rs` lines
  1117–1126). TUI `[h]` requires a second press within 3 s (`ohf-tui/src/app.rs`
  lines 1005–1014). `/ohfd hop start` has no confirm (`commands.rs` lines
  700–711). Require the same TX confirm on GUI and `/ohfd hop start`.
- TUI hop start always passes `is_short_text=false` and empty text
  (`ohf-tui/src/app.rs` line 1017; `commands.rs` line 702), so TUI hop TX is
  always a beacon with an empty tag. GUI hop start uses the Deep-SNR TX schema
  and text (`deep_snr_tab.rs` lines 1123–1126). Pass the TUI OHFD TX text
  through the same start path.

**Low:**
- `6m` is in the UI band list and can be RX-enabled, but Coordinated UTC only
  walks the 10-band HF ring (`ohfd_hop.rs` lines 54–60, 564–565). 6m appears
  in UTC mode only as a fallback. Either add 6m to the UTC ring or hide it
  from UTC RX selection.
- TUI `/ohfd hop bands` can set RX/TX bands and cannot edit Sunrise/Day/Sunset/
  Night flags (`commands.rs` lines 866–899). GUI can (`deep_snr_tab.rs` lines
  1192–1212).
- The new tests do not cover two different grids, sub-threshold dial drift,
  `Some <-> None` CAT blips, failed hopper QSY, or TX abort on VFO/QSY.
- LinkStatus, State, and several hop-thread stop paths call `ohfd_hop.stop`
  without bumping `ohfd_hop_gen` (`state.rs` lines 1668, 1716, 6118–6159).
  In-flight QSY still checks `ohfd_hop.active`, so this is currently contained.
  Bump the generation on every stop so a late QSY cannot race a restart.
- `start_ohfd_hop` does not refuse an already-active hop (`state.rs` lines
  5833–6020). `/ohfd hop start` can restart a running hop. Refuse or document
  restart.

## PR #159 recheck (`feat/ohfd-band-hopping` @ `34674af`)

Rechecked follow-up commit `34674af` (`fix(ohfd-hop): address all 13 Grok PR
#159 review findings`) against the `01560e7` notes above. The feature branch
was not edited. The PR is now 2 commits, 12 files, +3722/−90 versus `main`
(`75d562f`). Checks below ran on this review host with cargo/rustc 1.100.1.

**Addressed:**
- Coordinated UTC now documents a per-station local solar mask. Stations land
  on the canonical band only when that station’s own mask enables it; otherwise
  the station falls back to its active bands (`ohfd_hop.rs` lines 53–57,
  560–598). The PR body uses the same qualified claim. The two-grid regression
  puts `CN85` in Day and `JO62` in Night at 2026-12-21 18:00Z, requires both
  on 40m for a shared slot, and requires the Night station to stay on 40m or
  30m during a 20m slot (`ohfd_hop.rs` lines 1057–1127). That test passed.
- Manual `set_freq_hz` stops hopping with abort, then refuses `SET_FREQ` while
  TX is active or the hop phase is `Transmitting` (`state.rs` lines 3727–3742).
  LinkStatus VFO detection sets `pending_ohfd_hop_abort` when hop TX is active,
  and the event pump sends `OHFD_ABORT` (`state.rs` lines 1672–1687, 2909–2927).
  GUI Stop Hop, TUI `[h]`, and `/ohfd hop stop` now pass abort true
  (`deep_snr_tab.rs` line 1355; `ohf-tui/src/app.rs` line 994; `commands.rs`
  line 731). `grok_pr159_hop_tx_abort_on_qsy_vfo_and_failed_hopper_qsy_stop`
  requires `OHFD_ABORT` and no `SET_FREQ` on typed QSY during hop TX, and
  `OHFD_ABORT` on a VFO spin during hop TX (`lib.rs` lines 3303–3412). That
  test passed.
- The OHFD worker writes `last_dial_hz` on every sub-threshold block
  (`ohfd.rs` lines 901–905). `freq_jumped` now requires both dials to be
  `Some` (`ohfd.rs` lines 608–610). A `None` streak shorter than 5 s keeps
  the ring (`ohfd.rs` lines 34–35, 843–857). The new modemd test walks 40 Hz
  steps totaling +160 Hz and a 2 s `None` blip, and still decodes the OHFD30
  burst (`ohfd.rs` lines 1726–1816). That test passed.
- After an accepted hop `OHFD_TX`, the hopper stays in `Transmitting` until
  the daemon reports TX completion or a hard cap of tier duration + 30 s
  (`state.rs` lines 6248–6268). Dwell expiry still requires Listening or
  Settling and no active TX (`state.rs` lines 6372–6376). Hopper QSY still
  refuses while TX is active or the phase is `Transmitting` (`state.rs` lines
  7214–7218).
- A failed hopper `SET_FREQ` stops hopping and records `CAT tune failed`
  (`state.rs` lines 7270–7289). The controller regression waits for that stop
  (`lib.rs` lines 3414–3439).
- GUI Start Hop with TX enabled requires a second click within 4 s
  (`deep_snr_tab.rs` lines 1119–1152). `/ohfd hop start` with TX enabled
  requires `confirm` (`commands.rs` lines 700–715). The TUI command test
  asserts the unconfirmed start is refused (`commands.rs` lines 2687–2698).
- TUI `[h]` and `/ohfd hop start` pass `tx_is_short_text` and `tx_text`
  (`app.rs` lines 1017–1019; `commands.rs` lines 717–719). `/ohfd hop text`
  persists them (`commands.rs` lines 923–950, 2705–2712).
- The Coordinated UTC ring is now 11 bands, `160m..6m` (`ohfd_hop.rs` lines
  56–57). The alignment test enables 6m and requires the 6m slot to select
  6m (`ohfd_hop.rs` lines 1034–1055).
- `/ohfd hop periods` edits Sunrise/Day/Sunset/Night (`commands.rs` lines
  952–997, 2714–2729).
- `stop_ohfd_hop` always bumps `ohfd_hop_gen` (`state.rs` line 6640). VFO and
  link-active stops set `pending_ohfd_hop_gen_bump`, and the event pump bumps
  the generation (`state.rs` lines 1679, 1733, 2913–2920). Hop-thread stop
  paths bump the generation directly (`state.rs` lines 6182, 6189, 6198,
  6211, 6227).
- `start_ohfd_hop` refuses an already-active hop (`state.rs` lines 5928–5933).
  The controller test asserts that refusal (`lib.rs` lines 3287–3295).
- Local `cargo test --workspace --release --locked`: **749 passed, 0 failed,
  1 ignored**. Local `cargo clippy --workspace --all-targets --locked --
  -D warnings`: exit 0. These match the updated PR claim. The only clippy
  output was the existing `ohf-igate` unused `chrono` dependency warning.
- GitHub CI on `34674af` is green after a macOS rerun. Linux Native Rust
  Tests, Clippy, Interop & Resource Budgets; Linux ARM64 NEON tests; Python
  tests; Linux x86_64, Arch, Windows x64, and Linux ARM64 smoke tests
  succeeded. The first macOS ARM64 smoke job was cancelled at 2026-12-27
  10:16 AM PT after waiting 15 minutes with no runner assigned (`runner_id`
  0, no steps). The rerun started at 10:17 AM PT on runner
  `GitHub Actions 1000003166`, ran workspace release tests and the macOS
  smoke steps, and succeeded at 10:26 AM PT. The release publish job was
  skipped. The earlier branch CI subscription reported all 9 checks completed
  without failures while the first macOS job was cancelled; the check-run
  list is the source of truth.
- PR #159 was merged by NT7S at 2026-12-27 10:27 AM PT as `8aac64c`. The
  remaining Medium and Low below were still open at merge.

**Still open:**
- **Medium:** several stop paths still leave an on-air hop burst keyed.
  `connect_peer` calls `stop_ohfd_hop(..., false)` and then sends `CONNECT`
  (`state.rs` lines 3268–3274). `Engine::connect` does not refuse or abort
  while the backend TX is active (`engine.rs` lines 3750–3789). A LinkStatus
  or State transition out of IDLE stops hopping without setting
  `pending_ohfd_hop_abort` (`state.rs` lines 1730–1734). The hop thread also
  stops on CAT loss or a non-IDLE link without aborting TX (`state.rs` lines
  6195–6216). Bandplan change, Auto-CQ start, and OHFD repeat start likewise
  pass abort false (`state.rs` lines 4471, 5308, 7539). TX Hold is different:
  enabling it sets the backend abort flag, and the OHFD beacon playback
  watches that flag (`engine.rs` lines 5205–5210; `audio.rs` lines 2826–2828,
  3305–3310). Abort hop TX on every stop that can leave a burst on air,
  including connect and link activation, and add a regression that fails
  while those paths pass `false`.
- **Low:** `set_freq_hz` now refuses the tune whenever any TX is active, even
  when hopping is not running (`state.rs` lines 3727–3742). That is safer
  than retuning under PTT, and it is broader than the hop abort fix.

## PR #161 (graceful DISCONNECT flush and headless port fallback): review notes (2026-12-27)

Reviewed `fix/issues-154-155-disconnect-and-headless-ports` at `6458f83`
against `main` (`8aac64c`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 3 commits, 10 files, +1304/−93. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- `disconnect()` on a `CONNECTED` session with `1..=2048` pending stream TX
  bytes, and with neither TX Hold nor calibration active, arms
  `pending_graceful_disconnect` for `clamp(3 * ack_timeout_sec, 2.0, 15.0)` s
  and leaves `in_flight` alone (`engine.rs` lines 3949–3975). The tick then
  sends `DISCONNECT` only after those bytes drain, the deadline expires, TX
  Hold/calibration starts, or a later write pushes pending TX over 2048 B
  (`engine.rs` lines 12908–12939). Idle disconnects, `CONNECTING` cancels,
  bulk `> 2048` B, and `abort()` still tear down immediately. `abort()`
  clears the pending flush through `reset_session_state_locked`
  (`engine.rs` lines 1478, 4012–4013). Python matches (`link_engine.py`
  lines 1267–1332, 1216–1231).
- The Winlink hangup path skips `abort()` while `is_disconnecting()` is true,
  so a control-socket close during the `FQ\r` flush does not drop the closing
  message (`winlink.rs` lines 842–851; `winlink_shim.py` lines 588–596).
  `DISCONNECT` yields 25 ms only when a data client is connected and Winlink
  stream unacked bytes are still 0 (`winlink.rs` lines 1054–1066;
  `winlink_shim.py` lines 720–730). The hangup regression writes `FQ\r`,
  sends `DISCONNECT`, closes both sockets, and requires the peer to receive
  `FQ\r` (`winlink.rs` lines 1993–2052). That test passed.
- While the flush is pending the link stays `CONNECTED`, so Winlink `BUFFER`
  still reports stream-5 unacked bytes (`winlink.rs` lines 343–345, 376–379).
  `DISCONNECTED` is still emitted only on the later `IDLE` transition
  (`winlink.rs` lines 347–359). EOT CW ID still starts only after the
  `DISCONNECT` frame is sent (`engine.rs` lines 8664–8688).
- Stale-session recovery now also answers a matching `SACK` while `IDLE`
  (`engine.rs` lines 10994–11015, 8222–8288). The reply requires `LISTEN ON`,
  no TX Hold, `session_id != 0`, the last disconnected peer and session id,
  a 120 s window, and a 6 s rate limit. Reply `src` is `frame.dst` when that
  destination is a real local address, so `MYCALL HB9AK HB9AK-10` keeps the
  session alias (`engine.rs` lines 8261–8266). Python matches
  (`link_engine.py` lines 5190–5231, 6928–6936). Adversarial probes passed:
  `LISTEN OFF` suppresses the stale-`SACK` reply; `session_id == 0` is
  ignored; a different peer is ignored; a stale `SACK` during a new session
  does not disconnect; Winlink stream 5 `FQ\r` flushes before `DISCONNECT`.
- Unpinned default API/telemetry bind failures fall back to ephemeral port 0.
  Windows also treats `PermissionDenied` / `WSAEACCES` 10013 as unavailable
  for ports `>= 1024` (`main.rs` lines 479–493, 1354–1366, 1464–1483).
  Explicit CLI or `client.toml` ports still fail fast. `ClientConfig` keeps
  optional `api_port` / `telemetry_port` and omits them when unset
  (`config.rs` lines 137–142). The GUI save round-trip test passed
  (`config.rs` lines 2108–2126). Two headless daemons with distinct Winlink
  ports coexist, and pinned collisions exit (`modemd_integration_tests.rs`
  lines 1258–1503). `WINDOWS.md` line 173 documents the multi-instance
  launch.
- Local `cargo test --workspace --release --locked`: **754 passed, 0 failed,
  1 ignored**. Local `cargo clippy --workspace --all-targets --locked --
  -D warnings`: exit 0. The only clippy output was the existing `ohf-igate`
  unused `chrono` dependency warning. Python: `test_skywave_acm_fixes.py`,
  `test_issue62_shared_radio.py`, `test_wave4_l2_v2.py`,
  `test_wave1_safety_compliance.py`, `test_rx_queue_backpressure.py`,
  `test_m3_review_hardening.py`, `test_phase3.py`,
  `test_m2_review_hardening.py`, and `test_header_consistency.py` passed.
  `test_wave2_l2_reliability.py` flaked locally on the unchanged fade tests
  (3 of 6 runs failed; one `main` run passed). GitHub Python CI on `6458f83`
  succeeded.
- GitHub CI on `6458f83`: Linux Native Rust/Clippy/Interop, Linux ARM64 NEON,
  Python, Linux x86_64, Arch, Windows x64, and Linux ARM64 smoke tests
  succeeded. The macOS ARM64 smoke job was cancelled at 2026-12-27 11:33 AM PT
  after waiting with no runner assigned (`runner_id` 0, no steps). The
  release publish job was skipped. `mergeable_state` was `unstable` because
  of that cancelled macOS job.

**Still open:**
- **Medium:** after the flush, `DISCONNECT` is still a single fire-and-forget
  control frame. `begin_disconnect_tx_locked` queues one `DISCONNECT` and
  clears `in_flight` (`engine.rs` lines 1648–1691). Once that frame is sent,
  the engine leaves `DISCONNECTING` without waiting for a peer `SACK`
  (`engine.rs` lines 8664–8690). Issue #154's planned fix asked for a
  `DISCONNECT` `SACK` and a retry. The new stale-`SACK` / stale-`DATA` reply
  recovers only if the peer transmits again (`engine.rs` lines 8222–8288).
  A quiet peer that missed the one `DISCONNECT` still waits for its
  inactivity timer. Retry `DISCONNECT` for a bounded number of attempts, or
  keep answering until the peer goes idle, without changing the on-air frame
  layout. Add a regression that drops the first `DISCONNECT` after `FQ\r`
  has been delivered and requires the peer to leave `CONNECTED`.
- **Low:** the 25 ms cross-socket yield is best-effort (`winlink.rs` lines
  1059–1065). If `FQ\r` is still unread on the data socket when the yield
  ends, `disconnect()` sees 0 pending bytes and tears down immediately. The
  later data-socket write can then queue `FQ\r` after teardown. Wait until
  the data socket has been drained, or arm the flush from the Winlink shim
  when a data client is connected, instead of relying on a fixed sleep.
- **Low:** a Winlink bind collision still logs a warning and continues with
  the TNC disabled (`main.rs` lines 1803–1816). After the API/telemetry
  fallback, a second `--portable` instance that kept the default `8300`/`8301`
  ports can print `OHF_READY` while BPQ32 cannot connect. `WINDOWS.md` line
  173 already says to give each folder its own `winlink_ctrl_port`. Fail
  startup when Winlink is enabled and those ports cannot bind, or fall back
  the same way the API ports do.
- **Low:** the committed `LISTEN OFF` test covers stale `DATA`, not a stale
  session `SACK` (`engine.rs` lines 16405–16478). The shared guard does
  suppress the `SACK` reply; add that case next to the existing stale-`DATA`
  assertion. The engine unit tests also send `FQ\r` on stream 4
  (`engine.rs` line 22265); the Winlink hangup test covers stream 5.

## PR #165 (Deep-SNR tab vertical scroll on compact laptop screens): review notes (2026-12-27)

Reviewed `fix/deep-snr-tab-vertical-scroll` at `e8b4367`
against `main` (`e286c16`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 1 commit, 1 file, +297/−44. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- `show_deep_snr_tab` now wraps the tab in
  `ScrollArea::vertical().id_salt("deep_snr_tab_scroll").auto_shrink([false, false])`
  (`deep_snr_tab.rs` lines 120–154). `viewport_h` is captured before that
  scroll area, and the waterfall uses `(viewport_h * 0.38).clamp(120.0, 240.0)`
  (`deep_snr_tab.rs` lines 139, 412). Inside a scroll area the old
  `ui.available_height()` basis would have pinned the waterfall at 240 px.
- When `remaining_h >= 180`, Heard / Decodes keeps a both-axis scroll area
  capped at the leftover height (`deep_snr_tab.rs` lines 1318–1325). A
  tab-only `1240 × 920` layout with 30 decodes left the outer scroll at the
  top, and a vertical wheel over the table brought the last decode row into
  view. The same tall layout scrolled a 1056 px-wide payload row left by
  363 px on a horizontal trackpad wheel.
- When `remaining_h < 180`, Heard / Decodes switches to horizontal-only
  scrolling so the outer tab owns the vertical wheel (`deep_snr_tab.rs`
  lines 1326–1332). Headless probes with the real top HUD and the default
  270 px RF deck (`main.rs` lines 391–397, `ui.rs` lines 296 and 5372)
  painted both the Hop Bands header and the last decode row after vertical
  scrolling on the minimum `920 × 620` window and the default `1240 × 820`
  window. The empty-state label also painted on the default window. Opening
  Hop Bands on the default window still left the last decode row reachable.
- Local `cargo test -p ohf-gui --release --locked`: **27 passed, 0 failed**.
  Local `cargo clippy -p ohf-gui --all-targets --locked -- -D warnings`:
  exit 0. Local `cargo clippy --workspace --all-targets --locked --
  -D warnings`: exit 0. The only clippy output was the existing `ohf-igate`
  unused `chrono` dependency warning.
- GitHub CI on `e8b4367`: Linux Native Rust/Clippy/Interop, Linux ARM64
  NEON, Python, Linux x86_64, Arch, Linux ARM64, macOS ARM64, and Windows
  x64 smoke tests succeeded. Windows x64 finished at 3:44 PM PT. The
  release-publish job was skipped.

**Still open at `e8b4367`:**
- **Medium:** on compact viewports the Heard table does not scroll
  horizontally. The compact branch builds
  `ScrollArea::new([true, false])` and the PR says wide 10-column rows stay
  horizontally scrollable at 920 px (`deep_snr_tab.rs` lines 1326–1332).
  On a `920 × 620` window with the HUD and RF deck, a short-text payload
  label ran from x=546 to x=1064, past the right edge. A horizontal
  trackpad wheel over that visible row left its x position unchanged.
  The same wheel on the tall both-axis Heard scroll moved the row. Keep
  horizontal scrolling working inside the outer vertical scroll, or wrap
  the wide columns, and add a regression that a payload wider than a
  920 px window can be brought fully into view.
- **Low:** `deep_snr_tab_scrolls_vertically_on_compact_laptop_viewport`
  renders the tab alone at `1240 × 440` and asserts only that the outer
  scroll offset reaches the bottom (`deep_snr_tab.rs` lines 1595–1705).
  It does not assert that Hop Bands or a decode row becomes visible.
  The tall test likewise renders the tab alone at `1240 × 920`
  (`deep_snr_tab.rs` lines 1708–1756). The default window is `1240 × 820`
  and includes the HUD and RF deck, which left about 412 px for the tab
  and a negative `remaining_h`, so that window uses the compact outer
  scroll rather than the pinned tall layout. Cover the real window chrome,
  and assert that a decode row and the Hop Bands header become visible.

**Recheck at `d96c90b`:** `fix(ohf-gui): bound Heard table width, wrap wide Payload rows, and test real chrome visibility`. Feature branch was not edited. Both findings above are closed.

- Heard scroll is capped with `.max_width(heard_max_w)`, and the Payload
  cell wraps at `(heard_max_w - 575.0).max(220.0)` (`deep_snr_tab.rs`
  lines 1325–1342 and 1395–1403).
- Headless probe on a `920 × 620` window with the same HUD and RF deck
  chrome: a long `short_text` payload wrapped, and the end marker became
  fully visible inside the tab (right edge 879 px, tab right edge 912 px).
  An 11-character callsign, the OHFD header maximum, still left that
  marker fully inside the tab (right edge 892 px).
- When the row is wider than the viewport, compact horizontal scroll now
  moves it. The committed `700 × 620` case brings the end marker inside
  the clip. A probe row wider than 920 px moved from x=942 to x=864 on a
  horizontal trackpad wheel.
- `deep_snr_tab_default_1240x820_with_chrome_reveals_hop_bands_and_last_decode`
  renders the HUD and RF deck and asserts that Hop Bands and `NT7S-0`
  become visible. The tall test now uses `1440 × 1260` with the same
  chrome. The `920 × 620` test asserts Hop Bands visibility and that the
  wrapped payload's right edge stays inside the tab.
- Local `cargo test -p ohf-gui --release --locked`: **28 passed, 0 failed**.
  Local `cargo clippy -p ohf-gui --all-targets --locked -- -D warnings`
  and workspace clippy with the same flags: exit 0.
- GitHub CI on `d96c90b` at 4:13 PM PT: Linux native, Linux ARM64 NEON,
  Python, Linux x86_64, Arch, Linux ARM64, and Windows x64 succeeded.
  Windows x64 finished at 4:11 PM PT. The packaging workflow concluded
  failure because macOS ARM64 smoke was cancelled at 4:12 PM PT with no
  runner assigned (`runner_id` 0, no steps). The release-publish job was
  skipped.
- PR #165 merged at 4:14 PM PT by NT7S. Head `d96c90b`, merge commit
  `3560a8e`. macOS ARM64 smoke on that head was still cancelled.

## PR #167 (Deep-SNR overflow, UTC clock, Sent list, file timestamps): review notes (2026-12-27)

Reviewed `fix/deep-snr-horizontal-overflow` at `7113240`
against `main` (`e365e4c`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 4 commits, 12 files, +4523/−802. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- Hop Bands pills are packed into explicit rows from cached
  `(band, shape)` widths, the cache resets when `pixels_per_point` changes,
  and measured widths only grow (`deep_snr_tab.rs` lines 1382–1531).
  `deep_snr_tab_narrow_and_half_screen_never_overflows_horizontally` asserts
  the outer scroll content width stays within the viewport on the frame that
  opens Hop Bands and after the widths settle, including `920 × 620`,
  `768 × 800`, and `560 × 700`.
- TX, Drive, Repeat, and Band Hop combos use `wrapping_combo_box`, which
  stays in the parent `horizontal_wrapped` layout (`deep_snr_tab.rs` lines
  104–123).
- `ServerEvent::OhfdTx` is emitted as `sending` before the TX thread starts
  (`api_srv.rs` lines 1588–1590). The thread guard emits one terminal
  `sent` / `aborted` / `failed` and releases the TX slot on drop
  (`api_srv.rs` lines 1617–1655). `ohfd_tx_emits_lifecycle_events_and_tx_id`
  covers sent, failed, aborted, and panic paths. `tx_id` starts at 1
  (`ohfd.rs` lines 968 and 1041–1042).
- `upsert_ohfd_tx` matches `(conn_epoch, tx_id)`, keeps a terminal state
  from falling back to `sending`, and caps the log at 200 (`state.rs` lines
  1597–1656). Disconnect marks in-flight `sending` rows `aborted`
  (`state.rs` lines 1581–1590). If that row already exists, a late Ok RPC
  reply leaves it `aborted`.
- File transfer creation and terminal paths set `started_utc` /
  `completed_utc` (`state.rs` lines 2327–2384 and 4071–4084). GUI and TUI
  both render the compact UTC timestamp and age. The GUI Open-button hover
  test checks that the card overlay does not cover Open (`ui.rs` lines
  7542–7564).
- GUI HUD clock test keeps `HH:MM:SS UTC`, Report, and Logs inside
  `920` and `1240` px with Update and STOP AUTO-CQ visible (`ui.rs` lines
  7208–7354). TUI header clock stays at the right edge at `80×24` and
  `120×40` (`ohf-tui/src/ui.rs` lines 2882–2910). TUI redraws when the UTC
  second changes (`ohf-tui/src/main.rs` lines 152–155).
- Local `cargo test -p ohf-proto -p ohf-app -p ohf-gui -p ohf-modemd -p ohf-tui --release --locked`:
  **378 passed, 0 failed, 1 ignored**, matching the PR counts (`ohf-app`
  187, `ohf-gui` 33, `ohf-modemd` 91+10, `ohf-proto` 21+1, `ohf-tui` 35
  passed and 1 ignored). Local `cargo test --workspace --release --locked`:
  exit 0. Local `cargo clippy --workspace --all-targets --locked --
  -D warnings`: exit 0. The only clippy output was the existing `ohf-igate`
  unused `chrono` dependency warning.
- Python suites passed: `test_phase3.py`, `test_wave1_safety_compliance.py`,
  `test_wave4_l2_v2.py`, `test_header_consistency.py`,
  `test_m2_review_hardening.py`, and `test_m3_review_hardening.py`.
  `test_wave2_l2_reliability.py` failed once on the unchanged G7→−5 dB fade
  case, then passed on rerun. This PR does not change Python.
- GitHub CI on `7113240`: Linux native, Linux ARM64 NEON, Python, Linux
  x86_64, Arch, and Linux ARM64 succeeded. Linux native finished at
  6:36 PM PT. Its GUI idle sample was 2.6% CPU. The release-publish job was
  skipped.

**Still open at `7113240`:**
- **High:** Windows x64 smoke failed at 6:37 PM PT. Portable ZIP smoke
  stopped in the resource-budget check: `ohf-gui IDLE CPU regression:
  80.3% > 20.0% limit` (peak 250.0%, RSS 72.4 MiB). The same Windows job on
  PR #165 head `d96c90b` reported idle CPU 0.0%. The idle sample launches
  the GUI on Setup, disconnected (`test_resource_budget.py` lines 705–716).
  The new HUD clock calls `request_repaint_after` on every HUD frame
  (`ui.rs` lines 6899–6904), so that idle Setup screen no longer stays
  asleep. Linux idle CPU on this head stayed at 2.6%, so the Windows jump
  from 0.0% to 80.3% is the open failure. This host cannot run the Windows
  GUI. Bring Windows idle CPU back under 20% and add a regression that fails
  without the fix.
- **Medium:** a successful `OHFD_TX` reply that arrives after disconnect,
  when no log row exists yet, inserts a `sending` row for the retired epoch.
  The Ok path records the reply with the captured epoch and does not compare
  it with the current epoch (`state.rs` lines 5660–5662). The Err path does
  skip recording after an epoch change (`state.rs` lines 5676–5684). A probe
  on this head called `on_modem_disconnected` and then
  `record_ohfd_tx_reply` with the old epoch: the log became
  `(conn_epoch=1, tx_id=7, state=sending)` while `conn_epoch` was 2. The GUI
  paints every log row (`deep_snr_tab.rs` line 275), so that row stays
  `SENDING`. Legacy daemons depend on this RPC reply because they emit no
  `OhfdTx` event. Repeat and Hop Ok replies use the same unchecked record
  call. Ignore a successful reply whose captured epoch is no longer current,
  and add a regression that fails without that check.
- **Medium:** Transmissions Sent is a new operator list in the GUI only.
  TUI Tab 7 still shows Heard / Decodes and has no sent list
  (`ohf-tui/src/ui.rs` lines 1634–1696). `UiFeature` was not extended
  (`ohf-app/src/parity.rs` lines 11–54). Add the list to the TUI, or add a
  `UiFeature` variant with a `GuiOnly` rationale.
- **Low:** the PR says Heard and Transmissions Sent use synchronized
  vertical scrolling. The panes use separate scroll ids,
  `ohfd_heard_scroll` and `ohfd_sent_scroll` (`deep_snr_tab.rs` lines
  1746 and 1879), and the committed test describes the Sent scroll as
  independent (`deep_snr_tab.rs` line 3271).
- **Low:** at `920 × 620` the wide Heard payload is clipped until a
  horizontal scroll. PR #165 required that payload to be fully visible at
  that window. The updated test now asserts the marker starts past the clip
  and then scrolls it into view (`deep_snr_tab.rs` lines 2512–2546), because
  the Heard pane is the left 58% of the tab.
- **Low:** a legacy `OHFD_TX` reply with no `tx_id` is stored as
  `tx_id == 0`. `upsert_ohfd_tx` merges an existing row only when
  `tx_id != 0` (`state.rs` lines 1597–1598), so each such reply appends
  another row. A probe on this head recorded two successful replies with
  empty `extra`: the log became two rows, both
  `(tx_id=0, state=sending)`. The legacy status fallback then closes only
  the newest `tx_id == 0` sending row (`state.rs` lines 2050–2057), so an
  earlier legacy row can stay `SENDING`. The current daemon assigns
  `tx_id` from 1 (`ohfd.rs` lines 1041–1042). This path is the legacy
  reply the PR says the log supports.
- GitHub CI packaging on `7113240`: macOS ARM64 smoke was cancelled at
  6:41 PM PT with no runner assigned (`runner_id` 0, no steps).

### Recheck at `d19d383` (2026-12-27)

Head moved from `7113240` to `d19d383` (`fix(pr167): fix Windows WARP idle
CPU, retired-epoch/legacy OHFD TX guards, and TUI Sent parity`). The
follow-up is 1 commit, 6 files, +481/−47. Review only: the feature branch
was not edited. Checks below ran on this review host with cargo/rustc
1.100.1.

**Closed from the `7113240` review:**
- The late successful `OHFD_TX` reply is ignored when its captured epoch is
  no longer current. `record_ohfd_tx_reply` returns before inserting a row
  (`state.rs` lines 1684–1708). A late Ok reply can still fill a missing
  `source` on an existing `(conn_epoch, tx_id)` row and leaves a terminal
  state unchanged. Single, Repeat, and Hop all record through that
  function. The committed test covers an unseen `tx_id=777` after
  disconnect and a late reply for the aborted `tx_id=99` row
  (`lib.rs` lines 3676–3704).
- TUI Tab 7 now renders `OHFD Sent` (`ohf-tui/src/ui.rs` lines 1699–1816).
  `UiFeature::HudUtcClock` and `UiFeature::OhfdTxHistory` were added, and
  both frontends report them supported (`parity.rs` lines 55–58,
  `ohf-gui/src/ui.rs` lines 8080–8085, `ohf-tui/src/parity.rs` lines
  121–126). `tui_deep_snr_tab_renders_sent_list_at_80x24_and_120x40`
  seeds one sent row and checks `OHFD Sent (1)`, `SENT`, and `Repeat`.
- The PR text now says Heard and Transmissions Sent use independent
  vertical scrolling, which matches `ohfd_heard_scroll` and
  `ohfd_sent_scroll`.
- A newer legacy `tx_id == 0` sending reply marks earlier open legacy rows
  in the same epoch `sent` (`state.rs` lines 1652–1665). The status
  fallback now closes every open `tx_id == 0` sending row in the current
  epoch (`state.rs` lines 2083–2109). The committed test checks that no
  legacy row stays `sending` after two replies and a later status
  (`lib.rs` lines 3628–3647).

**Still true on this head:**
- On a software CPU adapter the HUD clock renders `HH:MM UTC`. While
  disconnected it schedules no repaint; while connected it wakes at the
  next UTC minute (`ui.rs` lines 6912–6939). The previous Windows smoke
  log on `7113240` identified the adapter as
  `Microsoft Basic Render Driver (Dx12, software CPU)`.
  `utc_clock_software_renderer_sleeps_when_idle_and_ticks_minute_when_connected`
  checks that idle software path (`ui.rs` lines 7631–7738). Hardware GPUs
  still tick `HH:MM:SS UTC` at 1 Hz. This host cannot run the Windows GUI.
  The Windows rerun on this head later measured idle CPU at 0.0%.
- At `920 × 620` the wide Heard payload is still clipped until a horizontal
  scroll. The follow-up does not change `deep_snr_tab.rs`. The test still
  expects that clip and then scrolls the marker into view
  (`deep_snr_tab.rs` lines 2512–2546).
- Local `cargo test -p ohf-proto -p ohf-app -p ohf-gui -p ohf-modemd -p ohf-tui --release --locked`:
  **380 passed, 0 failed, 1 ignored**, matching the updated PR counts
  (`ohf-app` 187, `ohf-gui` 34, `ohf-modemd` 91+10, `ohf-proto` 21+1,
  `ohf-tui` 36 passed and 1 ignored). Local
  `cargo test --workspace --release --locked`: exit 0. Local
  `cargo clippy --workspace --all-targets --locked -- -D warnings`:
  exit 0. The only clippy output was the existing `ohf-igate` unused
  `chrono` dependency warning.
- Python suites passed: `test_phase3.py`, `test_wave1_safety_compliance.py`,
  `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`,
  `test_header_consistency.py`, `test_m2_review_hardening.py`, and
  `test_m3_review_hardening.py`. This follow-up does not change Python.
- GitHub CI on `d19d383`: Linux native finished at 7:15 PM PT. Its GUI
  idle sample was 0.0% CPU on `llvmpipe` (`software CPU`). Linux x86_64,
  Arch, Linux ARM64, Linux ARM64 NEON, and macOS ARM64 succeeded. macOS
  finished at 7:16 PM PT. Python succeeded at 7:19 PM PT. The
  release-publish job was skipped.
- Windows x64 failed at 7:14 PM PT during `cargo test --locked --workspace
  --release`, before the portable smoke and idle-CPU sample.
  `file_stream_abort_tx_and_rx_keep_session_connected_and_allow_next_file`
  panicked at `l2_engine_tests.rs` line 2563: `sender A must observe
  outgoing (TX) abort notification when receiver B aborts RX`. The job
  reported 33 passed and 1 failed in `ohf-l2` engine tests. This PR does
  not change `ohf-l2`. The same test passed on Linux native CI for this
  head, and five local reruns on this review host passed. The Windows
  job on `7113240` reached the idle-CPU check, so that earlier Windows
  run got past this test.
- A Windows x64 rerun on the same head started at 7:21 PM PT and
  succeeded at 7:35 PM PT. The portable smoke used
  `Microsoft Basic Render Driver (Dx12, software CPU)`. Idle GUI CPU was
  0.0% (peak 0.0%, limit 20%). Daemon CPU was 0.0%. The live WARP sample
  was 337.7% CPU at 4.7 fps; that sample has no CPU limit on WARP. The
  silent install smoke passed. The first Windows failure did not repeat.

**Closed after the Windows rerun:**
- **High:** Windows idle CPU on `d19d383` is 0.0% on the software
  adapter, under the 20% budget. The `7113240` failure was 80.3%.

**Still open after merge:**
- **Low:** at `920 × 620` the wide Heard payload is still clipped until a
  horizontal scroll, as recorded above.
- **Low:** a newer legacy reply marks the earlier `tx_id == 0` row `sent`
  even when that earlier transmission failed or was aborted
  (`state.rs` lines 1657–1664). The row is no longer stuck in `SENDING`,
  and the recorded outcome can be wrong until a later status arrives. Once
  the row is `sent`, the status fallback does not rewrite it.
- **Low:** on a software renderer the GUI file-transfer ages advance only
  when something else repaints the window. The Chat & Files cards read
  `Utc::now()` while drawing (`ui.rs` lines 1888–1890) and do not schedule
  their own tick. A disconnected software GUI schedules no clock repaint,
  so an age such as `4m ago` stays put until the next input or event. A
  connected software GUI wakes once a minute, so the age can be almost a
  minute stale. The TUI still redraws when the UTC second changes.
- **Low:** TUI parity says the Sent table is side-by-side at `>= 76` cols
  (`ohf-tui/src/parity.rs` lines 124–126). The renderer hides that table
  from 76 through 99 cols while `ohfd_tx_log` is empty
  (`ohf-tui/src/ui.rs` lines 1699–1700). The new TUI test seeds a sent row,
  so it does not cover the empty `80×24` layout. The PR text does describe
  the empty-log exception.
- PR #167 was merged by NT7S at 7:35 PM PT as `ef149af`. Head was
  `d19d383`. The four Low items above merged with it.

## PR #170 (high-SNR estimator and native ka9q-radio ingestion): review notes (2026-12-28)

Reviewed `feat/ka9q-native-and-snr-fix` at `0040e09`
against `main` (`0cdda94`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 1 commit, 8 files, +1404/−47. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- `estimate_snr_2500_db()` measures noise on Hann-windowed bins inside the
  flat `[-96, +96] Hz` passband, outside the `[-3, +10]` tone guard, and
  falls back to the legacy z-score when fewer than 4 such bins remain
  (`deep_snr.rs` lines 2414–2519). Hann Parseval scaling
  `1 / (N * sum(w^2))` matches the rectangular `1/N` correlator noise floor
  of `sigma^2/N`. On GFSK `BT=1.0` probes the reports were `+19.69 dB` at
  `+20`, `+9.66 dB` at `+10`, `−18.10 dB` at `−18`, and `−20.58 dB` at
  `−20`. Carriers at `−80 Hz`, `0 Hz`, and `+50 Hz` reported within 0.8 dB
  of `+10`. A same-amplitude CW interferer 40 Hz above tone 0 still reported
  `+10.19 dB`. VK5QI's `test_14085_12000_s16le.bin` decoded as
  `VK5QI PF95ig +10 dBm snr=+8.9 dB 14.087575 MHz (BP)`, matching the PR.
- `ka9q.rs` tag IDs match current `ka9q/ka9q-radio` `status.h`:
  `OUTPUT_SSRC=18`, `OUTPUT_SAMPRATE=20`, `RADIO_FREQUENCY=33`,
  `LOW_EDGE=39`, `HIGH_EDGE=40`, `DEMOD_TYPE=48`, `OUTPUT_CHANNELS=49`,
  `PRESET=85`, `RTP_PT=105`, `OUTPUT_ENCODING=107`. Compressed big-endian
  integers and IEEE float/double bit patterns decode the same way as
  `decode_int64` / `decode_double` / `decode_float`. Status listens on port
  `5006` and RTP on `5004`, matching `pcmrecord.c` and `DEFAULT_STAT_PORT`.
  RTP CSRC, extension, padding, and the marker bit are handled by the
  existing `parse_rtp_packet`. A stereo status followed by mono status
  recovered and decoded; `skipped_ssrcs` only suppresses the repeat log.
- `--ka9q` auto-discovers dial, rate, and encoding, and the multi-SSRC
  loopback test decodes both bands. Dedup keys on `dial_hz + carrier_hz`
  when a dial is set (`main.rs` lines 515–516). Directory heartbeats read
  `dials_source` (`directory.rs` lines 719–725). Multicast bind sets
  `SO_REUSEADDR` and, on Linux/macOS, `SO_REUSEPORT`.
- `cargo test -p ohf-phy -p ohf-igate -p ohf-decode --release --locked`:
  130/130 passed. Workspace clippy `--all-targets --locked -- -D warnings`:
  clean. Python suites `test_phase3.py`, `test_wave1_safety_compliance.py`,
  `test_wave4_l2_v2.py`, `test_header_consistency.py`,
  `test_m2_review_hardening.py`, and `test_m3_review_hardening.py` passed.
  `test_wave2_l2_reliability.py` failed on this host in three attempts, each
  on a different timing assertion (`test_issue4_deep_fade_rechunks_and_reaches_g0`,
  `test_issue4_deep_fade_completes_both_ways`,
  `test_issue6_narrow_slots_hears_1500hz_and_slot_connects`). This PR does
  not change those Python files. GitHub CI on `0040e09`: Linux native,
  Python, Windows x64, Linux x86_64, Arch, Linux ARM64 Pi, and Linux ARM64
  NEON succeeded. `Build & Smoke-Test macOS ARM64` was cancelled at
  7:39 AM PT with `runner_id` 0 and no steps.

**Findings:**
- **Medium:** `--ka9q` RTP gap fill is short by one packet. `last_ts` is
  stored as `timestamp + pkt_samples` (`main.rs` line 2989), so
  `pkt.timestamp - prev_ts` is already the missing-sample count. The code
  then subtracts the current packet length again
  (`main.rs` lines 2961–2962). A one-packet loss of 240 samples at 12 kHz
  computes `missing = 0`, inserts no silence, and logs nothing. A probe that
  dropped one lead-in packet still decoded the strong burst and printed no
  gap line. The existing `--udp --rtp` tracker uses
  `missing_samples = ts - (prev_ts + prev_samples)` (`main.rs` lines
  1264–1265 and 1349). Repeated loss walks the sample timeline earlier and
  can break symbol timing. Fill `missing` from the timestamp delta alone,
  and add a regression that fails when one packet is dropped.
- **Medium:** `--ka9q` has no RTP reorder buffer. A late packet is dropped
  as stale when `seq_delta > 32768` (`main.rs` lines 2956–2958), and the
  earlier forward jump is treated as a gap. The existing `--udp --rtp` path
  holds swapped packets in `RtpReorderBuffer` (`main.rs` lines 1374–1378
  and 2158) and has
  `udp_rtp_reorders_swapped_packets_without_gap_and_drops_late_after_window`.
  A probe that swapped two lead-in packets still decoded and printed no gap
  line, because the fill bug above turns that one-packet jump into
  `missing = 0`. Reuse the reorder buffer on the ka9q path, and add a
  swapped-packet regression.
- **Low:** `--ka9q` accepts `--dial`, `--rate`, and `--format` and ignores
  them. `ohfd-decode --ka9q 127.0.0.1 --dial 14.085M --rate 48000 --format s16be`
  started and subscribed with no error. Reject those flags in `--ka9q` mode,
  or say on stderr that radiod status overrides them.
- **Low:** `status_map` and `workers` never expire (`main.rs` lines 2673
  and 2834). A channel that stops sending stays in the directory heartbeat,
  and each new mono linear SSRC keeps a `ring_sec` scanner. Drop idle SSRCs
  after a timeout, and cap the worker count.
- **Low:** `snr_2500_estimator_is_accurate_at_high_and_low_snr` modulates
  with the default rectangular pulse (`deep_snr.rs` lines 3604–3610). The
  PR attributes the old ceiling to GFSK `BT=1.0` sidelobes. The GFSK probes
  above were accurate; the committed test should use that pulse too.
- Two simultaneous OHFD30 signals 60 Hz apart, each at `+10 dB`, reported
  `+8.85 dB` and `+8.71 dB`. The median noise floor held, with about 1.2 dB
  of bias from the other signal's energy in the quiet bins.

### Recheck at `eaa313c` (2026-12-28)

Head moved from `0040e09` to `eaa313c` (`fix(ohf-decode,ohf-phy): address
PR #170 ka9q RTP reorder/gap, SSRC lifecycle, CLI, and GFSK SNR test review
findings`). The follow-up is 1 commit, 2 files, +768/−126. The PR is now
2 commits, 8 files, +2051/−52 versus `main` (`0cdda94`). Review only: the
feature branch was not edited. Checks below ran on this review host with
cargo/rustc 1.100.1.

**Closed from the `0040e09` review:**
- `--ka9q` now feeds each worker through `RtpReorderBuffer` and
  `RtpContinuityTracker` (`main.rs` lines 2611–2612 and 3213–3228). Gap fill
  uses `missing_samples` from the tracker (`main.rs` lines 2663–2692), which
  is `ts - (prev_ts + prev_samples)` (`main.rs` lines 1268–1269 and
  1349–1353). `ka9q_single_dropped_rtp_packet_zero_fills_exact_sample_count`
  drops one 240-sample lead-in packet and asserts `rtp_gaps == 1`,
  `rtp_lost_packets == 1`, and `zero_filled_samples == 240`. That test
  passed.
- Swapped packets are held in the reorder buffer. 
  `ka9q_reorders_swapped_rtp_packets_without_gap` swaps packets 5/6 and
  200/202 and asserts no gap, no silence, and no out-of-order drop. That
  test passed.
- `--ka9q` rejects `--dial`, `--rate`, and `--format`
  (`main.rs` lines 3294–3320). `--rate` is now `Option<u32>` so an explicit
  flag can be detected; stdin and `--udp` still default to 12000
  (`main.rs` lines 144–146 and 3328). The rebuilt release binary exited 2
  for each of `--dial 14.085M`, `--rate 48000`, and `--format s16be`.
  `cli_rejects_dial_rate_and_format_with_ka9q` passed. Stdin decode of
  VK5QI's clip with the default rate still printed
  `VK5QI PF95ig +10 dBm snr=+8.9 dB 14.087575 MHz (BP)`.
- Idle SSRCs expire after 180 s, workers are capped at 32, and the status
  map is capped at `max(64, max_workers * 8)` (`main.rs` lines 71–73,
  2811, 2849–2851, and 3007–3050). Directory dials refresh when status
  entries expire. `ka9q_expires_idle_ssrcs_and_caps_max_workers` uses a
  250 ms timeout and `max_workers = 1`, and asserts a capped second SSRC,
  expired workers and statuses, and an empty live-dial list. That test
  passed.
- `snr_2500_estimator_is_accurate_at_high_and_low_snr` now runs both
  rectangular and GFSK `BT=1.0` at `+20`, `+10`, and `−18 dB`
  (`deep_snr.rs` lines 3618–3640). That test passed. The estimator itself
  is unchanged; the VK5QI clip still reports `+8.9 dB`.

**Still true on this head:**
- `estimate_snr_2500_db()` math, the `[-96, +96] Hz` quiet-bin window, and
  the `< 4` bin fallback are unchanged (`deep_snr.rs` lines 2414–2519).
- `cargo test -p ohf-phy -p ohf-igate -p ohf-decode --release --locked -- --test-threads=1`:
  134 passed (ohf-decode 38, ohf-igate 24, ohf-phy 61+9+1+1). Workspace
  clippy `--all-targets --locked -- -D warnings` exited 0. Cargo still
  prints the pre-existing unused `chrono` manifest warning on `ohf-igate`.
  Python suites were not re-run; this follow-up changes only the two Rust
  files. GitHub CI on `eaa313c`: Linux native, ARM64 NEON, Linux x86_64,
  Arch, and Linux ARM64 Pi succeeded. Windows x64 and Python were still
  running, and macOS ARM64 was still queued.

**Findings:**
- **Low:** skipped or incomplete ka9q RTP packets `continue` without
  housekeeping (`main.rs` lines 3107–3146). Housekeeping is what expires
  idle workers and flushes the 100 ms reorder hold (`main.rs` lines
  2993–3001 and 3076–3084). A probe held mono seq 3 waiting for missing
  seq 2, then sent only ignored stereo RTP every 10 ms for 400 ms. The
  late seq 2 still filled the hole: `rtp_gaps == 0`. The same stall keeps
  an idle worker alive while only skipped SSRCs keep the queue busy. A
  later packet on an accepted SSRC, a new-worker cap check, or a 50 ms
  empty-queue wait runs housekeeping again. Call housekeeping on those
  skip paths, and add a regression that fails when ignored RTP continues
  past the reorder hold.
- **Low:** a new status SSRC is dropped with no log when the status map is
  full (`main.rs` lines 2849–2851). Default cap is 256. RTP for that SSRC
  then waits on the missing-status path. Log the drop, or expire the
  oldest idle status entry to make room.
- The two-signal `+10 dB` bias of about 1.2 dB from the `0040e09` notes is
  unchanged.

### Recheck at `5a9ff5a` (2026-12-28)

Head moved from `eaa313c` to `5a9ff5a` (`fix(ohf-decode): run ka9q
housekeeping on skipped RTP paths and evict/warn on full status map`).
The follow-up is 1 commit, 1 file, +280/−85. The PR is now 3 commits,
8 files, +2421/−227 versus `main` (`0cdda94`). Review only: the feature
branch was not edited. Checks below ran on this review host with
cargo/rustc 1.100.1.

**Closed from the `eaa313c` review:**
- Housekeeping now runs at the start of every ka9q loop iteration,
  including skipped and incomplete RTP (`main.rs` lines 3120–3130).
  Reorder flush still happens on every housekeeping call, before the
  prune-interval gate (`main.rs` lines 3045–3050).
  `ka9q_housekeeping_runs_while_ignored_stereo_rtp_keeps_queue_busy`
  holds mono seq 3, floods ignored stereo RTP for 220 ms, then sends
  late seq 2, and asserts `rtp_gaps == 1`, `zero_filled_samples == 240`,
  and `rtp_out_of_order == 1`. That test passed.
- A full status map now evicts the oldest entry whose `last_seen` is past
  the idle timeout, and otherwise logs once and drops the new SSRC
  (`main.rs` lines 2754–2773 and 2930–2937). Existing SSRC updates still
  succeed while the map is full. `ka9q_status_map_evicts_oldest_idle_entry_when_full`
  passed.

**Still true on this head:**
- Gap fill, reorder, CLI rejection, worker cap, and the GFSK SNR test
  from the `eaa313c` recheck are unchanged in behavior. The rebuilt
  release binary still exits 2 for `--ka9q 127.0.0.1 --dial 14.085M`.
  VK5QI's clip still reports `snr=+8.9 dB`.
- `cargo test -p ohf-phy -p ohf-igate -p ohf-decode --release --locked -- --test-threads=1`:
  136 passed (ohf-decode 40, ohf-igate 24, ohf-phy 61+9+1+1). Workspace
  clippy `--all-targets --locked -- -D warnings` exited 0. Cargo still
  prints the pre-existing unused `chrono` manifest warning on `ohf-igate`.
  Python suites were not re-run; this follow-up changes only
  `ohf-decode/src/main.rs`. GitHub CI on `5a9ff5a` was still in progress
  at the start of this recheck: Linux native, ARM64 NEON, Windows x64,
  Linux x86_64, Arch, Linux ARM64 Pi, and Python running; macOS ARM64
  queued.

**Findings:**
- **Low:** status-map eviction ignores live workers. Housekeeping keeps a
  status entry while its worker exists (`main.rs` lines 3078–3080), but
  `insert_ka9q_status_capped` evicts any entry whose `last_seen` is past
  the idle timeout (`main.rs` lines 2762–2769). If the map is full and
  radiod status for an active SSRC pauses for 180 s while RTP continues,
  a new SSRC can evict that status. Later RTP for the evicted SSRC then
  hits the missing-status path and is dropped (`main.rs` lines 3136–3146).
  Skip eviction for SSRCs that still have a worker, matching the
  housekeeping keep rule.
- The two-signal `+10 dB` bias of about 1.2 dB from the `0040e09` notes is
  unchanged.

### Recheck at `23bfce5` (2026-12-28)

Head moved from `5a9ff5a` to `23bfce5` (`fix(ohf-decode): protect
live-worker SSRCs from status-map eviction`). The follow-up is 1 commit,
1 file, +33/−9. The PR is now 4 commits, 8 files, +2445/−227 versus
`main` (`0cdda94`). Review only: the feature branch was not edited.
Checks below ran on this review host with cargo/rustc 1.100.1.

**Closed from the `5a9ff5a` review:**
- Status entries now carry `has_active_worker` (`main.rs` lines
  2581–2584). Eviction skips any entry with that flag set
  (`main.rs` lines 2763–2769). Worker creation sets the flag
  (`main.rs` lines 3206–3209), status updates preserve it
  (`main.rs` lines 2776–2818), and housekeeping refreshes it from the
  live worker map (`main.rs` lines 3082–3086).
  `ka9q_status_map_evicts_oldest_idle_entry_when_full` now marks SSRC 1
  active after its status goes idle, asserts a new SSRC is refused, then
  clears the flag and asserts SSRC 1 is evicted. That test passed.

**Still true on this head:**
- Housekeeping still runs on every ka9q loop iteration, including skipped
  RTP. Gap fill, reorder, CLI rejection, and the GFSK SNR test are
  unchanged. VK5QI's clip still reports `snr=+8.9 dB`.
- `cargo test -p ohf-phy -p ohf-igate -p ohf-decode --release --locked -- --test-threads=1`:
  136 passed (ohf-decode 40, ohf-igate 24, ohf-phy 61+9+1+1). Workspace
  clippy `--all-targets --locked -- -D warnings` exited 0. Cargo still
  prints the pre-existing unused `chrono` manifest warning on `ohf-igate`.
  Python suites were not re-run; this follow-up changes only
  `ohf-decode/src/main.rs`. GitHub CI on `23bfce5`: Linux native, ARM64
  NEON, Python, Windows x64, Linux x86_64, Arch, and Linux ARM64 Pi
  succeeded. `Build & Smoke-Test macOS ARM64` was cancelled at 9:00 AM PT
  with `runner_id` 0 and no steps. `Publish Multi-Platform GitHub Release`
  was skipped. PR #170 merged at 9:01 AM PT as `9aa84b2`.

**Findings:**
- No new defect in this follow-up. The two-signal `+10 dB` bias of about
  1.2 dB from the `0040e09` notes is unchanged.

## PR #172 (Kenwood CAT DATA PTT, rigctld T 3 fallback, and USB rig presets): review notes (2026-12-28)

Reviewed `fix/kenwood-ts590s-cat-data-ptt` at `ccb3c81`
against `main` (`72827fc`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 1 commit, 13 files, +653/−53. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- Kenwood PC Control manuals match the new CAT DATA bytes. TS-590S/SG `TX`
  with no P1 is MIC SEND; `TX1;` is DATA SEND (ACC2/USB); `RX;` returns to
  receive. TS-890S `TX1;` is DATA SEND/PKS and `RX;` is the same unkey.
  TS-590S Menu #62 is USB CAT baud and #63 is DATA modulation line
  (`ACC2`/`USB`, default `ACC2`). TS-590SG uses #68/#69 the same way.
  `KenwoodCatPtt::cat_ptt_bytes` sends `TX1;` / `RX;` for `CatData` and
  keeps `TX;` / `RX;` for the default `Cat` mode (`ptt.rs` lines
  1413–1421). Direct Kenwood default stays `kenwood_ptt_mode = "cat"` and
  `kenwood_baud = 38400` (`config.rs` lines 456–457).
- Hamlib `rigctl -l` on this host (4.5.5) lists the new preset IDs:
  TS-590S `2031`, TS-590SG `2037`, TS-890S `2041`, IC-7300 `3073`,
  IC-705 `3085`, FT-710 `1049`, FT-DX10 `1042`, FT-991 `1035`, Flex
  `2036`. Hamlib 4.7.0 model pages match. Kenwood `kenwood_set_ptt`
  maps `RIG_PTT_ON_DATA` to `TX1` and `RIG_PTT_OFF` to `RX`. Host
  Hamlib is 4.5.5; the Windows bundle documented in `WINDOWS.md` is
  4.7.2.
- `is_tcp_rig_path()` treats `/dev/...` and `\...` as serial, so
  `/dev/serial/by-path/pci-0000:00:14.0-usb-0:2:1.0-port0` is not TCP
  (`config.rs` lines 142–149). USB presets match any non-TCP path with
  the preset model and baud (`config.rs` lines 1146–1148). Applying a
  USB preset clears a leftover TCP `rig_path` (`ui.rs` lines 4543–4548).
- GUI Setup loaded `kenwood_ptt_mode=cat_data` and baud `115200`, showed
  **CAT DATA (TX1;/RX;)**, listed all four PTT methods, and the CAT DATA
  hover named Menu #63/#69 = USB. Managed `rigctld` showed **Detected...**
  and all nine radio presets, including FT-991/A after scrolling.
- Supervisor maps `cat_data`/`tx1` to `--kenwood-ptt-mode cat_data`
  (`supervisor.rs` lines 905–911). Native `ohf-modemd` accepts `tx1`,
  `TX1`, and ` CAT_DATA `. Transient `RPRT -5` on both `T 3` and `T 1`
  does not latch DATA PTT off; poll reconnect and `close()` reset the
  latch (`ptt.rs` lines 660 and 803; `rig_io.py` lines 3034 and 3097).
  Transport errors keep `possibly_keyed` so unkey still retries.
- `cargo test --workspace --release --locked`: all passed (`ohf-app` 188,
  `ohf-gui` 34, `ohf-modemd` 91+10, `ohf-rig` 53+14, `ohf-tui` 36 with 1
  ignored, plus the rest of the workspace). Workspace clippy
  `--all-targets --locked -- -D warnings` exited 0. Cargo still prints
  the pre-existing unused `chrono` manifest warning on `ohf-igate`.
  Python suites `test_gui_telemetry_and_cat.py`, `test_cat_qsy.py`,
  `test_tx_queue_safety.py`, `test_phase3.py`,
  `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`,
  `test_wave4_l2_v2.py`, `test_header_consistency.py`,
  `test_m2_review_hardening.py`, and `test_m3_review_hardening.py`
  passed. GitHub CI on `ccb3c81`: Linux native, ARM64 NEON, Python,
  Windows x64, Linux x86_64, Arch, Linux ARM64 Pi, and macOS ARM64
  succeeded. macOS ARM64 finished at 1:34 PM PT. `Publish Multi-Platform
  GitHub Release` was skipped. PR #172 is still open and
  `mergeable_state` is `clean`.

**Findings:**
- **Medium:** `T 3` is latched unsupported whenever `T 3` returns
  `RPRT != 0` and fallback `T 1` returns `RPRT 0` (`ptt.rs` lines
  681–686; `rig_io.py` lines 2974–2979). The comment only excludes the
  case where both commands fail, such as radio-off `RPRT -5`. A mock
  that answered `T 3` with `RPRT -5` and `T 1` with `RPRT 0` keyed, then
  latched DATA PTT off. The next TX sent `T 1` only. Seen commands:
  `T 3`, `T 1`, `T 0`, `T 1`, `T 0`. The existing tests cover `T 3`
  `RPRT -1` then `T 1` `RPRT 0`, and `RPRT -5` on both, and miss this
  mixed case (`test_gui_telemetry_and_cat.py` lines 867–910; `ptt.rs`
  lines 1920–1983). Latch only on a permanent `T 3` rejection such as
  `RPRT -1` / `RPRT -11`, or retry `T 3` after a later successful
  unkey. Add a regression where `T 3` returns `-5`, `T 1` returns `0`,
  and the following TX still sends `T 3`.
- **Low:** Python `--kenwood-ptt-mode` choices are `cat`, `cat_data`,
  `rts`, `dtr` (`cli.py` lines 234–238). `tx1`, `CAT_DATA`, `TX1`, and
  ` cat_data` exit 2. Native modemd and the supervisor accept `tx1` and
  trim/lowercase. Accept the same aliases in the Python CLI, or stop
  documenting `tx1` as a shared config value.
- **Low:** `ohf-tui` Setup has `PttKind` and Kenwood port, and never
  reads or writes `kenwood_ptt_mode`. A TUI operator cannot select
  **CAT DATA**. Saving from TUI keeps a value already in `client.toml`,
  but a fresh TUI setup stays on `TX;`. Add a Kenwood PTT method field
  next to the existing Kenwood port row.
- **Low:** Python serial open still raises the raw pyserial error. A
  chmod-000 path produced
  `could not open port ... Permission denied` with no FLRIG/WSJT-X or
  `dialout`/`uucp` hint. Native `open_serial_lines_low` appends that
  hint (`ptt.rs` lines 1072–1084). Mirror the hint in
  `_open_serial_lines_low`.
- **Low:** `docs/16-gui-operator-guide.md` Step 3 names
  **CAT DATA (TX1;/RX;)** and omits TS-590S Menu #62/#63 and TS-590SG
  Menu #68/#69. `WINDOWS.md` lines 130–131 document those menus. Put
  the same menu numbers in the GUI operator guide.
- **Low:** Native Kenwood mode parsing maps any unknown string to
  `Cat` (`main.rs` lines 452–456; `config_file.rs` lines 413–417;
  `supervisor.rs` lines 905–909). A typo such as `cat-data` silently
  keys MIC SEND. Reject unknown modes at config load and daemon start.

## PR #172 recheck (`fix/kenwood-ts590s-cat-data-ptt` @ `344dc3b`)

Head moved from `ccb3c81` to `344dc3b` (`Address PR #172 review
findings: T 3 rejection codes, TUI mode, strict parsing, Python
hints`). The follow-up is 1 commit, 10 files, +405/−55. The PR is now
2 commits, 14 files, +1031/−81 versus `main` (`72827fc`). Review only:
the feature branch was not edited. Checks below ran on this review
host with cargo/rustc 1.100.1.

**Closed from the `ccb3c81` review:**
- Mixed `T 3` `RPRT -5` then `T 1` `RPRT 0` no longer latches DATA PTT
  off. Latch now requires a successful `T 1` and a permanent Hamlib
  code: `-1` `RIG_EINVAL`, `-4` `RIG_ENIMPL`, `-9` `RIG_ERJCTED`, or
  `-11` `RIG_ENAVAIL` (`ptt.rs` lines 601–606 and 687–697;
  `rig_io.py` lines 2886–2890 and 2977–2987). Live Rust and Python
  probes both saw `T 3`, `T 1`, `T 0`, `T 3`, `T 0` and kept DATA PTT
  enabled. Permanent `-1` still fell back and latched: next TX sent
  `T 1` only. Both-fail `RPRT -5` left DATA PTT enabled and the next
  TX sent `T 3` and keyed. The new mixed-case regressions are
  `ptt.rs` lines 2060–2094 and
  `test_gui_telemetry_and_cat.py` lines 955–978.
- Python `--kenwood-ptt-mode` now trims, lowercases, and accepts
  `tx1` / `CAT_DATA` / whitespace, canonicalizing to `cat_data`
  (`cli.py` lines 180–188). `cat-data` still exits 2.
- `ohf-tui` Setup now has **Kenwood PTT Method** after the Kenwood
  port row (`app.rs` lines 160 and 1389–1397). A portable TUI session
  showed `CAT (TX;/RX;)`, Enter cycled to `CAT DATA (TX1;/RX;)`, and
  Save wrote `kenwood_ptt_mode = "cat_data"`.
- Python serial open now appends the same busy/denied hint as native
  (`rig_io.py` lines 3425–3502). A chmod-000 path included
  `dialout`/`uucp`.
- `docs/16-gui-operator-guide.md` line 142 now names TS-590S Menu
  #62/#63 and TS-590SG Menu #68/#69.
- Unknown native `kenwood_ptt_mode` is rejected instead of becoming
  `cat`. `KenwoodPttMode::parse` errors (`ptt.rs` lines 1384–1393),
  `config_file.rs` lines 411–418 reject a file typo, `main.rs` lines
  754–757 exit 2, and supervisor start fails for Kenwood
  (`supervisor.rs` lines 948–951). Live `ohf-modemd --ptt kenwood
  --kenwood-ptt-mode cat-data` exited 2. ` TX1 ` still opened far
  enough to fail later on `/dev/null`.

**Latch codes and a real Kenwood rejection:**
- Hamlib `rig_errcode_e` matches the four latch codes. Dummy
  `rigctld` `T 3` still returns `RPRT -1`, which is permanent and
  still falls back. Host Hamlib 4.5.5 reports TS-590S PTT as
  `Rig capable (Mic/Data)`, so `T 3` is not remapped to `T 1`.
  `kenwood_set_ptt` sends `TX1` for `RIG_PTT_ON_DATA`. A Kenwood
  `?;` reply becomes `-RIG_ERJCTED` (`-9`) after Hamlib retries.
  TS-590S/SG `TX1;` is DATA SEND, so a radio that rejects DATA PTT
  still falls back to `T 1` on that same TX. Live probes of `-9`
  then `T 1` `RPRT 0` keyed and latched, so the next TX sent `T 1`
  only. Kenwood also uses `?;` when a valid command is not executed
  in the current radio state; Hamlib retries that reply before
  returning `-9`.

**Still true on this head:**
- Direct Kenwood default remains `kenwood_ptt_mode = "cat"`. Transient
  `RPRT -5` or `-6` on `T 3` with `T 1` `RPRT 0` retries `T 3` next
  TX. Transport errors still keep DATA PTT enabled.
- `cargo test -p ohf-app -p ohf-gui -p ohf-modemd -p ohf-rig -p ohf-tui --release --locked`:
  all passed (`ohf-app` 188, `ohf-gui` 34, `ohf-modemd` 92+10,
  `ohf-rig` 53+14, `ohf-tui` 36 with 1 ignored). Workspace clippy
  `--all-targets --locked -- -D warnings` exited 0. Cargo still
  prints the pre-existing unused `chrono` manifest warning on
  `ohf-igate`. Python suites `test_gui_telemetry_and_cat.py`,
  `test_cat_qsy.py`, `test_tx_queue_safety.py`, `test_phase3.py`,
  `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`,
  `test_wave4_l2_v2.py`, `test_header_consistency.py`,
  `test_m2_review_hardening.py`, and `test_m3_review_hardening.py`
  passed on rerun after host-load and `cursor-port-probe` collisions
  on the first pass. GitHub CI on `344dc3b`: Linux native, ARM64
  NEON, Python, Windows x64, Linux x86_64, Arch, and Linux ARM64 Pi
  succeeded. Windows finished at 2:15 PM PT. Attempt 1 of
  `Build & Smoke-Test macOS ARM64` was cancelled at 2:17 PM PT with
  `runner_id` 0 and no steps. `Publish Multi-Platform GitHub Release`
  was skipped. Attempt 2 of the cross-platform workflow started at
  2:18 PM PT, and macOS ARM64 was still queued when these notes were
  written. That is not an all-green result. PR #172 is still open
  and `mergeable_state` is `unstable`.

**Findings:**
- No remaining finding from the `ccb3c81` review, and no new defect
  in this follow-up.

## PR #173 (OHFD BUSY lockout removal and quiet tone0 selection): review notes (2026-12-28)

Reviewed `fix/ohfd-tx-busy-and-quiet-tone0` at `9abba8b`
against `main` (`72827fc`). Do the fixes on that feature branch. Every fix
gets a regression test that fails without the fix. Review only: the feature
branch was not edited. The change is 1 commit, 5 files, +313/−34. Checks
below ran on this review host with cargo/rustc 1.100.1.

**Verified correct:**
- Passband BUSY defaults are `f_lo_hz=300` and `f_hi_hz=2700`
  (`busy.rs` lines 95–96). Narrow mode excludes `ohfd_center ± 120 Hz`,
  so default Narrow BUSY is `300–2480 Hz`. Wide BUSY is `300–2700 Hz`.
  The engine comment at `engine.rs` lines 6314–6317 matches those
  ranges. The PR body Wide range `300–2800 Hz` is wrong and is not a
  code defect.
- `check_ohfd_tx_allowed` no longer reads `is_channel_busy()`. Remaining
  refusals are unattended, `tx_hold`, stopping, `calibrating_tx` or
  `is_tx_active()`, non-`Idle` link state, `busy_hold_started`, and
  bandplan (`engine.rs` lines 6318–6362). A live probe with an
  always-busy rig allowed `2600 Hz` and still refused TX Hold, TX
  active, calibrate, Connected, queued busy-hold, stop, unattended, and
  a phone-band dial. The same probe queued an L2 datagram and confirmed
  L2 still holds TX while `is_channel_busy()` is true. Auto-CQ still
  defers on `channel_busy && !ignore_busy` (`state.rs` lines 8174).
- Repeat and Band-Hop no longer defer on `state_flags::BUSY` or
  `channel_busy` (`state.rs` lines 6087 and 6824). Repeat still defers
  on PTT, RX_SYNC, and queued L2 TX. A FakeDaemon probe transmitted
  Repeat and Band-Hop with BUSY asserted, and Repeat still held off
  for PTT and RX_SYNC. Restoring the old BUSY check made
  `check_ohfd_tx_allowed_permits_tx_when_channel_is_busy_and_still_enforces_safety_guards`
  fail. Restoring the old Repeat BUSY mask made
  `ohfd_repeat_transmits_while_channel_busy_is_asserted` fail.
- GUI blank Offset Hz, TUI `/ohfd tx`, Repeat `Random`, and Band-Hop
  send `offset_hz: None` (`deep_snr_tab.rs` lines 810–811;
  `ohfd_seq.rs` line 167; `state.rs` line 6899). An explicit offset
  bypasses the quiet picker: offset `12` landed at `2612 Hz`. Missing
  or >10 s stale spectrum falls back to a uniform offset in
  `[-80, +80-bw]` and does not refuse TX. Disable and `center_hz`
  change clear the EMA. Waterfall bin 0 is `-100 Hz` and bin 128 is
  `0 Hz`. A peak at `0 Hz` kept every OHFD30 pick off that tone. The
  occupied `[-80, +5]` case picked `10–30`, matching the new unit test.
- `shared` and `shared_bg` are the same `Arc<Mutex<SharedState>>`.
  Python has no `OHFD_TX` path. `ignore_busy` still does not change
  `check_ohfd_tx_allowed`.
- `cargo test -p ohf-l2 -p ohf-modemd -p ohf-app --release --locked`
  passed 457 tests (`ohf-app` 188, `ohf-l2` 114+4+34+2+13,
  `ohf-modemd` 92+10). Workspace clippy `--all-targets --locked --
  -D warnings` exited 0. Cargo still prints the pre-existing unused
  `chrono` manifest warning on `ohf-igate`. Python suites
  `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`,
  `test_wave4_l2_v2.py`, `test_header_consistency.py`,
  `test_m2_review_hardening.py`, and `test_m3_review_hardening.py`
  passed. `test_phase3.py` passed on rerun after a `cursor-port-probe`
  Winlink collision and a later dead-peer `CONNECTING` timeout. This
  PR does not touch those Python files. GitHub CI on `9abba8b`: Linux
  native, ARM64 NEON, Python, Windows x64, Linux x86_64, Arch, Linux
  ARM64 Pi, and macOS ARM64 succeeded. macOS ARM64 finished at
  1:43 PM PT. `Publish Multi-Platform GitHub Release` was skipped.
  PR #173 is still open and `mergeable_state` is `clean`.

**Findings:**
- **High:** `OHFD_TX` still refuses while the channel is busy.
  `api_srv.rs` lines 1403–1404 return early when
  `engine.is_tx_held()`. `is_tx_held()` is L2 LBT, not the operator
  TX Hold flag: with `ignore_busy` false it is
  `is_channel_busy() || is_burst_active()` (`engine.rs` lines
  6463–6469 and 6156–6157; `backend.rs` lines 186–187). A live
  `OHFD_TX` probe with an always-busy rig, `ignore_busy=false`, and
  TX Hold off returned
  `{"ok":false,"error":"TX Hold is active"}` and keyed 0 times.
  `check_ohfd_tx_allowed(2600)` was already `Ok` on that same engine.
  The same probe with `ignore_busy=true` returned `ok:true` and keyed
  once, so Override BUSY is the remaining way through. GUI Transmit,
  TUI `/ohfd tx`, Repeat, and Band-Hop all send this API command.
  Repeat treats `"TX Hold is active"` as fatal (`state.rs` lines
  565 and 6309–6318), so a busy-channel Repeat stops instead of
  retrying. The new tests call `check_ohfd_tx_allowed` or a
  FakeDaemon and never exercise this API gate (`engine.rs` line
  22503; `lib.rs` line 3769). Drop the `is_tx_held()` early refusal
  for `OHFD_TX`, or replace it with `is_tx_hold()` plus the remaining
  `check_ohfd_tx_allowed` guards. Add an API regression that keys
  `OHFD_TX` while `is_channel_busy()` is true and `ignore_busy` is
  false.
- **Low:** Auto `tone0` never selects the top of the advertised
  `[-80, +80-bw]` span for OHFD60 and OHFD120. The 2 Hz scan uses
  `n_steps = floor(span/2)+1` (`ohfd.rs` lines 486–491). OHFD30
  reaches `+30`. OHFD60 candidates stop at `+54` (max `+55`).
  OHFD120 candidates stop at `+66` (max `+67.5`). A spectrum that
  was quiet only at `>= +55 Hz` made OHFD60 pick `48–54`, whose
  25 Hz slices still overlap the loud region below `+55`. Include
  `max_off` as the last candidate.
- **Low:** Operator docs still say OHFD TX needs a clear channel /
  `BUSY` off, and the GUI guide still calls blank Offset Hz
  "automatic random spread" (`docs/21-ohfd-deep-snr-and-igate-guide.md`
  line 101; `docs/16-gui-operator-guide.md` line 275;
  `docs/15-daemon-ipc-and-telemetry.md` line 86). After the High
  gate is fixed, update those lines to the new idle-link rule and
  quiet-slice auto offset.

## PR #173 recheck at `902e69d` (2026-12-28)

Rechecked `fix/ohfd-tx-busy-and-quiet-tone0` at `902e69d`
against `main` (`72827fc`) and the follow-up diff `9abba8b..902e69d`.
Review only: the feature branch was not edited. The follow-up is 5
files, +119/−9. Full PR is 2 commits, 8 files, +428/−39. Checks below
ran on this review host with cargo/rustc 1.100.1.

**Verdict: ready** on the three prior findings. All three are closed
in code, tests, and the three operator docs. No new code defect was
found. GitHub CI on `902e69d` is green after the Linux ARM64 NEON
rerun. The first ARM64 attempt failed on a known timing flake, not a
follow-up regression.

**Prior findings:**
- **High: closed.** `OHFD_TX` now refuses on `engine.is_tx_hold()`
  (`api_srv.rs` lines 1403–1404). `is_tx_hold()` reads the operator
  `tx_hold` flag (`engine.rs` lines 6414–6416). `is_tx_held()` remains
  L2 LBT: `is_rx_active()` when `ignore_busy` is false, which is
  `is_channel_busy() || is_burst_active()` (`engine.rs` lines
  6463–6469; `backend.rs` lines 186–187). No remaining `OHFD_TX`
  caller uses `is_tx_held()`. `check_ohfd_tx_allowed` still refuses
  unattended, `tx_hold`, stopping, calibrate/TX active, non-`Idle`
  link, `busy_hold_started`, and bandplan, and still does not read
  `is_channel_busy()` (`engine.rs` lines 6318–6362). Repeat still
  treats `"TX Hold is active"` as fatal (`state.rs` lines 564–565),
  which is now the operator flag rather than a busy-channel LBT
  refusal. GUI Transmit, TUI `/ohfd tx`, Repeat, and Band-Hop still
  send `OHFD_TX` and no longer defer on `state_flags::BUSY` or
  `channel_busy` (`state.rs` lines 6087 and 6824; `deep_snr_tab.rs`
  lines 796–817; `commands.rs` lines 1192–1205). Auto-CQ still
  defers on BUSY (`state.rs` lines 8166–8174).
  `ohfd_tx_succeeds_while_channel_busy_is_true_and_refuses_tx_hold`
  keys `OHFD_TX` with an always-busy rig, `ignore_busy=false`, and
  TX Hold off, then refuses after `set_tx_hold(true)`. Restoring
  `is_tx_held()` made that test fail with
  `{"ok":false,"error":"TX Hold is active"}`. A remaining-guards
  probe on the same busy rig still refused unattended, TX Hold,
  calibrate, Connected, queued busy-hold, stop, and an enforced
  14.250 MHz phone-band dial.
- **Low: closed.** `pick_quiet_offset_hz()` now appends exact
  `max_off` after the 2 Hz scan (`ohfd.rs` lines 486–492). OHFD30
  candidates are `-80..=+30`, OHFD60 `-80,-78,..,+54,+55`, OHFD120
  `-80,-78,..,+66,+67.5`. No candidate overshoots `max_off`. The
  top-edge cases pick `+55.0` and `+67.5`. Restoring the old
  `n_steps = floor(span/2)+1` loop made the OHFD60 case pick `+54`.
- **Low: closed.** `docs/21` lines 99 and 101, `docs/16` line 275,
  and `docs/15` line 86 now say idle link, TX Hold, quiet-slice auto
  offset, and that passive passband BUSY does not block OHFD TX.
  No remaining operator-doc line requires a clear channel or calls
  blank Offset Hz "automatic random spread".

**ARM64 NEON CI failure:**
- Job `Linux ARM64 (NEON) Rust Tests & Clippy` on `902e69d` failed
  at 2:41 PM PT:
  https://github.com/NT7S/open-hf-2800/actions/runs/52400692291/job/162088065035
  Clippy on aarch64 succeeded. Workspace tests failed in
  `tests::ohfd_repeat_infinite_cycle_survives_transient_errors_and_wraps_past_first_cycle`
  (`ohf-app` `lib.rs` line 3091, `sent_count` 4 versus 5). `ohf-app`
  lib result: 188 passed, 1 failed.
- The follow-up `902e69d` does not touch `ohf-app`. The first PR
  commit `9abba8b` added a BUSY Repeat test and did not change this
  cycle test. The same job succeeded on `9abba8b` and on base
  `72827fc`. The identical `sent_count` 4 versus 5 failure already
  appeared as an ARM64 flake on PR #152 (`cf047c9`) and PR #156
  (`bb25608`). Linux Native CI on `902e69d` ran the same `ohf-app`
  tests and succeeded. Ten local release reruns of the failing test
  passed. This is a timing flake, not a defect introduced by the
  follow-up. Attempt 2 of the same job succeeded at 3:07 PM PT:
  https://github.com/NT7S/open-hf-2800/actions/runs/52400692291/job/162101182040
  Clippy and workspace tests on aarch64 both succeeded on that rerun.

**Tests and CI:**
- `cargo test -p ohf-l2 -p ohf-modemd -p ohf-app --release --locked`
  passed 458 tests (`ohf-app` 188, `ohf-l2` 114+4+34+2+13,
  `ohf-modemd` 93+10). Workspace clippy `--all-targets --locked --
  -D warnings` exited 0. Cargo still prints the pre-existing unused
  `chrono` manifest warning on `ohf-igate`. The follow-up does not
  touch Python; local Python suites were not rerun. GitHub CI on
  `902e69d`: Linux native succeeded at 2:46 PM PT; Python succeeded
  at 2:49 PM PT; Linux ARM64 Pi succeeded at 2:43 PM PT; macOS ARM64
  succeeded at 2:44 PM PT; Linux x86_64 succeeded at 2:45 PM PT; Arch
  succeeded at 2:45 PM PT; Windows x64 succeeded at 2:50 PM PT.
  Linux ARM64 NEON failed at 2:41 PM PT and succeeded on rerun at
  3:07 PM PT. `Publish Multi-Platform GitHub Release` was skipped at
  2:50 PM PT. PR #173 merged at 3:17 PM PT as `4b73b28`.

## PR #174 (pre-v1.0 Deep-SNR schema rework): review notes (2026-12-28)

Reviewed `feat/ohf002-pre-v1-schemas` at `ae14f8b389917fe977f6c87ba600f6c72dbe2e83`
against `main` (`5eb158bceb2648d89aa9b3b3d8d807a54cd6a248`). Do the fixes on
that feature branch. Every fix gets a regression test that fails without the
fix. Review only: the feature branch was not edited. The change is 1 commit,
27 files, +2984/−701. Checks below ran on this review host with cargo/rustc
1.100.1. GitHub CI on `ae14f8b` was re-read from the Checks API before
recording.

**Verdict: not ready.** Schema 5 POTA Top-12 packing collides for JP, FR, IT,
and ES, so those parks go on air as CA, GB, DE, and AU.

**Verified correct:**
- Schemas 0, 3, and 4 pack/unpack arms and C `beacon` / `aprs_telem` /
  `short_text` helpers are byte-identical to `main`. Golden vectors
  `schema0_beacon_ohfd30`, `schema3_aprs_telem_ohfd30`, and
  `schema4_short_text_ohfd60` keep the same `info_15b_hex` and
  `symbols_172` as `main`.
- Schema 1 piecewise altitude: `15980 m` → raw 799 → `15980`; `15990 m` →
  raw 800 → `16000`; `16000 m` → raw 800; `42640 m` → raw 1022. N/A is
  1023. Independent formula, Rust probe, and C encoder agree. Weather
  `temp_tenths_c` `-450..=820` packs with `(shifted+2)/5` and unpacks
  `raw*5-450`, including `-12.5 °C`. Directory keeps `-12.5`.
- Schema 5 frequency table has 21 segments and 32,322 channels, matching
  `OHFD_SPOT_FREQ_COUNT` and `spec/tables/ohfd_tables.json`. Every channel
  round-trips. `28.2001 MHz` is out of table; `28.2000` and `28.3000` map.
  Reserved `freq_idx` 32322..=32766 is rejected on unpack.
- Activity partitions other than the Top-12 pack bug are contiguous: US
  `0x00000–0x0FFFF`, global `0x40000–0x4FFFF`, SOTA `0x50000–0x7BFFF`
  (`0..=180223`), WWFF `0x7C000–0x7EFFF`, CQ/slots/`OHF2800`/`SEE_TEXT`,
  reserved, `0x7FFFF` None. CA/GB/DE/AU and PL/NL/SE/NZ pack and unpack.
- Schema 1 decode JSON sets `gps_even_sec`, `gps_live`, and `gps_stale`.
  Stale and no-fix emit `gps_even_sec: null` and `gps_live: false`.
  SondeHub refuses stale and no-fix and snaps a live `:48` stamp from
  `20:00:00Z` to `19:59:48Z`. APRS skips `gps_live == false`. Year, leap
  day, and January rollover snaps matched: `2026-12-31T23:59:55Z` + sec 2
  → `2027-01-01T00:00:02Z`; `2024-02-29T23:59:50Z` + sec 0 →
  `2024-03-01T00:00:00Z`; `2026-01-01T00:00:10Z` + sec 58 →
  `2025-12-31T23:59:58Z`.
- Schema 7.2 ExtendedCall suffix guard concatenates header callsign and
  suffix, then `is_own_base_callsign`. The daemon test refuses
  `N0UNIT`+`XYZ`. APRS forwards 7.2 and skips 7.0/7.1/7.3–7.7.
- Python has no OHFD encoder; `modem/open_hf_l2/cli.py` documents that
  Deep-SNR is modemd-only. This PR does not touch `modem/`. GUI and TUI
  OHFD TX remain Beacon and Short Text, same as `main`. Heard-list
  summaries for the new kinds live in `ohf-app`.
- `python3 spec/verify_cleanroom.py` PASS (11 schema vectors × 3 tiers).
  `gcc -std=c99 -Wall -Wextra -Werror` C harness printed 11 vectors.
  `node web/ohfd-tx/test_wasm.mjs` PASS on the committed wasm (11 golden
  + 7 reject tests). Cleanroom `pack_ohfd_payload38` copies the same
  formulas as Rust/C, so it is not an independent oracle.

**Findings:**
- **High:** Schema 5 POTA Top-12 `activity_ref` pack uses
  `0x10000 | ((entity_idx as u32) << 14) | num` (`deep_snr.rs` line 488).
  `entity_idx >= 4` sets bit 16, which is already set by `0x10000`, so
  JP/FR/IT/ES (`idx` 4..=7) pack as CA/GB/DE/AU. Unpack uses
  `(v - 0x10000) >> 14` and is consistent with a correct pack. Live Rust
  probe: `JP-0123` packs `0x1007B` (intended `0x2007B`) and unpacks
  `CA-0123`; `FR-0123` → `GB-0123`; `IT-0123` → `DE-0123`; `ES-0123` →
  `AU-0123`. Frame round-trip of `JP-0123` returns `CA-0123`. The same
  `|` formula is in C `OHFD_ACT_POTA_ENTITY` (`ohf_deep_encode.h` line 59)
  and JS `parseActivityRef19` (`ohfd-audio.js` line 48). Golden vectors
  and unit tests only use `US-3186`, so CI stays green. Regression:
  `parse_str("JP-0123").pack_19() == 0x2007B` and a Schema 5 frame
  round-trip that still displays `JP-0123`; matching C and JS checks.
- **Medium:** Browser Schema 7.1 TX hardcodes `needsMask: 5`,
  `headcountBucket: 3`, `batteryDv: 120`, `netFreqHz: 146520000`,
  `netMode: 0` (`web/ohfd-tx/index.html` line 550). Only severity comes
  from the UI. An operator cannot send a real sitrep from that page.
  Regression: encode 7.1 from the page fields and assert needs, headcount,
  battery, and net freq match the controls.
- **Medium:** `OHFD_TX` Schema 1 JSON with `gps_live: true` and no
  `gps_even_sec` becomes `LiveEvenSec(0)` (`ohfd.rs` lines 451–452). That
  fabricates a live UTC stamp of second 0, which SondeHub will then snap
  and merge. WASM does the same when `gpsLive` is set and seconds are
  blank (`ohfd-audio.js` lines 140–141). Regression: JSON
  `{"gps_live": true}` without `gps_even_sec` is refused, or requires an
  even second.
- **Low:** `snap_utc_to_even_sec` uses `delta > 29` / `delta < -30`
  (`sondehub.rs` lines 77–80). A live probe of `20:00:30Z` with
  `gps_even_sec=0` still snaps to `20:00:00Z` (30 s). Docs and the
  function comment say ±29 s. Merge still agrees because every receiver
  uses the same tie-break. Regression: 30 s skew is refused or documented
  as accepted.
- **Low:** `docs/21` line 77 still says Schemas 0 and 5 carry
  `beacon_caps`. Schema 5 is SelfSpot; caps moved to 7.2. GUI hover
  (`ui.rs` line 3786), `ohf-modemd` `--aprs-igate` help (line 277), and
  `docs/08` line 323 still say APRS uploads schemas 0..=6 and omit 7.2.
- **Low:** `format_ohfd_payload_summary` has no `control_reserved` arm
  (`state.rs` line 870), so Schema 7.3–7.6 heard/TX rows show `S7`.
- **Low:** Schema 6 unpack accepts reserved `check_in_status` 9..=15
  (`deep_snr.rs` lines 1401–1409). Probe packed and unpacked status 9.
  Course raw 30 is rejected. JSON TX allows 0..=15.
- **Low:** JS Schema 7 `subId` 3..=6 falls through to raw 7.7
  (`ohfd-audio.js` lines 248–259; `index.html` lines 553–554). The page
  UI only offers 0/1/2/7.
- **Low:** SondeHub uploads and APRS plots a Schema 1 event that has
  `gps_even_sec` but omits `gps_live`/`gps_stale`. Production decode
  always sets those flags. APRS skips only `gps_live == Some(false)`
  (`aprs.rs` line 131).
- **Low:** Odd `LiveEvenSec(47)` packs as second 46. JSON TX floors odd
  `gps_even_sec` with `/2*2` before pack.

**Tests and CI:**
- Workspace clippy `--all-targets --locked -- -D warnings` exited 0 at
  about 7:02 PM PT. Cargo still prints the pre-existing unused `chrono`
  manifest warning on `ohf-igate`.
- `cargo test -p ohf-phy -p ohf-igate -p ohf-modemd -p ohf-decode -p
  ohf-app --release --locked` passed 429 tests at 7:06 PM PT (`ohf-app`
  189, `ohf-decode` 40, `ohf-igate` 24, `ohf-modemd` 94+10, `ohf-phy`
  61+9+1+1). The PR does not touch Python; local Python suites were not
  rerun.
- GitHub CI on `ae14f8b`, re-read from check runs: Linux native succeeded
  at 6:55 PM PT; Python succeeded at 6:53 PM PT; Linux ARM64 NEON
  succeeded at 6:48 PM PT; Linux ARM64 Pi succeeded at 6:54 PM PT; Linux
  x86_64 succeeded at 6:57 PM PT; Arch succeeded at 6:57 PM PT; macOS
  ARM64 succeeded at 6:57 PM PT; Windows x64 succeeded at 7:00 PM PT.
  `Publish Multi-Platform GitHub Release` was skipped at 7:00 PM PT.
  Combined legacy status API is empty/pending; Checks API is the source
  of record. PR #174 is still open, `mergeable_state` `clean`.

### Recheck at `d382a9a` (2026-12-28)

Head moved from `ae14f8b` to `d382a9ae294fc4e9c012a4a48a5c7dd7a1e4ca90`
(`fix(ohf-002): address PR #174 review findings (POTA Top-12, S7.1 UI,
strict GPS/check-in)`). Follow-up is 1 commit, 18 files, +441/−50. Full
PR is 2 commits, 31 files, +3386/−712 versus `main` (`5eb158b`). Review
only: the feature branch was not edited. Checks below ran on this review
host with cargo/rustc 1.100.1. GitHub CI on `d382a9a` was re-read from
the Checks API before recording.

**Verdict: prior findings closed in code.** CI is unsettled: macOS ARM64
was cancelled, so the cross-platform run is failure. Do not treat that
as all-green.

**Closed from the `ae14f8b` review:**
- **High, POTA Top-12 collision.** Rust pack is now
  `0x10000 + ((entity_idx as u32) << 14) + (num as u32)` (`deep_snr.rs`
  line 488). C `OHFD_ACT_POTA_ENTITY` and JS `parseActivityRef19` use
  the same `+` form (`ohf_deep_encode.h` line 59, `ohfd-audio.js` line
  48). Independent probe of all 12 entities at park 123: `CA-0123`
  `0x1007B`, `JP-0123` `0x2007B` unpacks `JP-0123`, `FR-0123` `0x2407B`,
  `IT-0123` `0x2807B`, `ES-0123` `0x2C07B`. PL/NL/SE/NZ stay unique
  (`0x3007B`/`0x3407B`/`0x3807B`/`0x3C07B`). Exhaustive 12×16384 pack
  fills `0x10000..=0x3FFFF` with no overlap of POTA US (`..=0x0FFFF`)
  or POTA global (`0x40000..`). Schema 5 frame round-trip of every
  Top-12 `*-0123` keeps the original display ref. Committed wasm
  Schema 5 `JP-0123` raw hex ends `02007b`; `CA-0123` ends `01007b`.
  Regression: `pr174_review_regressions_pota_top12_even_sec_and_checkin_bounds`,
  C harness JP assert, JS `pota-top12-all-12-distinct`. Restoring `|`
  in Rust, C, or JS makes those checks fail.
- **Medium, Schema 7.1 UI.** `index.html` now has severity, headcount,
  battery, net kHz, net mode, and needs checkboxes, and `getParams`
  calls `buildSchema7ControlPayload`. Mapper probe: default-like fields
  and a changed sitrep (`needsMask` 10, headcount 9, battery 95,
  7185 kHz, SSB) differ. Wasm test encodes both and asserts the golden
  plus a raw-hex change. Restoring hardcoded needs/headcount/battery/freq
  makes that test fail. The HTML page itself was not driven in a
  browser.
- **Medium, JSON/WASM live GPS without seconds.** JSON
  `{"gps_live": true}` without `gps_even_sec` is refused (`ohfd.rs`
  lines 456–458). WASM throws the same (`ohfd-audio.js` lines 190–191).
  Arduino snippet no longer maps `gpsLive` to second 0. Regression:
  modemd reject list and wasm `balloon-live-missing-sec`. Restoring
  `LiveEvenSec(0)` / `gpsEvenSec = 0` makes those tests fail.
- **Low, snap ±29 s.** `snap_utc_to_even_sec` returns `None` on exact
  ±30 s (`sondehub.rs` lines 77–79). Probe: `20:00:29Z` gps 0 →
  `20:00:00Z`; `20:00:30Z` gps 0 → `None`; `20:00:31Z` gps 0 →
  `20:01:00Z`. Restoring `delta > 29` makes the SondeHub unit test fail.
- **Low, docs/help.** `docs/21` line 77 now says Schemas 0 and 7.2 carry
  `beacon_caps`. GUI hover (`ui.rs` line 3786), modemd `--aprs-igate`
  help (line 277), `docs/08` line 323, and `modemd.env.example` mention
  7.2. No automated docs test.
- **Low, reserved 7.3–7.6 summary.** `format_ohfd_payload_summary` has a
  `control_reserved` arm (`state.rs` lines 863–866) that prints
  `CTRL 7.4 RSVD`. Removing the arm makes the new app test fail (`S7`).
- **Low, Schema 6 reserved check-in.** Rust pack and unpack reject
  status > 8 (`deep_snr.rs` lines 1144–1148 and 1409–1412). C encoder
  rejects `check_in_status > 8`. JSON TX max is 8. Probe: pack 9 fails;
  forged unpack of status 9 fails. Restoring the old accept path makes
  the Rust, C, and JSON tests fail.
- **Low, JS 7.3–7.6 as 7.7.** `encodeFrame` throws `Schema 7.N is
  reserved` unless `subId` is 0/1/2/7. Wasm test `schema7-reserved-subid-3`
  fails if that branch falls through to raw.
- **Low, missing GPS flags.** SondeHub and APRS now require
  `gps_live == true` (`sondehub.rs` line 99, `aprs.rs` lines 131–133).
  Probe: balloon with `gps_even_sec` and no flags is not uploaded or
  plotted. Restoring `== Some(false)` makes the igate tests fail.
- **Low, odd GPS seconds.** Rust pack requires even `0..=58`
  (`deep_snr.rs` lines 1016–1022). C rejects odd and 59. JSON rejects
  47. JS rejects odd before wasm. Probe: `LiveEvenSec(47)` pack fails;
  committed wasm `ohfd_wasm_payload_balloon(47, …)` returns -4. The
  previous-head wasm accepted 47. Restoring Rust floor or JSON `/2*2`
  makes the matching tests fail. Restoring only the JS odd check still
  throws because the committed wasm C encoder rejects 47.

**New / residual (not reopening the prior findings):**
- **Low:** C `OHFD_ACT_POTA_ENTITY` still masks `idx` with `0x0F`. A
  caller that passes idx 12 packs `0x4007B`, which unpacks as
  `POTA-0123`. Rust `pack_19` rejects `entity_idx >= 12`. JS only uses
  `indexOf` 0..=11. Pre-existing mask, not introduced by the `+` fix.
- **Low:** `spec/verify_cleanroom.py` still floors odd `gps_even_sec`
  with `// 2` and masks Schema 6 `check_in_status` with `0x0F`. Golden
  vectors do not use those values. Production Rust/C/JS/WASM reject
  them.
- Committed `ohfd_encode.wasm` is 7848 bytes and differs from a local
  rebuild (7968 bytes, clang 18 / wasm-ld). Tests and direct wasm
  probes pass against the committed binary: odd GPS, second 59, and
  check-in 9 return -4; JP and CA Schema 5 frames differ.

**Regression mutations** (scratch worktree only): restoring each
claimed Rust/C/JS/JSON/igate/app fix made the matching regression fail,
except JS-only odd-GPS and JS-only check-in reverts, which still throw
because the rebuilt C encoder inside the committed wasm rejects those
values. Docs/help have no automated test.

**Tests and CI:**
- Workspace clippy `--all-targets --locked -- -D warnings` exited 0.
  Cargo still prints the pre-existing unused `chrono` manifest warning
  on `ohf-igate`.
- First combined release run failed one unrelated `ohf-app` timing
  test (`ohfd_repeat_infinite_cycle_survives_transient_errors_and_wraps_past_first_cycle`,
  sent_count 4 vs 5). Immediate rerun of `ohf-app --lib` passed 190.
  Named rerun of that test passed. Other crates on rerun:
  `ohf-decode` 40, `ohf-igate` 24, `ohf-modemd` 94+10, `ohf-phy`
  62+9+1+1. Combined with the app rerun that is 431 tests.
- `python3 spec/verify_cleanroom.py`: PASS. C harness: 12 symbol lines,
  exit 0. `node web/ohfd-tx/test_wasm.mjs`: PASS against committed and
  locally rebuilt wasm.
- GitHub CI on `d382a9a`, re-read from Checks API (`filter=all`, no
  later macOS run): Linux ARM64 NEON succeeded at 7:31 PM PT; Linux
  ARM64 Pi succeeded at 7:33 PM PT; Arch succeeded at 7:35 PM PT;
  Linux native succeeded at 7:37 PM PT; Linux x86_64 succeeded at
  7:38 PM PT; Python succeeded at 7:39 PM PT; Windows x64 succeeded at
  7:41 PM PT. `Build & Smoke-Test macOS ARM64` cancelled at 7:42 PM PT
  (job 162223916035, run 52441048955 attempt 1, runner_id 0, no steps).
  Cross-platform workflow conclusion is failure because macOS was
  cancelled. `Publish Multi-Platform GitHub Release` skipped at
  7:42 PM PT. Native CI workflow conclusion is success. Combined
  legacy status API is not the source of record. PR #174 is still
  open, `mergeable_state` `unstable`.

### Recheck of `b3f7107` (follow-up to `d382a9a`)

Head `b3f7107f776b708eba1ecd3e2c612d0c492e419d`
(`fix(ohf-002): guard C POTA entity idx>=12 and cleanroom verifier bounds`)
against previous recheck `d382a9ae294fc4e9c012a4a48a5c7dd7a1e4ca90`.
PR #174 was later merged: 3 commits, 31 files, +3402/−712, base
`main` `5eb158bceb2648d89aa9b3b3d8d807a54cd6a248`, merge commit
`6c12e65b2325157aa534dd9fcd8dd3acf7cb5f49` at 8:07 PM PT by NT7S.
Follow-up `d382a9a..b3f7107` touches 3 files: `ohf_deep_encode.h`,
`ohf_deep_c_test.c`, `spec/verify_cleanroom.py`. Feature branch not
edited. No GitHub comments. No notes PR. This review did not merge.

**Verdict: residual Lows closed in code. New Low: cleanroom bounds
have no regression that fails without the asserts. CI on `b3f7107`
settled green** after a Checks API re-read. The later CI subscription
notice was not treated as the source of record.

**Residual Low, C POTA entity idx mask: closed.**
`OHFD_ACT_POTA_ENTITY` now calls `ohfd_act_pota_entity`
(`ohf_deep_encode.h` lines 58–65). `idx >= 12` or `num > 0x3FFF`
returns sentinel `0x80000`, and `ohfd_payload_self_spot` rejects
`activity_ref > 0x7FFFF` (`ohf_deep_encode.c` lines 406–407). Probe:
`OHFD_ACT_POTA_ENTITY(4, 123)` is `0x2007B`; self-spot of that ref
packs activity `0x2007B`. `idx` 12, `idx` 16, and `num` 16384 return
`0x80000` and self-spot returns -4. NZ max `idx` 11 / `num` 16383
still packs `0x3FFFF`. Raw `0x4007B` is still a valid POTA-global
ref if a caller bypasses the helper; that is the published partition,
not the old mask bug. C harness (`ohf_deep_c_test.c` lines 70–78)
asserts JP `0x2007B` and that idx 12 / num 16384 fail self-spot.
Restoring the old `idx & 0x0F` macro in the scratch worktree makes
the harness exit 1 with `out-of-range POTA entity idx>=12 or
num>16383 must fail`. C parity still includes the JP-0123 Schema 5
case. Wasm was not rebuilt: committed `ohfd_encode.wasm` is still
7848 bytes, sha256 `6bb939403d6d2af9afd30440ab4253883a4c518b88001644b45fde4ab5d37b49`.
The wasm shim includes the header but JS `parseActivityRef19` still
computes the Top-12 pack itself (`ohfd-audio.js` line 48). Wasm tests
against the committed binary still PASS, including JP-0123 raw hex
ending `02007b`.

**Residual Low, cleanroom GPS/check-in bounds: closed in the default
verifier, not locked by a regression.** `pack_ohfd_payload38` now
requires integer even `gps_even_sec` in `0..=58` (`verify_cleanroom.py`
lines 246–249) and integer `check_in_status` in `0..=8` (lines 291–292).
Probe under `python3`: odd 47, 59, 60, -2, `1.0`, and `True` raise
`AssertionError`; check-in 8 still packs; 9, 15, 16, and -1 raise.
Stale still packs gt 30 and no-fix packs gt 31. Golden vectors PASS.
Restoring `// 2` and `& 0x0F` in the scratch worktree still prints
`ALL CLEAN-ROOM SPEC CONFORMANCE CHECKS PASSED`, and the mutated
packer floors odd 47 to gt 23 and accepts check-in 9. CI runs
`python spec/verify_cleanroom.py` without `-O`. Under `python3 -O`
the asserts disappear and odd 47 / check-in 9 pack again.

**Prior closed findings from `d382a9a` still closed.** This follow-up
did not touch those files. Re-read and re-probed:
- POTA Top-12: Rust `pack_19` still rejects `entity_idx >= 12`
  (`deep_snr.rs` lines 483–488). All 12 entities pack uniquely;
  `JP-0123` is `0x2007B` and frame-round-trips as `JP-0123`.
- Schema 7.1 UI fields still go through `buildSchema7ControlPayload`;
  wasm `schema7-1-form-controls` PASS.
- JSON `{"gps_live": true}` without seconds is still refused
  (`ohfd.rs` lines 456–458). JS still throws (`ohfd-audio.js`
  lines 190–191). Wasm `reject-balloon-live-missing-sec` PASS.
- Snap ±30: `20:00:30Z` gps 0 → `None`; 29 s and 31 s still snap.
- Docs/help: `docs/21` line 77, GUI hover `ui.rs` line 3786, modemd
  `--aprs-igate` help line 277, `docs/08` line 323, and
  `modemd.env.example` still mention 7.2 / Schema 0+7.2 caps.
- Reserved 7.3–7.6 summary still prints `CTRL 7.N RSVD`
  (`state.rs` lines 863–866).
- Check-in 9–15: Rust pack/unpack reject `> 8`; JSON max is 8;
  C harness still rejects 9; wasm `reject-precpos-reserved-checkin-9`
  PASS.
- JS reserved `sub_id` still throws; wasm `reject-schema7-reserved-subid-3`
  PASS.
- Missing GPS flags: SondeHub and APRS still require `gps_live == true`.
  Probe: balloon with seconds and no flags is not uploaded or plotted.
- Odd GPS: Rust `LiveEvenSec(47)` pack fails; C harness rejects 47;
  wasm `reject-balloon-odd-sec` PASS.
- ExtendedCall §97.119: `api_srv.rs` lines 1509–1523 still append the
  suffix and refuse a foreign identity. Test
  `ohfd_tx_identifies_only_as_own_station_and_requires_idle_link`
  passed, including `N0UNIT` + suffix `XYZ`.

**New / residual:**
- **Low:** cleanroom odd-GPS and check-in bounds are `assert`s with
  no golden vector or unit test that fails if they are removed.
  `python3 -O` also skips them. Production Rust/C/JS/WASM still
  reject those values.
- No new encoder, wasm, GUI/TUI, or Rust/Python wire defect from
  this 3-file follow-up. GUI/TUI files were unchanged.

**Tests and CI:**
- `ohf-phy` clippy `--all-targets --locked -- -D warnings` exit 0.
  Workspace clippy same flags exit 0. Cargo still prints the
  pre-existing unused `chrono` manifest warning on `ohf-igate`.
- Release tests: `ohf-phy` 62+9+1+1, `ohf-igate` 24, `ohf-modemd`
  94+10, `ohf-app --lib` 190, `ohf-decode` 40. Named
  `pr174_review_regressions` and the §97.119 modemd test passed.
- `python3 spec/verify_cleanroom.py`: PASS. C harness: 12 symbol
  lines, exit 0. `node web/ohfd-tx/test_wasm.mjs`: PASS against
  committed wasm.
- GitHub CI on `b3f7107`, re-read from Checks API (`filter=all`)
  after the jobs finished. A subscription notice claimed all 9
  checks succeeded; that notice was not used as the source of
  record. Checks API: Linux ARM64 Pi succeeded at 7:59 PM PT;
  Linux ARM64 NEON succeeded at 7:59 PM PT; Linux x86_64 succeeded
  at 8:00 PM PT; Arch succeeded at 8:01 PM PT; Python succeeded at
  8:02 PM PT; macOS ARM64 succeeded at 8:03 PM PT (job 162235292351,
  run 52444473781 attempt 1, runner_id 1000003517, all steps
  success including workspace tests, .dmg smoke-test, C ABI SDK,
  and artifact upload); Linux native succeeded at 8:04 PM PT;
  Windows x64 succeeded at 8:07 PM PT. `Publish Multi-Platform
  GitHub Release` skipped at 8:07 PM PT. Native CI run 52444473787
  conclusion success. Cross-platform run 52444473781 conclusion
  success. Combined legacy status API is not the source of record.
  PR #174 was merged at 8:07 PM PT, merge commit
  `6c12e65b2325157aa534dd9fcd8dd3acf7cb5f49`.

## Ground rules that apply to all of the above

- **GUI ↔ TUI parity contract (`ohf-app/src/parity.rs`):** Keep all protocol, state, formatting, and business logic in `ohf-app` (`AppController` + `AppState`), never in `ohf-gui` or `ohf-tui`. Whenever you add a new operator-facing capability, add a variant to `UiFeature` in `ohf-app/src/parity.rs`: both `ohf-gui` (`GuiParity`) and `ohf-tui` (`TuiParity`) implement `FrontendParity` with exhaustive `match` statements (no `_ =>` wildcard), so the compiler enforces wiring the feature into both frontends (or explicitly opting out as `FeatureSupport::GuiOnly` with rationale for visual-only features like PNG preview / GPU scatter plots).
- Keep Rust and Python behaviour identical unless a difference is deliberate; if it is, comment it in both places and record it here.
- Every fix gets a regression test that fails without the fix.
- Before calling an item done: run `test --workspace` and workspace clippy on `random`; run the Python suites `test_phase3.py`, `test_wave1_safety_compliance.py`, `test_wave2_l2_reliability.py`, `test_wave4_l2_v2.py`, `test_header_consistency.py`, `test_m2_review_hardening.py` and `test_m3_review_hardening.py` locally; and sync `Cargo.lock` if dependencies changed.
