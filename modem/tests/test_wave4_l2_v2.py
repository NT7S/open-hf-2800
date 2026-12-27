"""Wave 4 (L2 Wire v2 `0x32`) verification test suite.

Covers:
  - Issue #3 (full): 16-bit session_id isolation against stale same-callsign frames +
    explicit CONN_BUSY rejection when a third station calls a busy station.
  - Issue #11 (full): Multi-subframe DATA_BURST aggregation (~3-5x fewer overs, ~65-80%
    PHY efficiency), 32-byte compact 1-codeword SACK with 16-bit selective ACK bitmap,
    partial-burst subframe salvage on outer PHY CRC-32 failure, out-of-order FIN
    preservation, URGENT chat preemption, and deep-fade split/re-chunking of bursts.
  - 11-character L2 callsign parity (`pack_callsign_8b` / `unpack_callsign_8b`) matching
    L1 v2 BurstHeader end-to-end across a full connected session.
"""

from __future__ import annotations

import os
from pathlib import Path
import sys
import time
import zlib

import numpy as np

ROOT = Path(__file__).resolve().parents[2]
for p in (ROOT / "sim", ROOT / "bench", ROOT / "modem"):
    if str(p) not in sys.path:
        sys.path.insert(0, str(p))

from open_hf_bench.framing import pack_header, unpack_header  # noqa: E402
from open_hf_l2.acm import GEAR_LADDER, NARROW_GEAR_LADDER  # noqa: E402
from open_hf_l2.callsign import CallsignAddress, pack_callsign_8b, unpack_callsign_8b  # noqa: E402
from open_hf_l2.frames import (  # noqa: E402
    DGRAM_HDR_BYTES,
    L2_HDR_BYTES,
    L2_MAGIC_VER,
    FrameType,
    L2Frame,
    StreamID,
    SubFrame,
    make_flags,
    pack_l2_frame,
    unpack_l2_frame,
    unpack_partial_data_burst,
)
from open_hf_l2.link_engine import OpenHFLinkEngine, SubframeState  # noqa: E402
from open_hf_l2.qso import gear_1cw_user_bytes  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem, HARQRxResult  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, RxBurstPacket, SimHFChannelHub  # noqa: E402


def _wait_until(pred, timeout_sec: float = 12.0, step_sec: float = 0.05) -> bool:
    t0 = time.monotonic()
    while (time.monotonic() - t0) < timeout_sec:
        if pred():
            return True
        time.sleep(step_sec)
    return False


