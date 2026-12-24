"""Regression tests for M2 review hardening items (shared Rust/Python parity).

Covers:
  1. Bounded decompression in cbor_codec.py (rejects zstd & zlib bombs).
  2. Flag-based stale-DISCONNECT interrogation reply in link_engine.py (survives >10 s BUSY hold).
  3. AutoFileReceiver append-only `.part`, hdr.size cap, collision suffix, and `.corrupt` bad hash.
  4. Heard list cap, per-stream rx_ooo byte cap, and logging of unparseable SACK rec_gear.
  Follow-ups: senders refuse files over MAX_FILE_SIZE_BYTES, receivers report (not stall on) such a header,
  truncated zstd frames are rejected on every backend, and out-of-order cap drops are traced.
"""

from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import time
import zlib

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "sim", _ROOT / "bench", _ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.callsign import CallsignAddress
from open_hf_l2.cbor_codec import (
    COMP_ZLIB,
    COMP_ZSTD,
    MAX_DECOMPRESSED_PAYLOAD_BYTES,
    compress_payload,
    decompress_payload,
    has_zstd,
)
from open_hf_l2.file_transfer import (
    MAX_FILE_SIZE_BYTES,
    AutoFileReceiver,
    FileTooLargeError,
    pack_file_stream_payload,
)
from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame
from open_hf_l2.link_engine import (
    MAX_HEARD_STATIONS,
    MAX_RX_OOO_BYTES_PER_STREAM,
    OpenHFLinkEngine,
)
from open_hf_l2.phy_bridge import HARQPhyModem, HARQRxResult
from open_hf_l2.rig_io import RxBurstPacket, SimHFChannelHub, SimRigBackend
from open_hf_bench.framing import BurstHeader


class _CatSimBackend(SimRigBackend):
    def __init__(self, dial_hz: float, callsign: str = "W7AW-10") -> None:
        super().__init__(SimHFChannelHub(), callsign)
        self.simulated_cat_freq_hz = dial_hz
        self.tx_count = 0

    def get_dial_freq_hz(self) -> float | None:
        return self.simulated_cat_freq_hz

    def has_live_cat_freq(self) -> bool:
        return True

    def transmit(self, baseband_iq, usb_audio) -> None:
        self.tx_count += 1
        super().transmit(baseband_iq, usb_audio)


def test_decompress_rejects_zstd_and_zlib_bombs() -> None:
    raw_bomb = b"\x00" * (1024 * 1024)
    zlib_bomb = zlib.compress(raw_bomb, level=9)
    assert len(zlib_bomb) < 2048
    try:
        decompress_payload(zlib_bomb, COMP_ZLIB)
        raise AssertionError("zlib bomb should have been rejected")
    except ValueError:
        pass

    if has_zstd():
        zstd_bomb, alg = compress_payload(raw_bomb, prefer_zstd=True)
        assert alg == COMP_ZSTD and len(zstd_bomb) < 2048
        try:
            decompress_payload(zstd_bomb, COMP_ZSTD)
            raise AssertionError("zstd bomb should have been rejected")
        except ValueError:
            pass

    exact = b"A" * MAX_DECOMPRESSED_PAYLOAD_BYTES
    czl, azl = compress_payload(exact, prefer_zstd=False)
    assert decompress_payload(czl, azl) == exact
    if has_zstd():
        cz, az = compress_payload(exact, prefer_zstd=True)
        assert decompress_payload(cz, az) == exact

    over = b"A" * (MAX_DECOMPRESSED_PAYLOAD_BYTES + 1)
    ozl, _ = compress_payload(over, prefer_zstd=False)
    try:
        decompress_payload(ozl, COMP_ZLIB)
        raise AssertionError("zlib boundary+1 should have been rejected")
    except ValueError:
        pass
    if has_zstd():
        oz, _ = compress_payload(over, prefer_zstd=True)
        try:
            decompress_payload(oz, COMP_ZSTD)
            raise AssertionError("zstd boundary+1 should have been rejected")
        except ValueError:
            pass


