# Wave 4 fixes: notes for Gemini

Claude reviewed the uncommitted Wave 4 work and fixed the problems below directly in the working tree. These fixes are
all in `modem/open_hf_l2/link_engine.py` and don't change the frame formats.

| Problem | Fix |
|---|---|
| After a downshift, re-sent pieces of a different size stayed in `rx_ooo` and hid the end of the file. The next file could then be confirmed but thrown away. | Pieces that start inside delivered data are trimmed or dropped. The end of a file depends only on its final offset. |
| A new file could share a burst with the unconfirmed end of the last one. If that end was lost, the start of the new file was confirmed but thrown away. Wave 3 did not do this. | `_can_share_burst` keeps two transfers on one stream in separate bursts. |
| Two stations calling each other at once each adopted the other's session ID, and ignored each other's data. | Both settle on the lower ID. A caller accepts the ID in a CONN_ACK that answers its own CONNECT. |
| The transmit rules check one stream per burst, so data sent with a voice stream was transmitted where data alone was blocked (§ 97.305(c)). | Voice and image streams never share a burst with another stream. |

## Datagram header

`DGRAM` frames no longer carry `session_id`, which they never used. Their header is now 22 bytes, so each one-codeword
message holds 2 more bytes (N1: 10 instead of 8). All other frames keep the 24-byte header. The version byte is still
`0x32`, so a station running the earlier Wave 4 code will misread datagrams: update both ends together. The changes are in
`frames.py` and the size table in `qso.py`.

## Tests

`modem/tests/test_wave4_l2_v2.py` has three new tests covering these. Separately, the real engine code was run with random
burst, sub-frame and ACK losses: 4,800 runs of four files each, all delivered exactly once. Before the fixes, up to half of
the runs failed in the worst case. Nothing here has been tested on the air.

## Left alone

- N2 and N3 reach only about a third of their burst rate, not the 60-75% the docs give for wide gears.
- `request_stream_resume` rewinds the receive offset. Called after new data has already arrived, it delivers some bytes
  twice. The current tools call it on connect, before any data.