def test_l2_v2_wire_formats_and_11char_callsigns() -> None:
    """Verify 8-byte 11-char callsigns, 24B L2 v2 header, 32B 1-CW bitmap SACK, and partial DATA_BURST salvage."""
    assert L2_MAGIC_VER == 0x32
    assert L2_HDR_BYTES == 24

    # 1. 11-char callsign parity (matches L1 v2 BurstHeader)
    for cs in ("NT7S", "NT7S-15", "KH6/W1ABC", "KH6/W1ABC-7", "VP2E/W1AB/P", "VP2E/W1AB/P-15", "CQ", "APRS", "IGATE"):
        addr = CallsignAddress.parse(cs)
        b8 = pack_callsign_8b(addr)
        assert len(b8) == 8
        dec = unpack_callsign_8b(b8)
        assert dec == addr, f"8B callsign mismatch for {cs}: got {dec}"

    try:
        CallsignAddress.parse("ABCDEFGHIJKL")  # 12 chars > 11
        raise AssertionError("Expected ValueError for 12-char callsign")
    except ValueError:
        pass

    # 2. Compact 32-byte SACK fits in exact 1 single G2 or N1 LDPC codeword with 16-bit session_id + bitmap
    sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("KH6/W1ABC-1"),
        dst=CallsignAddress.parse("VP2E/W1AB/P-2"),
        seq=300,
        session_id=0xBEEF,
        meta={
            "ack_seq": 1234,
            "ack_bitmap": 0b1011,
            "sub_count": 4,
            "ok": False,
            "next_rv": 0,
            "snr": 14.5,
            "evm": -16.0,
            "rec_gear": "G4",
        },
    )
    raw_sack = pack_l2_frame(sack)
    assert len(raw_sack) == 32, f"Expected exact 32B SACK, got {len(raw_sack)}"
    dec_sack = unpack_l2_frame(raw_sack)
    assert dec_sack.session_id == 0xBEEF
    assert dec_sack.src.format() == "KH6/W1ABC-1"
    assert dec_sack.dst.format() == "VP2E/W1AB/P-2"
    assert dec_sack.meta["ack_seq"] == 1234
    assert dec_sack.meta["ack_bitmap"] == 0b1011
    assert dec_sack.meta["sub_count"] == 4
    assert dec_sack.meta["ok"] is False
    assert dec_sack.meta["rec_gear"] == "G4"

    phy = HARQPhyModem()
    tx_g2 = phy.encode_harq_burst(raw_sack, gear_id="G2", callsign="KH6/W1ABC", seq_num=300, rv=0)
    assert tx_g2.header.n_payload_blocks == 3 and tx_g2.duration_sec < 0.65, (
        f"32B SACK should be 1 G2 CW (3 blocks), got {tx_g2.header.n_payload_blocks} blocks / {tx_g2.duration_sec:.2f}s"
    )
    tx_n1 = phy.encode_harq_burst(raw_sack, gear_id="N1", callsign="KH6/W1ABC", seq_num=300, rv=0)
    assert tx_n1.header.n_payload_blocks == 12, f"32B SACK should be 1 N1 CW (12 blocks), got {tx_n1.header.n_payload_blocks}"

    # 3. DATA_BURST full pack/unpack + partial subframe salvage when 1 subframe is corrupted
    subs = [
        SubFrame(stream_id=2, flags=make_flags(), stream_offset=0, payload=b"A" * 100),
        SubFrame(stream_id=2, flags=make_flags(), stream_offset=100, payload=b"B" * 100),
        SubFrame(stream_id=2, flags=make_flags(), stream_offset=200, payload=b"C" * 100),
        SubFrame(stream_id=2, flags=make_flags(fin=True), stream_offset=300, payload=b"D" * 80),
    ]
    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=CallsignAddress.parse("W1AAA"),
        dst=CallsignAddress.parse("W2BBB"),
        seq=77,
        stream_id=2,
        session_id=0x4321,
        subframes=subs,
    )
    raw_burst = pack_l2_frame(burst)
    dec_burst = unpack_l2_frame(raw_burst)
    assert dec_burst.session_id == 0x4321
    assert len(dec_burst.subframes) == 4
    assert [sf.payload for sf in dec_burst.subframes] == [sf.payload for sf in subs]
    assert dec_burst.subframes[3].is_fin is True

    # Corrupt 1 byte inside subframe 1 -> unpack_l2_frame rejects, unpack_partial_data_burst recovers 0, 2, 3!
    dir_size = 1 + 2 * 4 + 2  # sub_count + 4*len + dir_crc16 = 11 bytes
    sf0_wire_len = 6 + 100 + 4  # 110 bytes
    sf1_payload_pos = L2_HDR_BYTES + dir_size + sf0_wire_len + 10
    corrupted = bytearray(raw_burst)
    corrupted[sf1_payload_pos] ^= 0xFF
    try:
        unpack_l2_frame(bytes(corrupted))
        raise AssertionError("unpack_l2_frame should reject corrupt subframe")
    except ValueError:
        pass
    p_hdr, p_bm, p_sc, p_valid = unpack_partial_data_burst(bytes(corrupted))
    assert p_hdr is not None and p_hdr.session_id == 0x4321 and p_hdr.seq == 77
    assert p_sc == 4 and p_bm == 0b1101
    assert [idx for idx, _ in p_valid] == [0, 2, 3]

    # Corrupt directory byte -> unpack_partial_data_burst rejects cleanly via CRC-16
    corrupted_dir = bytearray(raw_burst)
    corrupted_dir[L2_HDR_BYTES + 2] ^= 0x01
    assert unpack_partial_data_burst(bytes(corrupted_dir)) == (None, 0, 0, [])

    # 4. Every gear's max_subframes * max_chunk_bytes fits comfortably within 255 PHY blocks
    for gp in (*GEAR_LADDER, *NARROW_GEAR_LADDER):
        test_subs = [
            SubFrame(stream_id=2, flags=make_flags(), stream_offset=i * gp.max_chunk_bytes, payload=b"\x55" * gp.max_chunk_bytes)
            for i in range(gp.max_subframes)
        ]
        f = L2Frame(
            ftype=FrameType.DATA_BURST,
            src=CallsignAddress.parse("W1AAA"),
            dst=CallsignAddress.parse("W2BBB"),
            seq=1,
            stream_id=2,
            session_id=1,
            subframes=test_subs,
        )
        tx_b = phy.encode_harq_burst(pack_l2_frame(f), gear_id=gp.gear_id, callsign="W1AAA", seq_num=1, rv=0)
        max_blks = 180 if gp.narrow_mode else 120
        assert tx_b.header.n_payload_blocks <= max_blks, (
            f"{gp.gear_id} max DATA_BURST too large: {tx_b.header.n_payload_blocks} blocks (limit {max_blks})"
        )
        assert tx_b.duration_sec <= 20.5, f"{gp.gear_id} max DATA_BURST too long for 25s PTT TOT: {tx_b.duration_sec:.2f}s"

    print("[PASS] L2 v2 wire formats: 8B 11-char callsigns, 32B 1-CW bitmap SACK, DATA_BURST partial salvage")