def test_truncated_zstd_frame_is_rejected_on_every_backend() -> None:
    """A truncated zstd frame must raise, not decode to partial (or empty) data, on stdlib and PyPI zstd."""
    import open_hf_l2.cbor_codec as codec

    backends = []
    if codec._stdlib_zstd is not None:
        backends.append(("stdlib", codec._stdlib_zstd, codec._pypi_zstd))
    if codec._pypi_zstd is not None:
        backends.append(("zstandard", None, codec._pypi_zstd))  # hide stdlib so the PyPI branch runs
    if not backends:
        print("[SKIP] no zstd backend installed")
        return

    raw = bytes(range(256)) * 16  # 4 KiB, compresses but not to nothing
    saved = (codec._stdlib_zstd, codec._pypi_zstd)
    try:
        for label, stdlib_mod, pypi_mod in backends:
            codec._stdlib_zstd, codec._pypi_zstd = stdlib_mod, pypi_mod
            frame, alg = codec.compress_payload(raw, prefer_zstd=True)
            assert alg == COMP_ZSTD, label
            assert decompress_payload(frame, COMP_ZSTD) == raw, label
            for cut in (1, len(frame) // 2, len(frame) - 1):
                try:
                    out = decompress_payload(frame[:cut], COMP_ZSTD)
                except ValueError:
                    continue
                raise AssertionError(f"{label}: truncated frame ({cut}/{len(frame)} B) decoded to {len(out)} B")
            print(f"[PASS] truncated zstd frames rejected ({label})")
    finally:
        codec._stdlib_zstd, codec._pypi_zstd = saved


def test_unattended_stale_disconnect_survives_busy_hold_over_10s() -> None:
    # 14.070 MHz is outside § 97.221(b) wide ACDS; only <=500 Hz interrogation replies are allowed.
    be = _CatSimBackend(14_070_000.0)
    gw = OpenHFLinkEngine("W7AW-10", be, unattended=True, narrow_only=False, cw_id_enabled=False)
    gw.state = "IDLE"
    gw._last_disconnected_session = ("NT7S", 0x4242, time.monotonic())

    stale_data = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("NT7S"),
        dst=CallsignAddress.parse("W7AW-10"),
        seq=77,
        stream_id=1,
        session_id=0x4242,
        flags=make_flags(),
        stream_offset=0,
        payload=b"stale",
    )
    rx = HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=BurstHeader(
            gear_id="N1",
            narrow_mode=True,
            n_payload_blocks=1,
            payload_len=len(pack_l2_frame(stale_data)),
            callsign="NT7S",
            seq_num=77,
        ),
        payload=pack_l2_frame(stale_data),
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=15.0,
        evm_db=-20.0,
    )
    pkt = RxBurstPacket(samples=b"", fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0)

    # Channel is busy when stale DATA arrives -> stale DISCONNECT is queued with is_interrogation_reply=True
    be.forced_rx_active = True
    with gw._lock:
        gw._maybe_reply_stale_disconnect_locked(stale_data, rx, pkt)
    assert len(gw._pending_control_tx) == 1
    ctrl = gw._pending_control_tx[0]
    assert ctrl.frame.ftype == FrameType.DISCONNECT
    assert ctrl.is_interrogation_reply is True

    # Simulate BUSY holding the queued DISCONNECT for 15 seconds (>10 s, < DISCONNECT_MAX_HOLD_SEC=30 s)
    gw._stale_disc_reply_mono = time.monotonic() - 15.0
    ctrl.held_since = time.monotonic() - 15.0

    # Channel clears -> flag-based interrogation reply MUST transmit with 0 regulatory blocks
    be.forced_rx_active = False
    gw._run_tick()
    assert gw.regulatory_blocks == 0, f"Unexpected regulatory block: {gw.regulatory_blocks}"
    assert be.tx_count == 1, f"Expected stale DISCONNECT to transmit after >10s hold, got {be.tx_count}"
    assert len(gw._pending_control_tx) == 0


