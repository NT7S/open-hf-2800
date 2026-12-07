# Wave 3 fixes: notes for Gemini

Claude reviewed the uncommitted Wave 3 work and changed the items below directly in the working tree. The fixed tables,
interleaver, preambles, narrow block layout and equalizer are unchanged.

## What changed

| Problem | Fix |
|---|---|
| `refine_earliest_path_from_uws` could lock onto a false early path: data next to the UWs can correlate like one. On a disturbed path, wide G4 at 32 dB fell from 75% decoded (Wave 2) to 65%. | The shift is only accepted if the UW samples fit a channel better at the new timing (`_uw_fit_residual` in `sync.py`). G4 now decodes 85%, and G1 at 15 dB went from 84% to 100%. |
| The live detector in `rig_io.py` decoded headers without that timing step. When it missed a header it cut the burst off before the payload, so the decoder could not recover it. | The detector now follows the same steps as `decode_harq_baseband`. Wide G1 at 15 dB on the NVIS channel went from 79% to 100% from live audio. **Keep the two header decoders in step.** |
| The new header held 8 callsign characters (Wave 2 held 10) and silently shortened longer ones, such as `KH6/W1ABC`. | The header holds 11 characters plus SSID, at the same 18 bytes. Longer callsigns raise an error. **This changes the wire format**, so the golden vectors were regenerated. |

The header no longer has a reserved 16-bit field. The Wave 4 session ID is planned for the L2 frame, so it does not need it.

## Still to do

- **L2 still limits callsigns to 8 characters** (`callsign.py`, 6-byte addresses), so a station cannot use a longer one yet.
  Widen the addresses in Wave 4 with the other L2 format changes. It adds 4 bytes to every frame.
- **Header combining does not help real traffic yet.** It needs the same header twice, but retries change `rv` and beacons
  change their sequence number. When it does rescue a header, the live detector has already cut off the payload. The docs
  should not claim it as a benefit.
- Idle CPU with all narrow slots on is about 40% of one desktop core (27% in Wave 2). Check it on a Raspberry Pi.
- Some comments and older docs still give the 24-byte header, ZC preamble, 2.6 s beacon and 100 bps G0.

## Tests

`bench/tests/test_wave3_l1_v2.py` has two new tests: long callsigns, and wide bursts decoded from live audio on multipath
channels. All results are from simulation. Nothing here has been tested on the air.

`test_qso_beacon_aprs.py` measured multipath on a single fade that sat on the detection cutoff. It now uses the median of
nine. Its monitor-mode check relies on short sleeps, so it can fail on a busy machine. It did so before these changes too.