def test_issue3_session_id_isolation_and_conn_busy() -> None:
    """Issue #3: 16-bit session_id rejects stale same-callsign frames; busy station sends immediate CONN_BUSY."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=410)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=1.0)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=1.0)
    c = OpenHFLinkEngine("W3CCC", hub.register("W3CCC"), ack_timeout_sec=2.0, max_harq_attempts=5, max_link_timeouts=4)
    rx_b: list[bytes] = []
    b.on_stream_data = lambda sid, off, data, fin: rx_b.append(data)
    for e in (a, b, c):
        e.start()
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        assert a.session_id != 0 and a.session_id == b.session_id, (
            f"Session ID mismatch: a={a.session_id}, b={b.session_id}"
        )
        active_sid = a.session_id
        stale_sid = (active_sid ^ 0x00FF) or 1

        # 1. Inject stale-session DATA, DATA_BURST, and DISCONNECT claiming to be our OWN active peer W1AAA!
        for bad_frame in (
            L2Frame(
                ftype=FrameType.DATA,
                src=CallsignAddress.parse("W1AAA"),
                dst=CallsignAddress.parse("W2BBB"),
                seq=501,
                stream_id=1,
                session_id=stale_sid,
                stream_offset=0,
                payload=b"stale-data",
            ),
            L2Frame(
                ftype=FrameType.DATA_BURST,
                src=CallsignAddress.parse("W1AAA"),
                dst=CallsignAddress.parse("W2BBB"),
                seq=502,
                stream_id=2,
                session_id=stale_sid,
                subframes=[SubFrame(stream_id=2, flags=make_flags(), stream_offset=0, payload=b"stale-burst")],
            ),
            L2Frame(
                ftype=FrameType.DISCONNECT,
                src=CallsignAddress.parse("W1AAA"),
                dst=CallsignAddress.parse("W2BBB"),
                seq=503,
                session_id=stale_sid,
                meta={"id": "DE W1AAA SK"},
            ),
        ):
            tx_bad = a.phy.encode_harq_burst(pack_l2_frame(bad_frame), gear_id="G2", callsign="W1AAA", seq_num=bad_frame.seq)
            b._handle_rx_packet(RxBurstPacket(samples=tx_bad.baseband_iq, is_baseband=True, fs_hz=tx_bad.fs_bb, timestamp=time.monotonic()))

        assert b.state == "CONNECTED" and b.session_id == active_sid, "Stale-session DISCONNECT tore down active session!"
        assert rx_b == [], f"Stale-session DATA/DATA_BURST leaked into active session: {rx_b}"

        # 2. Third station C calls busy B -> B sends explicit CONN_BUSY and C returns to IDLE immediately!
        t0 = time.monotonic()
        c.connect("W2BBB")
        assert _wait_until(lambda: c.state == "IDLE" and c.last_disconnect_reason == "busy", 5.0), (
            f"C did not drop to IDLE on CONN_BUSY! state={c.state}, reason={c.last_disconnect_reason!r}"
        )
        elapsed = time.monotonic() - t0
        assert c.get_status()["last_disconnect_reason"] == "busy"
        assert b.state == "CONNECTED" and b.peer_addr is not None and b.peer_addr.format() == "W1AAA"
        assert a.state == "CONNECTED"

        # 3. Active session A<->B continues undisturbed!
        a.send_stream_data(1, b"live-session-ok")
        assert _wait_until(lambda: b"live-session-ok" in rx_b, 8.0)

        # 4. Once A disconnects, C connects cleanly to B with a new session_id and cleared disconnect reason
        a.disconnect()
        assert _wait_until(lambda: a.state == "IDLE" and b.state == "IDLE", 8.0)
        c.connect("W2BBB")
        assert _wait_until(lambda: c.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        assert c.session_id != 0 and c.session_id == b.session_id
        assert c.last_disconnect_reason == ""
    finally:
        for e in (a, b, c):
            e.stop()
    print(f"[PASS] Issue #3: session_id isolation + immediate CONN_BUSY ({elapsed:.2f}s) + clean post-disconnect connect")


def test_issue11_data_burst_aggregation_goodput() -> None:
    """Issue #11: Bulk transfer aggregates into multi-subframe DATA_BURSTs with >3x fewer overs than stop-and-wait."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=411)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), initial_gear="G4", max_gear="G4", ack_timeout_sec=2.0)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), initial_gear="G4", max_gear="G4", ack_timeout_sec=2.0)

    rx_buf = bytearray()
    fin_seen = {"done": False}
    tx_trace: list[str] = []

    def _on_data(sid: int, off: int, chunk: bytes, fin: bool) -> None:
        if sid == 2:
            assert off == len(rx_buf), f"Out-of-order delivery: off={off} != len={len(rx_buf)}"
            rx_buf.extend(chunk)
            if fin:
                fin_seen["done"] = True

    b.on_stream_data = _on_data
    a.on_trace = lambda msg: tx_trace.append(msg) if "[TX]" in msg else None
    a.start()
    b.start()
    try:
        a.connect("W2BBB", initial_gear="G4")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        a.acm.current_idx = a.acm.index_map["G4"]

        tx_before = a.frames_tx
        payload = os.urandom(12_288)  # 12 KB incompressible -> 20 chunks of 640 B -> 4 DATA_BURSTs (5 subframes each!)
        a.send_stream_data(2, payload, fin=True, compressible=False)
        assert _wait_until(lambda: fin_seen["done"] and a.is_tx_idle(), 25.0), (
            f"Bulk DATA_BURST transfer did not finish: rx={len(rx_buf)}/{len(payload)}, fin={fin_seen['done']}"
        )
        assert bytes(rx_buf) == payload, "Bulk DATA_BURST payload mismatch!"
        data_overs = a.frames_tx - tx_before
        burst_txs = [m for m in tx_trace if "DATA_BURST" in m]
        assert len(burst_txs) >= 3, f"Expected multi-subframe DATA_BURST frames, trace={tx_trace}"
        # Stop-and-wait at 640B/over would take 20 overs; 5-subframe aggregation takes only 4 overs!
        assert data_overs <= 6, f"Expected <=6 aggregated overs for 12 KB at G4, took {data_overs}"

        # Estimate on-air protocol efficiency (payload bits / (DATA_BURST airtime + SACK airtime))
        phy = HARQPhyModem()
        # 4 bursts of 5x640 B + 4 compact 32B G2 SACKs + 8x 100 ms PTT turnarounds
        subs5 = [SubFrame(2, make_flags(), i * 640, b"\xaa" * 640) for i in range(5)]
        f_b = L2Frame(FrameType.DATA_BURST, a.local_addr, b.local_addr, seq=1, stream_id=2, session_id=1, subframes=subs5)
        dur_burst = phy.encode_harq_burst(pack_l2_frame(f_b), gear_id="G4", callsign="W1AAA", seq_num=1).duration_sec
        f_s = L2Frame(FrameType.SACK, b.local_addr, a.local_addr, seq=2, session_id=1, meta={"ack_seq": 1, "ok": True, "sub_count": 5, "rec_gear": "G4"})
        dur_sack = phy.encode_harq_burst(pack_l2_frame(f_s), gear_id="G2", callsign="W2BBB", seq_num=2).duration_sec
        eff_bps = (5 * 640 * 8) / (dur_burst + dur_sack + 0.25)
        eff_pct = 100.0 * eff_bps / 5400.0
        assert eff_pct >= 65.0, f"Expected >=65% of G4 PHY rate, got {eff_pct:.1f}%"
    finally:
        a.stop()
        b.stop()
    print(f"[PASS] Issue #11: 12 KB G4 DATA_BURST in {data_overs} overs (vs 20 S&W), {eff_bps:.0f} bps ({eff_pct:.1f}% of 5400 bps PHY)")