def test_auto_file_receiver_caps_size_avoids_overwrite_and_marks_corrupt() -> None:
    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        src1 = root / "note.txt"
        src1.write_bytes(b"first file content")
        framed1, _ = pack_file_stream_payload(src1)

        inbox = root / "inbox"
        rx = AutoFileReceiver(inbox)
        # Feed in 2 chunks + trailing oversize garbage beyond hdr.size
        mid = len(framed1) // 2
        assert rx.feed_chunk(0, framed1[:mid], False, snr_db=18.0, peer="NT7S") is None
        done1 = rx.feed_chunk(mid, framed1[mid:] + b"X" * 4096, True, snr_db=18.0, peer="NT7S")
        assert done1 is not None and done1["sha_ok"] is True
        assert done1["name"] == "note.txt"
        assert (inbox / "note.txt").read_bytes() == b"first file content"

        # Second file with same name gets `_1` suffix (no overwrite)
        src2 = root / "note.txt"
        src2.write_bytes(b"second file content")
        framed2, _ = pack_file_stream_payload(src2)
        done2 = rx.feed_chunk(0, framed2, True, snr_db=18.0, peer="NT7S")
        assert done2 is not None and done2["sha_ok"] is True
        assert done2["name"] == "note_1.txt"
        assert (inbox / "note.txt").read_bytes() == b"first file content"
        assert (inbox / "note_1.txt").read_bytes() == b"second file content"

        # Corrupt SHA-256 saved under distinct `.corrupt` filename
        src3 = root / "bad.bin"
        src3.write_bytes(b"clean bytes")
        framed3, _ = pack_file_stream_payload(src3)
        bad_framed = framed3[:-1] + bytes([framed3[-1] ^ 0xFF])
        done3 = rx.feed_chunk(0, bad_framed, True, snr_db=12.0, peer="NT7S")
        assert done3 is not None and done3["sha_ok"] is False
        assert done3["name"] == "bad.bin.corrupt"
        assert not (inbox / "bad.bin").exists()
        assert (inbox / "bad.bin.corrupt").exists()


def test_oversized_file_refused_by_sender_and_reported_by_receiver() -> None:
    import struct

    from open_hf_l2.cbor_codec import cbor_dumps

    with tempfile.TemporaryDirectory() as td:
        tdp = Path(td)
        # Sender: sparse file reporting MAX + 1 bytes is refused before being read; 1 KiB is fine
        big = tdp / "big.bin"
        with big.open("wb") as fp:
            fp.truncate(MAX_FILE_SIZE_BYTES + 1)
        try:
            pack_file_stream_payload(big)
            raise AssertionError("oversized file should have been refused")
        except FileTooLargeError as exc:
            assert "16 MiB" in str(exc)
        ok = tdp / "ok.bin"
        with ok.open("wb") as fp:
            fp.truncate(1024)
        pack_file_stream_payload(ok)

        # Receiver: header declaring MAX + 1 bytes -> start + error events, nothing buffered, next file works
        events: list[dict] = []
        rx = AutoFileReceiver(tdp / "inbox", on_event=events.append)
        declared = MAX_FILE_SIZE_BYTES + 1
        meta = cbor_dumps({"name": "huge.iso", "size": declared, "sha256": "00" * 32})
        first = struct.pack(">I", len(meta)) + meta + b"\xab" * 200
        assert rx.feed_chunk(0, first, fin=False, snr_db=10.0, peer="NT7S") is None
        assert [e["phase"] for e in events] == ["start", "error"], events
        assert events[0]["name"] == "huge.iso" and events[0]["size"] == declared
        assert "huge.iso" in events[1]["error"] and "limit" in events[1]["error"]
        assert rx.partial_bytes == 0 and not rx.part_path.exists()

        # Remaining chunks of the rejected transfer, including its FIN, are ignored silently
        events.clear()
        assert rx.feed_chunk(len(first), b"\xcd" * 500, fin=False, peer="NT7S") is None
        assert rx.feed_chunk(len(first) + 500, b"\xef" * 10, fin=True, peer="NT7S") is None
        assert events == [] and rx.partial_bytes == 0

        # The next transfer is received normally
        small = tdp / "small.txt"
        small.write_bytes(b"fits fine")
        framed, _ = pack_file_stream_payload(small)
        rec = rx.feed_chunk(0, framed, fin=True, peer="NT7S")
        assert rec is not None and rec["sha_ok"] is True
        assert (tdp / "inbox" / "small.txt").read_bytes() == b"fits fine"
    print("[PASS] oversized files refused by sender and reported by receiver")


