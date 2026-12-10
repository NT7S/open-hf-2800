# Notes for Gemini — v0.5.0 `ohf-phy` work (branch `feat/v0.5-ohf-phy`)

Last updated 2026-12-10, after a review of Milestone 1 (commit `e33e5f1`, "Implement ohf-phy L1 Wire v2 physical layer…").

## How to build and test

- **Native (Rust):** don't build on this laptop (ghostwheel); it has no cargo. Use the sync-and-build script, which rsyncs `native/` to `random` and runs cargo there:
  - `native/build_on_random.sh test -p ohf-phy --release`
  - `native/build_on_random.sh clippy -p ohf-phy --all-targets`
- **Python:** tests are plain scripts with an `if __name__ == "__main__":` runner, not pytest (pytest isn't installed). Run them locally with the project venv, e.g. `.venv/bin/python modem/tests/test_header_consistency.py`. They can't run on `random`, because `build_on_random.sh` syncs only `native/`.
- **Golden vectors:** `native/scripts/export_golden_vectors.py` regenerates `native/test_vectors/golden_l1_l2_v2.json` and the `rx_fixtures/*.cf32` files. Only rerun it if the transmit side changes on purpose.

## State of M1

- All 9 `golden_parity.rs` integration tests pass on `random` (release mode), including bit-exact transmit output for all 11 gears, beacons and CW ID, plus decoding of the Python-generated receive fixtures.
- On `g4_hostile`, the Rust receiver's estimates match the Python values stored in the golden file: CFO 87.50 Hz, SRO 62.8 ppm, SNR 18.8 dB. The tests don't assert these yet (see open item 2).
- Speed (release, on `random`): `g4_hostile` decodes in about 15 ms. An idle preamble scan takes 7.7 ms for 2 s of wide-mode noise and 17 ms for 3 s of narrow.
- `ohf-modemd` doesn't use the `ohf-phy` decoder yet; it only imports `L1_HEADER_MAGIC_VER`.

## Fixed after the review: decoder crash on inconsistent headers

**Bug:** a header can pass its CRC-24Q check while its `payload_len` needs more payload blocks than its `n_payload_blocks` field says. The decoder sized the soft-bit (LLR) buffer from `n_payload_blocks` but indexed it using `payload_len`, so it read out of bounds. In Rust that was a panic; in Python an `IndexError`. Anyone transmitting such a header (buggy or hostile) could take the modem down.

**Fix:** after the header decodes, and after the beacon early return, the decoder checks that:
- the gear's narrow/wide mode and the header's narrow flag both match the mode sync detected;
- `n_payload_blocks` equals the block count the encoder would produce for that gear, `payload_len` and `rv`.

If any of these fails, the result is `header_ok=false`, `header=None`, and the HARQ soft buffer is left untouched.

Where the check lives:
- **Rust, `native/crates/ohf-phy/src/modem.rs`:**
  - `HarqPhyModem::expected_payload_blocks(gear, payload_len, rv)` holds the formula; the check runs in `decode_harq_baseband`.
  - Also a refactor: `encode_beacon` and `encode_harq_burst` now share a private `assemble_burst()` helper. The bit-exact golden tests confirm the transmit output didn't change.
  - Tests: `modem::tests::inconsistent_header_is_rejected_without_panic` and `expected_payload_blocks_matches_encoder_for_all_gears_and_rvs`.
- **Python, `bench/open_hf_bench/modem.py`:**
  - `expected_payload_blocks()` and `header_is_consistent()` are module-level functions. `BenchModem.decode_baseband` treats an inconsistent header like a CRC failure.
  - The bench decoder only handles RV0/RV3, so it now returns `header_ok=True, payload_ok=False` for RV1/RV2 bursts. Before, it crashed on them.
- **Python, `modem/open_hf_l2/phy_bridge.py`:** `HARQPhyModem.decode_harq_baseband` runs the same check.
- **Python test, `modem/tests/test_header_consistency.py`:** five checks. Both Python and Rust were confirmed to fail with `index 5921 out of bounds, size 768` when the check is disabled.

The existing Python suites `test_phase3.py`, `test_wave2_l2_reliability.py` and `test_wave4_l2_v2.py` still pass.

## Open items from the M1 review (not done)

1. **The HARQ fixture sits right on the decode threshold.** The exporter keeps the first noise draw where Python's RV0 fails and RV0+RV1 passes (10.5 dB, first try). The Rust test then asserts RV0 alone must fail. A slightly better Rust decoder would break the test even though nothing is wrong. Pick a draw with clear margin, or relax that assertion.
2. **The receive "parity" test only checks that decoding passes.** The exporter writes `py_cfo_hz`, `py_sro_ppm`, `py_est_snr_db` and `py_hum_gain_db`, but `golden_parity.rs` never compares the Rust values against them. Add tolerance checks; the Rust values already agree.
3. **Some receive paths have no Python-generated fixtures:**
   - narrow-mode gears N1–N3 (only covered by the Rust self-loopback);
   - `DecodeMode::Auto`;
   - header Chase-combining across retries (`decode_header_with_combining`).
4. **`ohf-phy` has almost no unit tests in `src/`.** The only ones are the two `modem.rs` tests added for this fix; everything else is tested through the golden file. Good candidates for module-level tests: `linalg` (HPD invert/solve), `blanker`, `hum`, `resample_fractional_sro`.
5. **Clippy reports 25 warnings**, all in code from the original M1 commit (`needless_range_loop`, `type_complexity`, `too_many_arguments`, manual `clamp`/`div_ceil`, and so on). They're harmless, but worth cleaning up before turning on `-D warnings`.
6. **Minor:**
   - `clear_harq_entry` compares callsigns exactly, while `clear_peer_entries` trims and uppercases them, so the two treat the same callsign differently.
   - `HarqRxResult` is built out in full several times in `modem.rs`; a constructor would shorten it.
   - In the exporter, `np.convolve(..., mode="same")` shifts the `g4_hostile` main path 16 samples early. That's harmless because of the zero padding, but the "0 & 1.67 ms" comment is only true relative to that shift.