def test_issue11_partial_burst_salvage_and_ooo_fin() -> None:
    """Issue #11: Corrupting subframe 1 of a 4-subframe DATA_BURST (with FIN on subframe 3) triggers
    immediate partial salvage (0,2,3), selective SACK bitmap 0b1101, 1-subframe retry, and lossless FIN."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=412)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), initial_gear="G2", max_gear="G2", ack_timeout_sec=1.5)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), initial_gear="G2", max_gear="G2", ack_timeout_sec=1.5)

    rx_chunks: list[tuple[int, bytes, bool]] = []
    b.on_stream_data = lambda sid, off, data, fin: rx_chunks.append((off, data, fin)) if sid == 2 else None
    trace_a: list[str] = []
    trace_b: list[str] = []
    a.on_trace = trace_a.append
    b.on_trace = trace_b.append

    # Intercept the first DATA_BURST decoded by B's PHY to simulate a mid-burst QSB notch that
    # corrupts subframe 1 (failing outer PHY CRC-32 + subframe 1 CRC-32 while subframes 0, 2, 3 decode clean!).
    orig_decode_bb = b.phy.decode_harq_baseband
    injected = {"done": False}

    def _corrupt_subframe_1(rx_bb: np.ndarray, mode: str = "wide", carrier_hz: float = 1500.0) -> HARQRxResult:
        res = orig_decode_bb(rx_bb, mode=mode, carrier_hz=carrier_hz)
        if not injected["done"] and res.payload_ok and len(res.payload) > L2_HDR_BYTES + 12:
            if res.payload[0] == L2_MAGIC_VER and res.payload[1] == int(FrameType.DATA_BURST):
                injected["done"] = True
                raw = bytearray(res.payload)
                sub_count = raw[L2_HDR_BYTES]
                assert sub_count == 4, f"Expected 4 subframes in G2 DATA_BURST, got {sub_count}"
                sf0_len = int.from_bytes(raw[L2_HDR_BYTES + 1 : L2_HDR_BYTES + 3], "big")
                dir_end = L2_HDR_BYTES + 1 + 2 * sub_count + 2
                sf1_start = dir_end + 6 + sf0_len + 4
                raw[sf1_start + 8] ^= 0xFF  # Corrupt subframe 1 payload!
                res.payload_ok = False
                res.payload = b""
                res.raw_decoded_bytes = bytes(raw)
        return res

    b.phy.decode_harq_baseband = _corrupt_subframe_1  # type: ignore[method-assign]

    a.start()
    b.start()
    try:
        a.connect("W2BBB", initial_gear="G2")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        a.acm.current_idx = a.acm.index_map["G2"]

        tx_before = a.frames_tx
        # 4 subframes at G2 (256 B/subframe): 256 + 256 + 256 + 180 = 948 B, FIN on subframe 3!
        payload = bytes((i * 37 + 13) % 256 for i in range(948))
        a.send_stream_data(2, payload, fin=True, compressible=False)
        assert _wait_until(lambda: a.is_tx_idle() and any(fin for _, _, fin in rx_chunks), 12.0), (
            f"Selective retry did not complete! chunks={[(o, len(d), f) for o, d, f in rx_chunks]}"
        )
        assert injected["done"], "Test hook never observed a DATA_BURST!"

        # Reassemble and verify bit-exact order + FIN strictly on the final delivered chunk!
        got = b"".join(d for _, d, _ in rx_chunks)
        assert got == payload, f"Reassembled payload mismatch: got {len(got)} vs {len(payload)} B"
        assert rx_chunks[-1][2] is True, "Out-of-order FIN was lost!"
        assert all(not f for _, _, f in rx_chunks[:-1]), "Premature FIN before final chunk!"

        # Verify A sent exactly 2 TXs: 1 DATA_BURST (4 subframes) + 1 selective DATA retry (only subframe 1!)
        assert (a.frames_tx - tx_before) == 2, f"Expected 2 TXs (1 DATA_BURST + 1 selective retry), got {a.frames_tx - tx_before}"
        assert any("DATA_BURST PARTIAL" in t and "3/4" in t and "0x000d" in t for t in trace_b), f"Missing partial salvage log: {trace_b}"
        assert any("Partial SACK" in t and "3/4" in t and "retrying 1" in t for t in trace_a), f"Missing selective retry log: {trace_a}"
    finally:
        a.stop()
        b.stop()
    print("[PASS] Issue #11: Partial DATA_BURST salvage (3/4, bitmap=0b1101), 1-subframe selective retry, lossless OOO FIN")


def test_issue11_urgent_preemption_and_deep_fade_burst_rechunk() -> None:
    """Issue #11: URGENT chat preempts queued bulk DATA_BURST; deep-fade downshift re-chunks bursts without loss."""
    # 1. URGENT preemption over bulk DATA_BURST
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=413)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), initial_gear="G4", max_gear="G4", ack_timeout_sec=1.5)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), initial_gear="G4", max_gear="G4", ack_timeout_sec=1.5)
    arrival_order: list[int] = []
    rx_chat = bytearray()
    rx_file = bytearray()

    def _on_rx(sid: int, off: int, data: bytes, fin: bool) -> None:
        arrival_order.append(sid)
        if sid == 1:
            rx_chat.extend(data)
        elif sid == 2:
            rx_file.extend(data)

    b.on_stream_data = _on_rx
    a.open_stream(1, name="chat", urgent=True)
    a.open_stream(2, name="file", urgent=False, compressible=False)
    a.start()
    b.start()
    try:
        a.connect("W2BBB", initial_gear="G4")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        # Enqueue bulk file AND urgent chat together under lock so scheduler chooses between them
        with a._lock:
            a.send_stream_data(2, os.urandom(3000), fin=True, compressible=False)
            a.send_stream_data(1, b"URGENT CHAT FIRST!", urgent=True)
        assert _wait_until(lambda: a.is_tx_idle() and len(rx_file) == 3000, 15.0)
        assert arrival_order[0] == 1, f"URGENT chat did not preempt bulk DATA_BURST! order={arrival_order}"
        assert bytes(rx_chat) == b"URGENT CHAT FIRST!"
    finally:
        a.stop()
        b.stop()

    # 2. Deep-fade downshift splits an in-flight multi-subframe DATA_BURST cleanly without double-counting or loss
    # Note: ack_timeout_sec must exceed pure-Python wall-clock LDPC decode + partial-salvage time for a
    # 971 B G2 burst (~1.6 s on a fast laptop, ~2-2.5 s on a loaded CI runner) so A2 doesn't watchdog-timeout
    # while B2 is still decoding the burst.
    hub2 = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=414)
    a2 = OpenHFLinkEngine("W1AAA", hub2.register("W1AAA"), initial_gear="G4", max_gear="G4", ack_timeout_sec=3.0, max_harq_attempts=2)
    b2 = OpenHFLinkEngine("W2BBB", hub2.register("W2BBB"), initial_gear="G4", max_gear="G4", ack_timeout_sec=3.0, max_harq_attempts=2)
    rx_b2 = bytearray()
    fin_b2 = {"done": False}
    b2.on_stream_data = lambda sid, off, d, f: (rx_b2.extend(d), fin_b2.__setitem__("done", fin_b2["done"] or f))
    a2.start()
    b2.start()
    try:
        a2.connect("W2BBB", initial_gear="G4")
        assert _wait_until(lambda: a2.state == "CONNECTED" and b2.state == "CONNECTED", 8.0)
        a2.acm.current_idx = a2.acm.index_map["G4"]
        payload2 = os.urandom(1500)  # 3 subframes at G4 (640 + 640 + 220)
        # Drop SNR to +2 dB so G4 fails and downshifts to G1/G2 (max_chunk 128/256 B), forcing burst split!
        hub2.conditions.snr_db = 2.0
        a2.send_stream_data(2, payload2, fin=True, compressible=False)
        assert _wait_until(lambda: fin_b2["done"] and a2.is_tx_idle(), 45.0), (
            f"Deep-fade burst split failed: rx={len(rx_b2)}/{len(payload2)}, gear={a2.acm.current_gear.gear_id}, state={a2.state}"
        )
        assert bytes(rx_b2) == payload2, "Deep-fade burst re-chunk payload mismatch!"
        assert a2.bytes_tx_app == len(payload2), f"bytes_tx_app double-counted on rechunk: {a2.bytes_tx_app} != {len(payload2)}"
    finally:
        a2.stop()
        b2.stop()
    print("[PASS] Issue #11: URGENT chat preempts DATA_BURST & deep-fade burst re-chunking delivers bit-exact with zero double-count")


