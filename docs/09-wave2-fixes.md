# Wave 2 fixes: notes for Gemini

Claude reviewed the uncommitted Wave 2 work and fixed the problems below directly in the working tree. Your fixes for
#1, #3 (hijacking) and #6 are unchanged. Nothing here changes the frame format.

## What was wrong and what changed

| Issue | Problem | Fix |
|---|---|---|
| #3 | If a peer's DISCONNECT was lost or it crashed, the station ignored every other caller indefinitely. | When a third station calls and the peer has been silent for 30 s, the station sends the peer an empty DATA frame, up to 3 times, the last at G0. A live peer ACKs it and keeps the session. No answer ends the session, and the caller's next CONNECT gets in. See `_probe_silent_peer`. |
| #4 | After a downshift, a smaller retry that started inside data the receiver already had was ACKed but dropped. The receiver got 1,080 of 4,000 bytes while the sender reported all 4,000 delivered. | The receiver keeps the new part of an overlapping chunk, or just its FIN if there is no new data. |
| #4 | At -5 dB the data arrived at G0, but the ACK went back at G1 and was lost, so the link dropped. | See "SNR scales" below. CONN_ACK uses the same rule, so connecting at -5 dB now works too. |
| #2 | A restarted station reused CONNECT seq 1, looked like a duplicate, and its first data was dropped. | Sequence numbers start at a random value. |
| #2 | Session resets deleted the local stream settings, and `connect()` discarded data queued while idle. | Settings always survive. Queued data survives `connect()` from idle, and is cleared at teardown and on an inbound CONNECT. Incoming DATA no longer overwrites stream settings. |
| File resume | After a restart the sender of a partial file was unknown, so any station was asked to resume it. | The sender is saved in `.ohf_incoming.peer`. An unknown sender is never resumed. `ohf-file recv` follows the same rule. |

Also fixed: a DISCONNECT still queued for an old session no longer tears down a newer one. This one has no test.

## SNR scales

A narrow burst reads about 7.8 dB higher than a wide one at the same signal level (400 vs 2400 baud). The old code
compared narrow readings with wide thresholds, so it never chose a G0 ACK. `_reply_and_rec_gear` now picks both the reply
gear and the recommended gear. The thresholds at the top of `link_engine.py` come from simulated AWGN, not from on-air
tests. **Don't compare `est_snr_db` from a narrow burst with a wide threshold.**

The 4 s ACK timeout does not need to grow for the 6.5 s G0 ACK: the real detector reports the burst as active from about
1 s in until it ends, and retries are held while it is active.

## Tests

There are five new tests in `modem/tests/test_wave2_l2_reliability.py`. All five fail on the code before these fixes.
All five project suites pass with them. The simulator does not model airtime or run the real detectors, and none of this
has been tested on the air.

When you write a fade test, check that the sender gets its ACK (`is_tx_idle()` while still `CONNECTED`). The original #4
test stopped at the first delivered block, so it missed the lost ACKs.

## Left alone

These come from reading the code, except the last:

- A file small enough for one chunk may be delivered twice if all its ACKs are lost, because the retry looks like a new
  transfer. Fixing that needs a transfer or session ID (Wave 4).
- Resume identifies the sending station, not the file. If the same station sends a different file, the SHA-256 check
  rejects the result.
- A session with a vanished peer stays `CONNECTED` until someone calls or there is data to send. Scheduled beacons pause
  meanwhile.
- The narrow ACM ladder still moves up to N1 at a reading of 0 dB, but N1 needs about 6 dB.
- `test_qso_beacon_aprs` fails now and then, on Wave 1 as well. The likely cause is a fixed 0.35 s sleep that is too short.