def test_heard_and_rx_ooo_caps_and_bad_sack_rec_gear_logged() -> None:
    be = _CatSimBackend(14_105_000.0)
    gw = OpenHFLinkEngine("W7AW", be, cw_id_enabled=False)
    traces: list[str] = []
    gw.on_trace = traces.append

    # 1. rx_ooo byte cap per stream
    chunk = b"Z" * 8192
    n_needed = (MAX_RX_OOO_BYTES_PER_STREAM // len(chunk)) + 10
    with gw._lock:
        for i in range(n_needed):
            # Future offsets starting at 1000 so nothing delivers in-order
            gw._deliver_stream_subframe_locked(
                seq=i + 1,
                sub_idx=-1,
                stream_id=2,
                stream_offset=1000 + i * len(chunk),
                payload=chunk,
                comp_alg=0,
                is_fin=False,
                is_urgent=False,
                tx_epoch=0,
            )
        st2 = gw._streams[2]
        total_ooo = sum(len(v) for v in st2.rx_ooo.values())
    assert total_ooo <= MAX_RX_OOO_BYTES_PER_STREAM
    # Chunks dropped by the cap were already SACKed: each drop must reach the trace callback
    gw._flush_deferred_traces()
    n_dropped = sum("Stream #2 out-of-order buffer full" in t for t in traces)
    assert n_dropped == n_needed - MAX_RX_OOO_BYTES_PER_STREAM // len(chunk), (n_dropped, traces[-3:])
    assert gw._deferred_traces == []

    # 2. heard map capped at MAX_HEARD_STATIONS
    rx_dummy = HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=None,
        payload=b"",
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=12.0,
        evm_db=-18.0,
    )
    pkt_dummy = RxBurstPacket(samples=b"", fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0)
    for i in range(MAX_HEARD_STATIONS + 25):
        gw._record_heard_and_spot(f"W1A{i:03d}", rx_dummy, pkt_dummy, "BEACON", emit_spot=False)
    assert len(gw._heard) <= MAX_HEARD_STATIONS

    # 3. Unparseable SACK rec_gear ("N7") is logged safely
    bad_sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("NT7S"),
        dst=CallsignAddress.parse("W7AW"),
        seq=5,
        session_id=0,
        flags=make_flags(narrow=True),
        meta={"ack_seq": 1, "ok": True, "next_rv": 0, "rec_gear": "N7"},
    )
    phy = HARQPhyModem()
    tx = phy.encode_harq_burst(pack_l2_frame(bad_sack), gear_id="N1", callsign="NT7S", seq_num=5, rv=0)
    gw._handle_rx_packet(RxBurstPacket(samples=tx.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    assert any("unparseable SACK rec_gear='N7'" in t for t in traces), f"Expected trace in {traces}"


def test_connecting_promotes_to_connected_on_matching_session_data_issue_110() -> None:
    be = _CatSimBackend(28_311_000.0)
    eng = OpenHFLinkEngine("HB9BRJ", be, cw_id_enabled=False)
    events: list[str] = []
    eng.on_state_change = lambda st, peer: events.append(f"state:{st}:{peer or ''}")
    eng.on_stream_data = lambda sid, _off, data, _fin: events.append(f"data:{sid}:{data.decode('latin1')}")

    eng.connect("HB9AK-1")
    with eng._lock:
        eng.session_id = 0x2345
        eng.state = "CONNECTING"
    events.clear()

    phy = HARQPhyModem()
    rms = CallsignAddress.parse("HB9AK-1")
    me = CallsignAddress.parse("HB9BRJ")

    # Wrong/zero session_id must NOT promote while CONNECTING
    for bad_sid in (0, 0x9999):
        bad = L2Frame(
            ftype=FrameType.DATA,
            src=rms,
            dst=me,
            seq=100,
            session_id=bad_sid,
            stream_id=5,
            payload=b"[WL2K-STALE]\r",
        )
        tx = phy.encode_harq_burst(pack_l2_frame(bad), gear_id="G1", callsign="HB9AK-1", seq_num=100, rv=0)
        eng._handle_rx_packet(RxBurstPacket(samples=tx.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
        assert eng.state == "CONNECTING", f"bad sid {bad_sid:#x} must not promote"
        assert events == []

    # Matching non-zero session_id DATA promotes CONNECTING -> CONNECTED before delivering banner
    banner = L2Frame(
        ftype=FrameType.DATA,
        src=rms,
        dst=me,
        seq=16362,
        session_id=0x2345,
        stream_id=5,
        payload=b"[WL2K-5.0-B2FWIHJM$]\r",
    )
    tx = phy.encode_harq_burst(pack_l2_frame(banner), gear_id="G1", callsign="HB9AK-1", seq_num=16362, rv=0)
    eng._handle_rx_packet(RxBurstPacket(samples=tx.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    assert eng.state == "CONNECTED"
    assert eng._in_flight is None
    assert events == [
        "state:CONNECTED:HB9AK-1",
        "data:5:[WL2K-5.0-B2FWIHJM$]\r",
    ], events

    # Late matching-session CONN_ACK after implicit promotion hydrates caps/zstd/bridge/ACM
    # without re-emitting a duplicate CONNECTED state event.
    from open_hf_l2.link_engine import FLAG_STREAM_ABORT_CAP, FLAG_WIDE_N1_BRIDGE

    events.clear()
    late_ack = L2Frame(
        ftype=FrameType.CONN_ACK,
        src=rms,
        dst=me,
        seq=16363,
        session_id=0x2345,
        flags=FLAG_WIDE_N1_BRIDGE | FLAG_STREAM_ABORT_CAP,
        meta={"comp": ["zstd", "zlib"], "caps": ["winlink"], "snr": 19, "rec_gear": "G5"},
    )
    tx_ack = phy.encode_harq_burst(pack_l2_frame(late_ack), gear_id="G1", callsign="HB9AK-1", seq_num=16363, rv=0)
    eng._handle_rx_packet(RxBurstPacket(samples=tx_ack.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    assert eng._conn_ack_received is True
    assert eng.peer_supports_zstd is True
    assert eng.peer_wide_n1_bridge is True
    assert "winlink" in eng.peer_capabilities and "stream_abort" in eng.peer_capabilities
    assert eng.acm.current_gear.gear_id == "G4", eng.acm.current_gear.gear_id
    assert events == [], f"late CONN_ACK must not re-emit CONNECTED: {events}"

    # Duplicate second CONN_ACK after hydration must be ignored.
    dup_ack = L2Frame(
        ftype=FrameType.CONN_ACK,
        src=rms,
        dst=me,
        seq=16364,
        session_id=0x2345,
        meta={"comp": ["zlib"]},
    )
    tx_dup = phy.encode_harq_burst(pack_l2_frame(dup_ack), gear_id="G1", callsign="HB9AK-1", seq_num=16364, rv=0)
    eng._handle_rx_packet(RxBurstPacket(samples=tx_dup.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    assert eng.peer_supports_zstd is True

    # Same implicit promotion for DATA_BURST (including narrow-mode promotion)
    from open_hf_l2.frames import SubFrame

    eng.abort()
    eng.connect("HB9AK-1")
    with eng._lock:
        eng.session_id = 0x5678
        eng.state = "CONNECTING"
        eng.narrow_only = False
    events.clear()

    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=rms,
        dst=me,
        seq=16401,
        session_id=0x5678,
        flags=make_flags(narrow=True),
        subframes=[SubFrame(stream_id=5, flags=0, stream_offset=0, payload=b"PQ 12345678\r")],
    )
    tx_b = phy.encode_harq_burst(pack_l2_frame(burst), gear_id="N1", callsign="HB9AK-1", seq_num=16401, rv=0)
    eng._handle_rx_packet(RxBurstPacket(samples=tx_b.baseband_iq, fs_hz=19200.0, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))
    assert eng.state == "CONNECTED"
    assert eng.narrow_only is True, "narrow DATA_BURST implicit promotion must switch session to narrow"
    assert events == [
        "state:CONNECTED:HB9AK-1",
        "data:5:PQ 12345678\r",
    ], events
    print("[PASS] Issue #110: CONNECTING promotes to CONNECTED on matching-session DATA & DATA_BURST")


def test_second_file_queued_before_first_acked_delivers_both_issue_133() -> None:
    """Issue #133: queueing file 2 while file 1 is buffered or un-ACKed must deliver both intact."""
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    def wait(pred, timeout: float = 25.0) -> bool:
        end = time.monotonic() + timeout
        while not pred() and time.monotonic() < end:
            time.sleep(0.005)
        return bool(pred())

    for case in ("after", "inflight", "tx_buf"):
        hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=7)
        a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=0.5)
        b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=0.5)
        rx_chunks: list[tuple[bytes, bool]] = []
        b.on_stream_data = lambda sid, off, data, fin: rx_chunks.append((bytes(data), bool(fin)))
        a.start()
        b.start()
        try:
            a.connect("W2BBB")
            assert wait(lambda: a.state == "CONNECTED" and b.state == "CONNECTED")
            assert wait(lambda: a.is_tx_idle() and b.is_tx_idle())
            a.send_stream_data(2, b"1" * 150, fin=True, compressible=False)
            if case == "after":
                assert wait(lambda: a.stream_tx_unacked_bytes(2) == 0 and a.is_tx_idle())
            elif case == "inflight":
                assert wait(lambda: len(a._streams[2].tx_buf) == 0 and a.stream_tx_unacked_bytes(2) > 0)
            a.send_stream_data(2, b"2" * 150, fin=True, compressible=False)
            assert wait(lambda: a.stream_tx_unacked_bytes(2) == 0 and a.is_tx_idle())
            assert wait(lambda: sum(1 for _, fin in rx_chunks if fin) >= 2, timeout=5.0)
            got = b"".join(d for d, _ in rx_chunks)
            assert got.count(b"1") == 150, f"{case}: expected 150 '1' bytes, got {got.count(b'1')}"
            assert got.count(b"2") == 150, f"{case}: expected 150 '2' bytes, got {got.count(b'2')}"
            assert sum(1 for _, fin in rx_chunks if fin) == 2, f"{case}: expected 2 FINs"
        finally:
            a.stop()
            b.stop()
    print("[PASS] Issue #133: back-to-back queued files deliver both intact across all 3 timing cases")


def test_lost_conn_ack_bandwidth_and_short_sack_recovery_issue_134() -> None:
    """Issue #134: lost CONN_ACK must not misread tx_epoch as narrow, and must recover 500 Hz via CONN_ACK/Short-SACK."""
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    def wait(pred, timeout: float = 25.0) -> bool:
        end = time.monotonic() + timeout
        while not pred() and time.monotonic() < end:
            time.sleep(0.005)
        return bool(pred())

    # 1. Wide responder, CONN_ACK lost, DATA on tx_epoch=1 (0x80 set): caller must stay WIDE.
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=9)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=0.5)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=0.5, narrow_only=False)
    real_bcast = hub.broadcast
    state = {"lose": True, "n": 0}

    def bcast(sender, iq, *k, **kw):
        if sender == "W2BBB":
            state["n"] += 1
            if state["lose"]:
                return
        real_bcast(sender, iq, *k, **kw)

    hub.broadcast = bcast
    a.start()
    b.start()
    try:
        a.connect("W2BBB")
        assert wait(lambda: b.state == "CONNECTED" and state["n"] >= 1)
        b.send_stream_data(2, b"x" * 40, fin=True)
        time.sleep(0.2)
        b.abort_stream(2)
        with b._lock:
            b._unacked_aborts.clear()
            b._pending_control_tx.clear()
        b.send_stream_data(2, b"y" * 40, fin=True)
        state["lose"] = False
        assert wait(lambda: a.state == "CONNECTED")
        assert a.narrow_only is False, "wide responder DATA on tx_epoch=1 must NOT force caller narrow"
    finally:
        a.stop()
        b.stop()

    # 2. Narrow responder, CONN_ACK lost: caller promotes on N1 DATA, then switches to 500 Hz narrow
    #    v2 when responder hears caller's wide SACK / sends SHORT_SACK, and delivers caller's file cleanly.
    hub2 = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=10)
    a2 = OpenHFLinkEngine("W1AAA", hub2.register("W1AAA"), ack_timeout_sec=0.5, narrow_only=False)
    b2 = OpenHFLinkEngine("W2BBB", hub2.register("W2BBB"), ack_timeout_sec=0.5, narrow_only=True)
    real_bcast2 = hub2.broadcast
    state2 = {"lose": True, "n": 0}

    def bcast2(sender, iq, *k, **kw):
        if sender == "W2BBB":
            state2["n"] += 1
            if state2["lose"]:
                return
        real_bcast2(sender, iq, *k, **kw)

    hub2.broadcast = bcast2
    got_on_b: list[bytes] = []
    b2.on_stream_data = lambda sid, off, data, fin: got_on_b.append(bytes(data))
    a2.start()
    b2.start()
    try:
        a2.connect("W2BBB")
        assert wait(lambda: b2.state == "CONNECTED" and state2["n"] >= 1)
        b2.send_stream_data(2, b"hello", fin=True)
        state2["lose"] = False
        assert wait(lambda: a2.state == "CONNECTED")
        # Wait for caller to switch to narrow via responder's re-emitted CONN_ACK or SHORT_SACK on reply.
        a2.send_stream_data(2, b"Z" * 120, fin=True, compressible=False)
        assert wait(lambda: a2.narrow_only is True and a2.peer_narrow_v2 is True, timeout=20.0)
        assert wait(lambda: b"".join(got_on_b) == b"Z" * 120 and a2.stream_tx_unacked_bytes(2) == 0, timeout=20.0)
    finally:
        a2.stop()
        b2.stop()
    print("[PASS] Issue #134: lost CONN_ACK does not misread tx_epoch and recovers 500 Hz v2 cleanly")


def test_acm_g6_g7_evm_guard_issue_135() -> None:
    """Issue #135: ACM must not recommend G6/G7 when PA compression caps EVM below min_snr_db."""
    from open_hf_l2.acm import ACMController

    acm = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    assert acm.recommend_gear_for_snr(26.4, evm_db=-20.1, delay_spread_ms=0.00) == "G5"
    assert acm.recommend_gear_for_snr(25.8, evm_db=-19.9, delay_spread_ms=0.25) == "G5"
    assert acm.recommend_gear_for_snr(30.4, evm_db=-23.6, delay_spread_ms=0.00) == "G6"
    assert acm.recommend_gear_for_snr(29.2, evm_db=-23.3, delay_spread_ms=0.26) == "G6"
    assert acm.recommend_gear_for_snr(26.9, evm_db=-24.2, delay_spread_ms=0.26) == "G7"
    assert acm.recommend_gear_for_snr(21.5, evm_db=-15.0, delay_spread_ms=0.60) == "G5"
    print("[PASS] Issue #135: Python ACM G6/G7 EVM guard matches Rust")


def test_wide_sack_rec_n1_does_not_downgrade_and_zero_byte_fin_no_double_flip() -> None:
    """PR #136 review regressions: wide-session SACK recommending N1 keeps wide mode; 0-byte fin=True does not double-flip."""
    from open_hf_l2.frames import CallsignAddress, FrameType, L2Frame, pack_l2_frame, unpack_l2_frame
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    hub = SimHFChannelHub(HFChannelConditions(snr_db=20.0), seed=11)
    eng = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), narrow_only=False)
    peer = CallsignAddress.parse("W2BBB")
    me = CallsignAddress.parse("W1AAA")
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = peer
        eng.session_id = 0x5151
        eng.peer_wide_n1_bridge = True

    wide_n1_sack = L2Frame(
        ftype=FrameType.SACK,
        src=peer,
        dst=me,
        seq=10,
        session_id=0x5151,
        flags=0,
        meta={"ack_seq": 1, "ok": True, "next_rv": 0, "sub_count": 1, "snr": 1.0, "evm": -2.0, "rec_gear": "N1"},
    )
    unpacked = unpack_l2_frame(pack_l2_frame(wide_n1_sack))
    assert unpacked.is_narrow is True, "compact SACK wire encoding sets FLAG_NARROW=1 for N1 rec_gear"
    eng._handle_sack_frame(unpacked)
    assert eng.narrow_only is False, "wide-session SACK with rec_gear=N1 must NOT downgrade wide session"

    # 0-byte fin=True after a closed drained stream must not double-flip tx_epoch back to 0.
    eng.send_stream_data(2, b"file1", fin=True, compressible=False)
    with eng._lock:
        f1, _, _ = eng._pick_next_data_frame()
        assert (f1.tx_epoch & 1) == 0
    eng.send_stream_data(2, b"", fin=True, compressible=False)
    eng.send_stream_data(2, b"file2", fin=True, compressible=False)
    with eng._lock:
        f2, _, _ = eng._pick_next_data_frame()
        assert (f2.tx_epoch & 1) == 1, "0-byte fin=True must not double-flip tx_epoch"
    print("[PASS] PR #136 review regressions: wide N1 SACK keeps wide & 0-byte fin=True preserves epoch")


if __name__ == "__main__":
    test_decompress_rejects_zstd_and_zlib_bombs()
    test_truncated_zstd_frame_is_rejected_on_every_backend()
    test_unattended_stale_disconnect_survives_busy_hold_over_10s()
    test_auto_file_receiver_caps_size_avoids_overwrite_and_marks_corrupt()
    test_oversized_file_refused_by_sender_and_reported_by_receiver()
    test_heard_and_rx_ooo_caps_and_bad_sack_rec_gear_logged()
    test_connecting_promotes_to_connected_on_matching_session_data_issue_110()
    test_second_file_queued_before_first_acked_delivers_both_issue_133()
    test_lost_conn_ack_bandwidth_and_short_sack_recovery_issue_134()
    test_acm_g6_g7_evm_guard_issue_135()
    test_wide_sack_rec_n1_does_not_downgrade_and_zero_byte_fin_no_double_flip()
    print("[PASS] All M2 review hardening tests passed!")