def test_11char_callsigns_end_to_end_session() -> None:
    """Verify 11-char compound callsigns + SSIDs work end-to-end across L1 v2 + L2 v2 connected session."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=415)
    c_a = "KH6/W1ABC-1"
    c_b = "VP2E/W1AB/P"
    a = OpenHFLinkEngine(c_a, hub.register(c_a), initial_gear="G3", max_gear="G4", ack_timeout_sec=1.5)
    b = OpenHFLinkEngine(c_b, hub.register(c_b), initial_gear="G3", max_gear="G4", ack_timeout_sec=1.5)
    rx_b = bytearray()
    fin_b = {"done": False}
    b.on_stream_data = lambda sid, off, d, f: (rx_b.extend(d), fin_b.__setitem__("done", fin_b["done"] or f))
    a.start()
    b.start()
    try:
        a.connect(c_b)
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 10.0)
        assert a.peer_addr is not None and a.peer_addr.format() == c_b
        assert b.peer_addr is not None and b.peer_addr.format() == c_a
        payload = os.urandom(2048)
        a.send_stream_data(2, payload, fin=True, compressible=False)
        assert _wait_until(lambda: fin_b["done"] and a.is_tx_idle(), 15.0)
        assert bytes(rx_b) == payload
        a.disconnect()
        assert _wait_until(lambda: a.state == "IDLE" and b.state == "IDLE", 10.0)
    finally:
        a.stop()
        b.stop()
    print(f"[PASS] 11-char L1+L2 callsigns end-to-end session ({c_a} <-> {c_b}, 2 KB DATA_BURST + DISCONNECT)")


def _idle_engine(callsign: str = "W1AAA") -> OpenHFLinkEngine:
    """Engine that is never started, so a test can drive it one step at a time."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=1)
    e = OpenHFLinkEngine(callsign, hub.register(callsign))
    e.peer_addr, e.state, e.session_id = CallsignAddress.parse("W2BBB"), "CONNECTED", 7
    e.acm.current_idx = e.acm.index_map["G4"]
    return e


def test_leftover_pieces_do_not_block_fin() -> None:
    """Pieces re-sent at a different size must not stay buffered and hide the end of the file."""
    e = _idle_engine()
    data = os.urandom(3000)
    got: list[tuple[int, int, bytes, bool]] = []
    # 1000-byte chunks with the first one lost, then smaller retries whose first one is lost again
    for seq, off, end in ((1, 1000, 2000), (1, 2000, 3000), (2, 1500, 2000), (2, 2500, 3000), (3, 0, 1000)):
        with e._lock:
            got += e._deliver_stream_subframe_locked(
                seq=seq, sub_idx=off, stream_id=2, stream_offset=off, payload=data[off:end],
                comp_alg=0, is_fin=end == 3000, is_urgent=False,
            )
    assert b"".join(g[2] for g in got) == data
    assert [g[3] for g in got].count(True) == 1 and got[-1][3], "End of file was not signalled exactly once"
    assert not e._streams[2].rx_ooo
    print("[PASS] Leftover re-chunked pieces do not block the end of a file")


def test_bursts_keep_transfers_and_voice_apart() -> None:
    """A new file never shares a burst with the unconfirmed end of the last one, nor data with voice."""
    e = _idle_engine()
    e.open_stream(2, compressible=False)
    e.send_stream_data(2, b"next file" * 200, fin=True)
    e._retry_subframes.append(SubframeState(2, 5000, b"end of last file", was_fin=True, epoch=1))
    bursts = [e._pick_next_data_frame()[2] for _ in range(2)]
    assert [sf.raw_data for sf in bursts[0]] == [b"end of last file"]
    assert {sf.epoch for sf in bursts[1]} == {0}

    e = _idle_engine()
    e.backend.set_manual_freq_hz(14_200_000.0)
    for sid in (int(StreamID.VOICE), int(StreamID.DTN)):
        e.send_stream_data(sid, os.urandom(600), compressible=False)
    bursts = [e._pick_next_data_frame()[2] for _ in range(2)]
    assert [{sf.stream_id for sf in b} for b in bursts] == [{int(StreamID.VOICE)}, {int(StreamID.DTN)}]
    print("[PASS] Bursts keep separate transfers, and voice and data, apart")


def test_crossed_calls_share_one_session() -> None:
    """Two stations calling each other at once end up in the same session, whichever CONNECTs get through."""
    phy = HARQPhyModem()
    pad = np.zeros(4800, dtype=np.complex128)

    def hear(rx: OpenHFLinkEngine, frame: L2Frame) -> None:
        tx = phy.encode_harq_burst(pack_l2_frame(frame), gear_id="G1", callsign=frame.src.callsign, seq_num=frame.seq)
        sig = np.concatenate([pad, tx.baseband_iq, pad])
        rx._handle_rx_packet(RxBurstPacket(sig, True, 19200.0, time.monotonic(), 1500.0, "wide"))

    for both_heard in (True, False):
        for a_id, b_id in ((100, 200), (200, 100)):
            hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=1)
            a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"))
            b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"))
            calls = []
            for e, peer, sid in ((a, "W2BBB", a_id), (b, "W1AAA", b_id)):
                e._alloc_session_id = lambda sid=sid: sid
                e.connect(peer)
                calls.append(e._in_flight.frame)
            hear(a, calls[1])
            if both_heard:
                hear(b, calls[0])
            else:
                hear(b, a._pending_control_tx[0][0])  # A's CONN_ACK
            assert a.state == b.state == "CONNECTED"
            assert a.session_id == b.session_id, f"Crossed calls left sessions {a.session_id} and {b.session_id}"
    print("[PASS] Crossed calls settle on one session ID")


def test_datagram_header_has_no_session_id() -> None:
    """Datagrams use a 22-byte header, and the advertised one-codeword sizes match what the PHY really sends."""
    phy = HARQPhyModem()
    src, dst = CallsignAddress.parse("KH6/W1ABC-1"), CallsignAddress.parse("VP2E/W1AB/P-2")

    def dgram(n: int) -> bytes:
        return pack_l2_frame(L2Frame(FrameType.DGRAM, src, dst, seq=300, stream_id=10, session_id=0xBEEF, payload=b"x" * n))

    for n in (0, 1, 2, 50):
        raw = dgram(n)
        dec = unpack_l2_frame(raw)
        assert len(raw) == DGRAM_HDR_BYTES + n == 22 + n
        assert (dec.src, dec.dst, dec.seq, dec.stream_id, dec.payload) == (src, dst, 300, 10, b"x" * n)

    for gear in ("N1", "N2", "N3", "G2", "G3", "G4", "G5", "G6", "G7"):
        fits = gear_1cw_user_bytes(gear)
        blocks = [
            phy.encode_harq_burst(dgram(n), gear_id=gear, callsign="KH6/W1ABC", seq_num=300).header.n_payload_blocks
            for n in (0, fits, fits + 1)
        ]
        assert blocks[0] == blocks[1] < blocks[2], f"{gear}: {fits} bytes is not the one-codeword limit {blocks}"
    print("[PASS] Datagram header is 22 bytes and one-codeword sizes are exact")


if __name__ == "__main__":
    test_l2_v2_wire_formats_and_11char_callsigns()
    test_issue3_session_id_isolation_and_conn_busy()
    test_issue11_data_burst_aggregation_goodput()
    test_issue11_partial_burst_salvage_and_ooo_fin()
    test_issue11_urgent_preemption_and_deep_fade_burst_rechunk()
    test_11char_callsigns_end_to_end_session()
    test_leftover_pieces_do_not_block_fin()
    test_bursts_keep_transfers_and_voice_apart()
    test_crossed_calls_share_one_session()
    test_datagram_header_has_no_session_id()
    print("\nALL WAVE 4 L2 WIRE v2 TESTS PASSED!")
