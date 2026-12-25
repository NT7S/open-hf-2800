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
    assert eng.acm.current_gear.gear_id == "G5", eng.acm.current_gear.gear_id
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
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend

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
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend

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
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend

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


def test_narrow_responder_reemits_conn_ack_and_delivers_first_wide_frames_issue_136() -> None:
    """PR #136 P1 #1: Python narrow responder re-emits CONN_ACK without TypeError and still delivers DATA/DATA_BURST/SACK."""
    from open_hf_l2.frames import (
        CallsignAddress,
        FrameType,
        L2Frame,
        SubFrame,
        make_flags,
        pack_l2_frame,
    )
    import numpy as np
    from open_hf_bench.framing import BurstHeader
    from open_hf_l2.link_engine import OpenHFLinkEngine, USB_CARRIER_HZ
    from open_hf_l2.phy_bridge import HARQRxResult
    from open_hf_l2.rig_io import HFChannelConditions, RxBurstPacket, SimHFChannelHub

    peer = CallsignAddress.parse("W1AAA")
    me = CallsignAddress.parse("W2BBB")

    def _make_responder() -> tuple[OpenHFLinkEngine, list[tuple[int, int, bytes, bool]]]:
        hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=31)
        eng = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), narrow_only=True)
        got: list[tuple[int, int, bytes, bool]] = []
        eng.on_stream_data = lambda sid, off, data, fin: got.append((sid, off, bytes(data), bool(fin)))
        with eng._lock:
            eng.state = "CONNECTED"
            eng.connect_originator = "remote"
            eng.peer_addr = peer
            eng.session_id = 0x4242
            eng.peer_narrow_v2 = True
        return eng, got

    def _wide_rx(frame: L2Frame) -> HARQRxResult:
        wire = pack_l2_frame(frame)
        hdr = BurstHeader(
            gear_id="G2",
            narrow_mode=False,
            n_payload_blocks=1,
            payload_len=len(wire),
            callsign="W1AAA",
            seq_num=frame.seq,
        )
        return HARQRxResult(
            detected=True,
            header_ok=True,
            payload_ok=True,
            header=hdr,
            payload=wire,
            rv=0,
            harq_combined=False,
            harq_rv_count=1,
            next_rv_needed=0,
            total_cfo_hz=0.0,
            sro_ppm=0.0,
            est_snr_db=18.0,
            evm_db=-20.0,
        )

    def _feed_rx(eng: OpenHFLinkEngine, rx_res: HARQRxResult) -> None:
        orig_dec = eng.phy.decode_harq_baseband
        eng.phy.decode_harq_baseband = lambda *a, **kw: rx_res  # type: ignore[method-assign]
        try:
            eng._handle_rx_packet(
                RxBurstPacket(
                    samples=np.zeros(16, dtype=np.complex64),
                    fs_hz=48000,
                    timestamp=time.monotonic(),
                    is_baseband=True,
                    carrier_hz=USB_CARRIER_HZ,
                )
            )
        finally:
            eng.phy.decode_harq_baseband = orig_dec  # type: ignore[method-assign]

    # 1. First wide G2 DATA on fresh narrow responder -> 1 CONN_ACK re-emitted AND payload delivered.
    eng1, got1 = _make_responder()
    f_data = L2Frame(
        ftype=FrameType.DATA,
        src=peer,
        dst=me,
        seq=5,
        stream_id=2,
        session_id=0x4242,
        flags=make_flags(fin=True),
        stream_offset=0,
        payload=b"hello-wide-data",
    )
    _feed_rx(eng1, _wide_rx(f_data))
    conn_acks1 = [c for c in eng1._pending_control_tx if c.frame.ftype == FrameType.CONN_ACK]
    assert len(conn_acks1) == 1, f"expected 1 re-emitted CONN_ACK on wide DATA, got {len(conn_acks1)}"
    assert got1 == [(2, 0, b"hello-wide-data", True)], f"wide DATA was not delivered: {got1}"

    # 2. First wide G2 DATA_BURST on fresh narrow responder -> 1 CONN_ACK re-emitted AND subframes delivered.
    eng2, got2 = _make_responder()
    f_burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=peer,
        dst=me,
        seq=6,
        stream_id=2,
        session_id=0x4242,
        flags=0,
        subframes=[
            SubFrame(stream_id=2, stream_offset=0, flags=make_flags(fin=True), payload=b"hello-wide-burst"),
        ],
    )
    _feed_rx(eng2, _wide_rx(f_burst))
    conn_acks2 = [c for c in eng2._pending_control_tx if c.frame.ftype == FrameType.CONN_ACK]
    assert len(conn_acks2) == 1, f"expected 1 re-emitted CONN_ACK on wide DATA_BURST, got {len(conn_acks2)}"
    assert got2 == [(2, 0, b"hello-wide-burst", True)], f"wide DATA_BURST was not delivered: {got2}"

    # 3. First wide G2 SACK on fresh narrow responder -> 1 CONN_ACK re-emitted AND in_flight ACKed.
    eng3, _ = _make_responder()
    eng3.send_stream_data(2, b"tx-payload", fin=True, compressible=False)
    with eng3._lock:
        tx_f, tx_g, tx_subs = eng3._pick_next_data_frame()
        eng3._set_in_flight(tx_f, gear_id=tx_g, subframes=tx_subs)
        inf_seq = tx_f.seq
    f_sack = L2Frame(
        ftype=FrameType.SACK,
        src=peer,
        dst=me,
        seq=7,
        session_id=0x4242,
        flags=0,
        meta={"ack_seq": inf_seq, "ok": True, "next_rv": 0, "sub_count": 1, "snr": 18.0, "evm": -20.0, "rec_gear": "N1"},
    )
    _feed_rx(eng3, _wide_rx(f_sack))
    conn_acks3 = [c for c in eng3._pending_control_tx if c.frame.ftype == FrameType.CONN_ACK]
    assert len(conn_acks3) == 1, f"expected 1 re-emitted CONN_ACK on wide SACK, got {len(conn_acks3)}"
    assert eng3._in_flight is None, "wide SACK must still ACK and clear in_flight"
    print("[PASS] PR #136 P1 #1: Python narrow responder re-emits CONN_ACK and delivers wide DATA/DATA_BURST/SACK")


def test_resume_preserves_pending_transfers_and_open_options_issue_136() -> None:
    """PR #136 P1 #2 & P2 #7: positive-offset resume preserves queued B; queued STREAM_OPEN options apply cleanly."""
    import numpy as np
    from open_hf_bench.framing import BurstHeader
    from open_hf_l2.frames import COMP_NONE, CallsignAddress, FrameType, L2Frame, pack_l2_frame
    from open_hf_l2.link_engine import OpenHFLinkEngine, USB_CARRIER_HZ
    from open_hf_l2.phy_bridge import HARQRxResult
    from open_hf_l2.rig_io import HFChannelConditions, RxBurstPacket, SimHFChannelHub

    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=32)
    eng = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), narrow_only=False)
    peer = CallsignAddress.parse("W2BBB")
    me = CallsignAddress.parse("W1AAA")
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = peer
        eng.session_id = 0x5252

    # 1. Two clients sharing one engine queue A (`abcdef`) then B (`next`), resume A at offset 2:
    #    daemon handles active resume once (no client STREAM_RESUME_REQ collision -> `cdef`, not `cdefxt`),
    #    emits STREAM_TX_DONE for A, and promotes B at offset 0 on flipped epoch!
    resume_cb_calls: list[tuple[int, int]] = []
    tx_done_events: list[tuple[int, int, int]] = []
    abort_events: list[tuple[int, str, str]] = []
    eng.on_stream_resume_req = lambda sid, off: resume_cb_calls.append((sid, off))
    eng.on_stream_tx_done = lambda sid, tid, nb: tx_done_events.append((sid, tid, nb))
    eng.on_stream_abort = lambda sid, side, by: abort_events.append((sid, side, by))

    eng.open_stream(2, name="a.txt", compressible=False, urgent=False, resume_offset=0)
    _, tid_a = eng.send_stream_data_with_transfer_id(2, b"abcdef", fin=True)
    assert tid_a is not None
    with eng._lock:
        fa, ga, subsa = eng._pick_next_data_frame()
        eng._set_in_flight(fa, gear_id=ga, subframes=subsa)
    eng.open_stream(2, name="b.txt", compressible=False, urgent=False, resume_offset=0)
    _, tid_b = eng.send_stream_data_with_transfer_id(2, b"next", fin=True)
    assert tid_b is not None and tid_b != tid_a
    resume_f = L2Frame(
        ftype=FrameType.STREAM_RESUME,
        src=peer,
        dst=me,
        seq=50,
        stream_id=2,
        session_id=0x5252,
        meta={"rx_offset": 2},
    )
    resume_wire = pack_l2_frame(resume_f)
    resume_rx = HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=BurstHeader(
            gear_id="G1",
            narrow_mode=False,
            n_payload_blocks=1,
            payload_len=len(resume_wire),
            callsign="W2BBB",
            seq_num=50,
        ),
        payload=resume_wire,
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=18.0,
        evm_db=-20.0,
    )
    orig_dec = eng.phy.decode_harq_baseband
    eng.phy.decode_harq_baseband = lambda *a, **kw: resume_rx  # type: ignore[method-assign]
    try:
        eng._handle_rx_packet(
            RxBurstPacket(
                samples=np.zeros(16, dtype=np.complex64),
                fs_hz=48000,
                timestamp=time.monotonic(),
                is_baseband=True,
                carrier_hz=USB_CARRIER_HZ,
            )
        )
    finally:
        eng.phy.decode_harq_baseband = orig_dec  # type: ignore[method-assign]
    # Daemon handled active resume atomically: clients were NOT asked to resubmit (no multi-client race!).
    assert resume_cb_calls == [], f"active resume must not ask clients to resubmit: {resume_cb_calls}"
    with eng._lock:
        fa_res, ga_res, subsa_res = eng._pick_next_data_frame()
        assert fa_res.stream_offset == 2 and fa_res.payload == b"cdef", f"got {fa_res.payload!r}"
        eng._set_in_flight(fa_res, gear_id=ga_res, subframes=subsa_res)
    eng._handle_sack_frame(
        L2Frame(
            ftype=FrameType.SACK,
            src=peer,
            dst=me,
            seq=51,
            session_id=0x5252,
            meta={"ack_seq": fa_res.seq, "ok": True, "next_rv": 0, "sub_count": 1},
        )
    )
    assert tx_done_events == [(2, tid_a, 6)], f"expected STREAM_TX_DONE for A, got {tx_done_events}"
    with eng._lock:
        fb, gb, subsb = eng._pick_next_data_frame()
        assert fb.stream_offset == 0 and fb.payload == b"next"
        assert (fb.tx_epoch & 1) == ((fa_res.tx_epoch & 1) ^ 1)
        eng._set_in_flight(fb, gear_id=gb, subframes=subsb)

    # 1b. Invalid-offset resume (rx_offset=8 for 4-byte `next` while `queued_c` is behind it)
    #     must explicitly abort the TX queue instead of stranding `queued_c` (#136 P1 #4).
    eng.send_stream_data(2, b"queued_c", fin=True, compressible=False)
    bad_res = L2Frame(
        ftype=FrameType.STREAM_RESUME,
        src=peer,
        dst=me,
        seq=52,
        stream_id=2,
        session_id=0x5252,
        meta={"rx_offset": 8},
    )
    bad_wire = pack_l2_frame(bad_res)
    bad_rx = HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=BurstHeader(
            gear_id="G1",
            narrow_mode=False,
            n_payload_blocks=1,
            payload_len=len(bad_wire),
            callsign="W2BBB",
            seq_num=52,
        ),
        payload=bad_wire,
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=18.0,
        evm_db=-20.0,
    )
    eng.phy.decode_harq_baseband = lambda *a, **kw: bad_rx  # type: ignore[method-assign]
    try:
        eng._handle_rx_packet(
            RxBurstPacket(
                samples=np.zeros(16, dtype=np.complex64),
                fs_hz=48000,
                timestamp=time.monotonic(),
                is_baseband=True,
                carrier_hz=USB_CARRIER_HZ,
            )
        )
    finally:
        eng.phy.decode_harq_baseband = orig_dec  # type: ignore[method-assign]
    assert abort_events == [(2, "tx", "local")], f"invalid-offset resume must emit TX abort: {abort_events}"
    assert eng.stream_tx_unacked_bytes(2) == 0 and not eng._streams[2].pending_transfers

    # 2. Queued STREAM_OPEN options: A compressible=True/urgent=False, B compressible=False/urgent=True, C back to True/False.
    hub2 = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=33)
    eng2 = OpenHFLinkEngine("W1AAA", hub2.register("W1AAA"), narrow_only=False)
    with eng2._lock:
        eng2.state = "CONNECTED"
        eng2.peer_addr = peer
        eng2.session_id = 0x5353
    eng2.open_stream(2, name="a", compressible=True, urgent=False)
    eng2.send_stream_data(2, b"A" * 120, fin=True)
    with eng2._lock:
        f_a, g_a, s_a = eng2._pick_next_data_frame()
        assert not f_a.is_urgent and len(f_a.payload) < 40
        eng2._set_in_flight(f_a, gear_id=g_a, subframes=s_a)
    eng2.open_stream(2, name="b", compressible=False, urgent=True)
    assert eng2._streams[2].compressible is True and eng2._streams[2].urgent is False
    eng2.send_stream_data(2, b"B" * 120, fin=True)
    eng2._handle_sack_frame(
        L2Frame(
            ftype=FrameType.SACK,
            src=peer,
            dst=me,
            seq=1,
            session_id=0x5353,
            meta={"ack_seq": f_a.seq, "ok": True, "next_rv": 0, "sub_count": 1},
        )
    )
    with eng2._lock:
        f_b, g_b, s_b = eng2._pick_next_data_frame()
        assert f_b.is_urgent is True, "B must use urgent=True from its queued STREAM_OPEN"
        assert f_b.comp_alg == COMP_NONE and len(f_b.payload) == 120, "B must remain uncompressed"
        eng2._set_in_flight(f_b, gear_id=g_b, subframes=s_b)
    eng2.open_stream(2, name="c", compressible=True, urgent=False)
    eng2.send_stream_data(2, b"C" * 120, fin=True)
    eng2._handle_sack_frame(
        L2Frame(
            ftype=FrameType.SACK,
            src=peer,
            dst=me,
            seq=2,
            session_id=0x5353,
            meta={"ack_seq": f_b.seq, "ok": True, "next_rv": 0, "sub_count": 1},
        )
    )
    with eng2._lock:
        f_c, _, _ = eng2._pick_next_data_frame()
        assert f_c.is_urgent is False, "C must not inherit urgent=True from B"
        assert len(f_c.payload) < 40, "C must be compressed"
    print("[PASS] PR #136 P1 #2 & P2 #7: Python resume preserves queued B & STREAM_OPEN options do not leak")


def test_short_sack_nack_rechunks_wide_in_flight_to_narrow_rv0_issue_136() -> None:
    """PR #136 P1 #4: wide->narrow switch on SHORT_SACK(ok=False, next_rv=1) re-chunks wide DATA to narrow RV0."""
    from open_hf_l2.frames import CallsignAddress, FrameType, L2Frame, make_flags
    from open_hf_l2.link_engine import OpenHFLinkEngine, is_narrow_gear
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend

    hub = SimHFChannelHub(HFChannelConditions(snr_db=22.0), seed=34)
    eng = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), narrow_only=False)
    peer = CallsignAddress.parse("W2BBB")
    me = CallsignAddress.parse("W1AAA")
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = peer
        eng.session_id = 0x6464

    eng.send_stream_data(2, b"W" * 260, fin=True, compressible=False)
    with eng._lock:
        wf, wg, ws = eng._pick_next_data_frame()
        assert not is_narrow_gear(wg)
        eng._set_in_flight(wf, gear_id=wg, subframes=ws)
        old_seq = wf.seq

    # Switch to narrow v2 (as SHORT_SACK handler does) and feed NACK(ok=False, next_rv=1).
    with eng._lock:
        eng._session_forced_narrow = True
        eng.narrow_only = True
        eng.peer_narrow_v2 = True
        eng.acm = eng._new_narrow_acm(True)
        eng.control_gear = "N1"
    eng._handle_sack_frame(
        L2Frame(
            ftype=FrameType.SACK,
            src=peer,
            dst=me,
            seq=0,
            session_id=0x6464,
            flags=make_flags(narrow=True),
            meta={"ack_seq": old_seq, "ok": False, "next_rv": 1, "sub_count": 1, "rec_gear": "N1", "snr": 12.0, "evm": -14.0},
        )
    )
    with eng._lock:
        assert eng._in_flight is None, "wide in_flight must be cleared so G2 RV1 is never transmitted"
        nf, ng, _ = eng._pick_next_data_frame()
        assert is_narrow_gear(ng), f"next on-air gear must be narrow, got {ng}"
        assert nf.seq != old_seq, "re-chunked narrow frame must use fresh seq"
    print("[PASS] PR #136 P1 #4: Python wide->narrow SHORT_SACK NACK re-chunks to narrow RV0")


def test_cli_file_tx_trackers_unequal_sizes_and_skipped_epoch_issue_136() -> None:
    """PR #136 P1 #2, P2 #5, P2 #6, P2 #8: submission-keyed completion, partial-SACK/abort safety, and serialized L2ApiClient."""
    import json
    import socket
    import threading
    from open_hf_l2.api_server import L2ApiClient
    from open_hf_l2.cli import _FifoFileTxTracker, _SingleFileSendTracker

    # 1. Interactive `/sendfile` FIFO tracker with daemon transfer_ids (A=150 B tid=1, B=100 B tid=2):
    #    stale mid-resume or boundary LINK_STATUS snapshots MUST NOT falsely mark A 100% ACKed!
    tr = _FifoFileTxTracker()
    a_it = tr.begin_enqueue("a.bin", 150)
    tr.finish_enqueue(a_it, ok=True, transfer_id=1)
    b_it = tr.begin_enqueue("b.bin", 100)
    tr.finish_enqueue(b_it, ok=True, transfer_id=2)

    stale_mid = tr.apply_link_status(
        {"state": "CONNECTED", "stream_tx_acked": {"2": 0}, "stream_tx_unacked": {"2": 100}, "tx_gear": "G4", "harq_repairs_tx": 0}
    )
    assert not any("Sent a.bin" in l for l in stale_mid), f"stale status must NOT mark A complete: {stale_mid}"
    assert len(tr.items) == 2

    # Authoritative STREAM_TX_DONE(tid=1) completes A; B remains pending until STREAM_TX_DONE(tid=2).
    done_a = tr.apply_stream_tx_done({"event": "STREAM_TX_DONE", "stream_id": 2, "transfer_id": 1, "bytes": 150})
    assert any("Sent a.bin (100% ACKed" in l for l in done_a)
    assert len(tr.items) == 1 and tr.items[0].name == "b.bin"
    done_b = tr.apply_stream_tx_done({"event": "STREAM_TX_DONE", "stream_id": 2, "transfer_id": 2, "bytes": 100})
    assert any("Sent b.bin (100% ACKed" in l for l in done_b)
    assert not tr.items

    # Legacy daemon fallback (transfer_id=None) still handles skipped epoch boundaries cleanly.
    tr_leg = _FifoFileTxTracker()
    i1 = tr_leg.begin_enqueue("a.bin", 150)
    tr_leg.finish_enqueue(i1, ok=True, transfer_id=None)
    i2 = tr_leg.begin_enqueue("b.bin", 100)
    tr_leg.finish_enqueue(i2, ok=True, transfer_id=None)
    lines_skip = tr_leg.apply_link_status(
        {"state": "CONNECTED", "stream_tx_acked": {"2": 40}, "stream_tx_unacked": {"2": 60}, "tx_gear": "G4", "harq_repairs_tx": 0}
    )
    assert any("Sent a.bin (100% ACKed" in l for l in lines_skip)
    assert any("b.bin 40 / 100 B (40%)" in l for l in lines_skip)

    # 2. Single-file `ohf-file send` tracker (#2):
    #    - Partial SACK (ack_bitmap=0b10 -> acked=306, unacked=256 on 306 B) MUST NOT return completed!
    s_part = _SingleFileSendTracker(total_stream=306, transfer_id=7)
    _, done_p = s_part.update({"stream_tx_acked": {"2": 306}, "stream_tx_unacked": {"2": 256}})
    assert done_p is False, "partial SACK (306, 256) must NEVER report completion"
    # Even legacy (transfer_id=None) must NOT report completion on (306, 256) or abort (0, 0).
    s_leg = _SingleFileSendTracker(total_stream=306, transfer_id=None)
    assert s_leg.update({"stream_tx_acked": {"2": 306}, "stream_tx_unacked": {"2": 256}})[1] is False
    assert s_leg.update({"stream_tx_acked": {"2": 0}, "stream_tx_unacked": {"2": 0}})[1] is False

    #    - Abort event fails immediately; (0, 0) status never reports success.
    err_ab, done_ab = s_part.apply_event({"event": "STREAM_ABORT", "stream_id": 2, "side": "tx", "by": "peer"})
    assert err_ab is not None and done_ab is False

    #    - Positive STREAM_TX_DONE(tid=7) completes cleanly even if B is queued behind A or epoch skipped!
    s_ok = _SingleFileSendTracker(total_stream=150, transfer_id=7)
    assert s_ok.update({"stream_tx_acked": {"2": 40}, "stream_tx_unacked": {"2": 60}})[1] is False
    err_ok, done_ok = s_ok.apply_event({"event": "STREAM_TX_DONE", "stream_id": 2, "transfer_id": 7, "bytes": 150})
    assert err_ok is None and done_ok is True

    # 3. `L2ApiClient.open_and_send_stream_data` serializes concurrent open/data pairs & checks `ok` (#6).
    srv_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv_sock.bind(("127.0.0.1", 0))
    srv_sock.listen(1)
    port = srv_sock.getsockname()[1]
    seen_cmds: list[tuple[str, str]] = []
    first_open_seen = threading.Event()
    release_first_open = threading.Event()

    def _mock_srv() -> None:
        conn, _ = srv_sock.accept()
        buf = b""
        try:
            while len(seen_cmds) < 5:
                chunk = conn.recv(4096)
                if not chunk:
                    break
                buf += chunk
                while b"\n" in buf:
                    raw_line, buf = buf.split(b"\n", 1)
                    req = json.loads(raw_line.decode("utf-8"))
                    cmd = req["cmd"]
                    tag = req.get("name", "") if cmd == "STREAM_OPEN" else req.get("data_b64", "")
                    seen_cmds.append((cmd, tag))
                    if len(seen_cmds) == 1:
                        first_open_seen.set()
                        release_first_open.wait(timeout=3.0)
                    if req.get("name") == "reject_me":
                        reply = {"ok": False, "cmd": cmd, "error": "rejected"}
                    else:
                        reply = {"ok": True, "cmd": cmd, "transfer_id": len(seen_cmds)}
                    conn.sendall((json.dumps(reply) + "\n").encode("utf-8"))
        finally:
            conn.close()
            srv_sock.close()

    t_srv = threading.Thread(target=_mock_srv, daemon=True)
    t_srv.start()
    client = L2ApiClient("127.0.0.1", port)
    try:
        res1: list[dict] = []
        res2: list[dict] = []
        t1 = threading.Thread(
            target=lambda: res1.append(client.open_and_send_stream_data(2, b"AAA", name="f1", fin=True))
        )
        t2 = threading.Thread(
            target=lambda: res2.append(client.open_and_send_stream_data(2, b"BBB", name="f2", fin=True))
        )
        t1.start()
        assert first_open_seen.wait(timeout=3.0)
        t2.start()
        time.sleep(0.05)  # Give t2 time to block on _cmd_lock while t1's STREAM_OPEN is stalled
        release_first_open.set()
        t1.join(timeout=3.0)
        t2.join(timeout=3.0)
        assert res1 and res1[0]["ok"] is True
        assert res2 and res2[0]["ok"] is True
        assert [c for c, _ in seen_cmds[:4]] == [
            "STREAM_OPEN",
            "STREAM_DATA",
            "STREAM_OPEN",
            "STREAM_DATA",
        ], f"concurrent open/data pairs interleaved: {seen_cmds}"
        assert seen_cmds[0][1] == "f1" and seen_cmds[2][1] == "f2"
        # Rejected STREAM_OPEN must return ok=False without sending STREAM_DATA.
        rej = client.open_and_send_stream_data(2, b"CCC", name="reject_me", fin=True)
        assert rej["ok"] is False and len(seen_cmds) == 5
    finally:
        client.close()
        t_srv.join(timeout=3.0)
    print("[PASS] PR #136 P1 #2, P2 #5, P2 #6, P2 #8: submission-keyed completion, partial-SACK/abort safety & atomic client")


def test_scanning_gateway_connect_cadence_and_hdr_only_pending_hold_issue_111():
    """Issue #111: CONNECT retries cap at 2.5s (G1) / 3.0s (G0/N1) and HDR_ONLY holds PENDING briefly."""
    from open_hf_l2.link_engine import (
        CONNECT_RETRY_NARROW_OR_ROBUST_SEC,
        CONNECT_RETRY_WIDE_SEC,
    )
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub, SimRigBackend
    from open_hf_l2.winlink_shim import (
        RX_PENDING_HDR_ONLY_HOLD_SEC,
        RX_PENDING_MAX_HOLD_SEC,
        RX_PENDING_ORPHAN_GRACE_SEC,
        WinlinkTncShim,
    )

    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=111)
    eng = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=6.0)
    with eng._lock:
        eng.state = "CONNECTING"
        assert abs(eng._compute_retry_timeout_locked(False, False, True, "G1") - CONNECT_RETRY_WIDE_SEC) < 1e-9
        assert abs(eng._compute_retry_timeout_locked(False, False, True, "G0") - CONNECT_RETRY_NARROW_OR_ROBUST_SEC) < 1e-9
        assert abs(eng._compute_retry_timeout_locked(False, False, True, "N1") - CONNECT_RETRY_NARROW_OR_ROBUST_SEC) < 1e-9
        eng.ack_timeout_sec = 0.05
        assert abs(eng._compute_retry_timeout_locked(False, False, True, "G1") - 0.05) < 1e-9
        eng.ack_timeout_sec = 6.0
        eng.state = "CONNECTED"
        eng.connect_originator = "local"
        assert abs(eng._compute_retry_timeout_locked(True, False, False, "G2") - 6.0) < 1e-9

    # Calling connect() initializes in_flight.retry_timeout_sec to the wide scanning cap (and narrow to 3.0s).
    with eng._lock:
        eng.state = "IDLE"
        eng.ack_timeout_sec = 6.0
    eng.connect("HB9AK")
    with eng._lock:
        assert eng._in_flight is not None
        assert abs(eng._in_flight.retry_timeout_sec - CONNECT_RETRY_WIDE_SEC) < 1e-9

    narrow_eng = OpenHFLinkEngine("W1AAA", hub.register("W1AAA-N"), ack_timeout_sec=6.0, narrow_only=True)
    narrow_eng.connect("HB9AK")
    with narrow_eng._lock:
        assert narrow_eng._in_flight is not None
        assert abs(narrow_eng._in_flight.retry_timeout_sec - CONNECT_RETRY_NARROW_OR_ROBUST_SEC) < 1e-9

    # Real _handle_rx_packet -> last_rx_was_hdr_only + WinlinkTncShim._on_rx_burst_done end-to-end.
    import numpy as np
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
    from open_hf_l2.phy_bridge import HARQPhyModem
    from open_hf_l2.rig_io import RxBurstPacket

    gw = OpenHFLinkEngine("HB9AK", hub.register("HB9AK"), ack_timeout_sec=6.0)
    gw.set_registered_callsigns(["HB9AK", "HB9AK-10"])
    shim = WinlinkTncShim(gw, host="127.0.0.1", ctrl_port=0, data_port=0)

    frm = L2Frame(ftype=FrameType.CONNECT, src=CallsignAddress.parse("W1AAA"), dst=CallsignAddress.parse("HB9AK"), seq=1, session_id=0x5151)
    wire = pack_l2_frame(frm)
    phy = HARQPhyModem()

    def _corrupt_tail(iq):
        arr = iq.copy()
        s0 = (len(arr) * 65) // 100
        pat = np.where((np.arange(len(arr) - s0) % 2) == 0, 25.0 - 25.0j, -25.0 + 25.0j)
        arr[s0:] = pat
        return arr

    # G2 (data gear), rv=1, and self/alias HDR_ONLY must NOT set last_rx_was_hdr_only.
    for gear, call, seq, rv in [("G2", "W1AAA", 10, 0), ("G1", "W1AAA", 11, 1), ("G1", "HB9AK", 12, 0), ("G1", "HB9AK-10", 13, 0)]:
        tx = phy.encode_harq_burst(wire, gear_id=gear, callsign=call, seq_num=seq, rv=rv)
        gw._handle_rx_packet(RxBurstPacket(samples=_corrupt_tail(tx.baseband_iq), fs_hz=48000.0, timestamp=0.0, carrier_hz=1500.0, is_baseband=True, mode_hint="wide"))
        assert gw.last_rx_was_hdr_only() is False, f"unexpected HDR_ONLY hold for {gear} {call} rv={rv}"

    # Remote G1 rv=0 HDR_ONLY sets last_rx_was_hdr_only=True and _on_rx_burst_done arms the 6.0s hold (no CANCELPENDING).
    sent_lines: list[str] = []
    shim._send_ctrl_line = lambda line: sent_lines.append(line)  # type: ignore[method-assign]
    t0 = 100.0
    assert shim._poll_rx_pending_locked(True, False, t0) == "PENDING"
    tx_g1 = phy.encode_harq_burst(wire, gear_id="G1", callsign="W1AAA", seq_num=14, rv=0)
    gw._handle_rx_packet(RxBurstPacket(samples=_corrupt_tail(tx_g1.baseband_iq), fs_hz=48000.0, timestamp=0.0, carrier_hz=1500.0, is_baseband=True, mode_hint="wide"))
    assert gw.last_rx_was_hdr_only() is True
    assert "CANCELPENDING" not in sent_lines
    assert shim._rx_pending_hdr_only_until is not None

    # Hold survives past 1.5s orphan grace and expires at 6.0s; still capped by 15s RX_PENDING_MAX_HOLD_SEC.
    t_done = t0 + 0.8
    shim._rx_pending_hdr_only_until = t_done + RX_PENDING_HDR_ONLY_HOLD_SEC
    shim._rx_burst_cleared_at = None
    assert shim._poll_rx_pending_locked(False, False, t_done + RX_PENDING_ORPHAN_GRACE_SEC + 0.5) is None
    assert shim._poll_rx_pending_locked(False, False, t_done + RX_PENDING_HDR_ONLY_HOLD_SEC) == "CANCELPENDING"

    # Full-length N1 (~6.74 s) and G0 (~15.14 s) retry timelines (Grok PR #138 #1 + re-review #1):
    t_n1 = 200.0
    assert shim._poll_rx_pending_locked(True, False, t_n1 + 0.90) == "PENDING"
    shim._rx_pending_hdr_only_until = t_n1 + 6.90 + RX_PENDING_HDR_ONLY_HOLD_SEC
    shim._rx_pending_retry_used = True
    shim._rx_burst_cleared_at = None
    assert shim._poll_rx_pending_locked(False, False, t_n1 + 10.50) is None
    assert shim._poll_rx_pending_locked(True, False, t_n1 + 11.80) is None
    assert shim._poll_rx_pending_locked(True, False, t_n1 + 15.90) is None, "must not CANCELPENDING mid-N1 retry"
    assert shim._poll_rx_pending_locked(True, False, t_n1 + 17.35) is None, "must stay PENDING through N1 decode"
    # Stuck detector during N1 retry still cancels at retry_lock + RX_PENDING_MAX_HOLD_SEC (18 s).
    assert shim._poll_rx_pending_locked(True, False, t_n1 + 11.80 + RX_PENDING_MAX_HOLD_SEC) == "CANCELPENDING"
    assert shim._poll_rx_pending_locked(False, False, t_n1 + 11.80 + RX_PENDING_MAX_HOLD_SEC + 0.5) is None

    # G0 (~15.14 s) fallback retry: PENDING @ 0.90s -> HDR_ONLY @ 15.30s -> stays PENDING past
    # 15.90s and 20.00s -> retry lock @ 20.20s -> stays PENDING through 34.15s -> stuck cancels @ 38.20s.
    t_g0 = 300.0
    assert shim._poll_rx_pending_locked(True, False, t_g0 + 0.90) == "PENDING"
    assert shim._poll_rx_pending_locked(True, False, t_g0 + 15.30) is None
    shim._rx_pending_hdr_only_until = t_g0 + 15.30 + RX_PENDING_HDR_ONLY_HOLD_SEC
    shim._rx_pending_retry_used = True
    shim._rx_burst_cleared_at = None
    assert shim._poll_rx_pending_locked(False, False, t_g0 + 15.90) is None, "G0 grace must not cancel at 15.90s"
    assert shim._poll_rx_pending_locked(False, False, t_g0 + 20.00) is None
    assert shim._poll_rx_pending_locked(True, False, t_g0 + 20.20) is None
    assert shim._poll_rx_pending_locked(True, False, t_g0 + 34.15) is None, "G0 retry must stay PENDING through 34.15s"
    assert shim._poll_rx_pending_locked(True, False, t_g0 + 20.20 + RX_PENDING_MAX_HOLD_SEC) == "CANCELPENDING"
    assert shim._poll_rx_pending_locked(False, False, t_g0 + 39.00) is None

    # Next noise burst clears last_rx_was_hdr_only.
    gw._handle_rx_packet(RxBurstPacket(samples=np.zeros(4000, dtype=np.complex64), fs_hz=48000.0, timestamp=0.0, carrier_hz=1500.0, is_baseband=True, mode_hint="wide"))
    assert gw.last_rx_was_hdr_only() is False

    # Queued CONN_ACK during turnaround guard prevents second CONNECT TX on single worker (Grok #2).
    class _QueuedAckRig(SimRigBackend):
        def __init__(self, hub_i, cs):
            super().__init__(hub_i, cs)
            self.tx_count = 0
            self.tx_rvs: list[int] = []
            self.deferred_ack = None

        def transmit(self, baseband_iq, usb_audio):
            self.tx_count += 1
            dec = HARQPhyModem().decode_harq_baseband(baseband_iq, mode="wide", carrier_hz=1500.0)
            self.tx_rvs.append(int(dec.rv))

        def rx_turnaround_guard_sec(self) -> float:
            if self.tx_count >= 1 and self.deferred_ack is not None:
                pkt = self.deferred_ack
                self.deferred_ack = None
                self._rx_q.put(pkt)
            return 0.05

    hub_q = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=138)
    rig_q = _QueuedAckRig(hub_q, "W1AAA")
    caller_q = OpenHFLinkEngine("W1AAA", rig_q, ack_timeout_sec=0.15)
    caller_q.connect("HB9AK")
    with caller_q._lock:
        sid_q = caller_q.session_id
        cseq_q = caller_q._in_flight.seq
    caller_q.start()
    try:
        t_wait = time.monotonic() + 3.0
        while rig_q.tx_count < 1 and time.monotonic() < t_wait:
            time.sleep(0.01)
        assert rig_q.tx_count == 1
        ack_f = L2Frame(
            ftype=FrameType.CONN_ACK,
            src=CallsignAddress.parse("HB9AK"),
            dst=CallsignAddress.parse("W1AAA"),
            seq=1,
            session_id=sid_q,
            meta={"ack_seq": cseq_q, "gear": "G2", "proto": "ohf2800-l2-v3.2", "snr": 15.0, "evm": -18.0},
        )
        ack_tx = phy.encode_harq_burst(pack_l2_frame(ack_f), gear_id="G1", callsign="HB9AK", seq_num=1, rv=0)
        rig_q.deferred_ack = RxBurstPacket(samples=ack_tx.baseband_iq, fs_hz=48000.0, timestamp=time.monotonic(), carrier_hz=1500.0, is_baseband=True, mode_hint="wide")
        with caller_q._lock:
            caller_q._last_rx_burst_mono = time.monotonic()
        t_conn = time.monotonic() + 3.0
        while caller_q.state != "CONNECTED" and time.monotonic() < t_conn:
            time.sleep(0.01)
        assert caller_q.state == "CONNECTED", f"expected CONNECTED, got {caller_q.state}"
        assert rig_q.tx_count == 1, f"queued CONN_ACK must suppress duplicate CONNECT TX, got tx_count={rig_q.tx_count}"
    finally:
        caller_q.stop()

    # Grok re-review #2 (Python): deferred DATA HARQ RV1 repair sends RV1 immediately after noise without 6s stall.
    rig_d = _QueuedAckRig(hub_q, "W1AAA-D")
    eng_d = OpenHFLinkEngine("W1AAA", rig_d, ack_timeout_sec=6.0)
    with eng_d._lock:
        eng_d.state = "CONNECTED"
        eng_d.peer_addr = CallsignAddress.parse("HB9AK")
        eng_d.session_id = 0x7777
        eng_d.connect_originator = "local"
    eng_d.send_stream_data(1, b"Python RV1 defer payload", fin=True, compressible=False)
    eng_d._run_tick()
    assert rig_d.tx_rvs == [0]
    dseq = eng_d._in_flight.seq
    nack_f = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("HB9AK"),
        dst=CallsignAddress.parse("W1AAA"),
        seq=1,
        session_id=0x7777,
        meta={"ack_seq": dseq, "ok": False, "next_rv": 1, "sub_count": 1, "snr": 10.0, "evm": -14.0},
    )
    eng_d._handle_sack_frame(nack_f)
    rig_d.deferred_ack = RxBurstPacket(samples=np.zeros(2000, dtype=np.complex64), fs_hz=48000.0, timestamp=time.monotonic(), carrier_hz=1500.0, is_baseband=True, mode_hint="wide")
    with eng_d._lock:
        eng_d._last_rx_burst_mono = time.monotonic()
    t_before = time.monotonic()
    eng_d._run_tick()  # deferred by noise burst during turnaround guard
    assert rig_d.tx_rvs == [0]
    assert eng_d._in_flight.nack_ready is True and eng_d._in_flight.rv == 1
    eng_d._run_tick()  # drains noise and IMMEDIATELY sends RV1 (well under 6s!)
    assert rig_d.tx_rvs == [0, 1], f"expected immediate RV1 after noise drain, got {rig_d.tx_rvs}"
    assert (time.monotonic() - t_before) < 2.0, "RV1 repair must not stall for 6s timeout"

    # Grok re-review #3 (Python): [noise, CONN_ACK] queued on final timeout reaches CONNECTED.
    rig_t = _QueuedAckRig(hub_q, "W1AAA-T")
    eng_t = OpenHFLinkEngine("W1AAA", rig_t, ack_timeout_sec=0.05, max_harq_attempts=1, max_link_timeouts=1)
    eng_t.connect("HB9AK")
    sid_t = eng_t.session_id
    cseq_t = eng_t._in_flight.seq
    eng_t._run_tick()  # transmits final CONNECT attempt
    assert rig_t.tx_count == 1
    ack_t = L2Frame(
        ftype=FrameType.CONN_ACK,
        src=CallsignAddress.parse("HB9AK"),
        dst=CallsignAddress.parse("W1AAA"),
        seq=1,
        session_id=sid_t,
        meta={"ack_seq": cseq_t, "gear": "G2", "proto": "ohf2800-l2-v3.2", "snr": 15.0, "evm": -18.0},
    )
    ack_t_tx = phy.encode_harq_burst(pack_l2_frame(ack_t), gear_id="G1", callsign="HB9AK", seq_num=1, rv=0)
    rig_t._rx_q.put(RxBurstPacket(samples=np.zeros(2000, dtype=np.complex64), fs_hz=48000.0, timestamp=time.monotonic(), carrier_hz=1500.0, is_baseband=True, mode_hint="wide"))
    rig_t._rx_q.put(RxBurstPacket(samples=ack_t_tx.baseband_iq, fs_hz=48000.0, timestamp=time.monotonic(), carrier_hz=1500.0, is_baseband=True, mode_hint="wide"))
    time.sleep(0.08)
    eng_t._run_tick()
    assert eng_t.state == "CONNECTED", f"queued CONN_ACK behind noise on final timeout must reach CONNECTED, got {eng_t.state}"

    # Grok re-review #4: actual streaming detector lock rate across 4.0s windows of a full Winlink G1 CONNECT + 2s gap.
    from open_hf_l2.rig_io import AUDIO_FS_HZ, MultiSlotBurstDetector
    g1_eng = OpenHFLinkEngine("W1AAA", hub_q.register("W1AAA-S"), ack_timeout_sec=6.0)
    g1_eng.capabilities.append("winlink")
    g1_eng.connect("HB9AK")
    g1_tx = phy.encode_harq_burst(g1_eng._in_flight.wire_bytes, gear_id="G1", callsign="W1AAA", seq_num=1, rv=0)
    gap_n = int(round(CONNECT_RETRY_WIDE_SEC * AUDIO_FS_HZ))
    cycle_audio = np.concatenate([g1_tx.usb_audio, np.zeros(gap_n, dtype=np.float32)])
    loop_audio = np.concatenate([cycle_audio, cycle_audio, cycle_audio])
    dwell_n = int(round(4.0 * AUDIO_FS_HZ))
    blk_n = int(round(0.05 * AUDIO_FS_HZ))
    locks = 0
    for step in range(20):
        off = int(round((step / 20.0) * len(cycle_audio)))
        win = loop_audio[off : off + dwell_n]
        det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=[], scan_interval_sec=0.25)
        locked = False
        for i in range(0, len(win), blk_n):
            det.push(win[i : i + blk_n])
            if det._active:
                locked = True
                break
        if locked:
            locks += 1
    assert locks >= 16, f"expected >=16/20 streaming detector locks on 4.0s G1 dwell (2.0s gap), got {locks}/20"

    # Grok PR #138 re-review at 08c08bc (Python): sustained RX backlog with default retry budget
    # must expire to IDLE without keying over pending RX, while clearing backlog resumes retry.
    from open_hf_l2 import link_engine as le_mod
    from open_hf_l2.link_engine import MAX_RX_DRAIN_PER_TICK

    fake_now = [1000.0]
    orig_mono = le_mod.time.monotonic
    le_mod.time.monotonic = lambda: fake_now[0]
    try:
        rig_b = _QueuedAckRig(hub_q, "W1AAA-BL")
        rig_b.rx_turnaround_guard_sec = lambda: 0.0  # type: ignore[method-assign]
        eng_b = OpenHFLinkEngine("W1AAA", rig_b, ack_timeout_sec=6.0, max_link_timeouts=3, max_harq_attempts=5)
        eng_b.connect("HB9AK")
        eng_b._run_tick()
        assert rig_b.tx_count == 1

        noise_pkt = lambda: RxBurstPacket(samples=np.zeros(1000, dtype=np.complex64), fs_hz=48000.0, timestamp=fake_now[0], carrier_hz=1500.0, is_baseband=True, mode_hint="wide")
        for _ in range(9):
            rig_b._rx_q.put(noise_pkt())
        for _ in range(24):
            fake_now[0] += 5.0
            eng_b._run_tick()
            if eng_b.state == "IDLE":
                break
            for _ in range(MAX_RX_DRAIN_PER_TICK):
                rig_b._rx_q.put(noise_pkt())
        assert eng_b.state == "IDLE", f"sustained RX backlog must expire CONNECTING to IDLE, got {eng_b.state}"
        assert rig_b.tx_count == 1, f"must not key over pending RX, got tx_count={rig_b.tx_count}"
        assert eng_b.last_disconnect_reason == "timeout"

        # Temporary backlog that clears resumes ordinary CONNECT retry cleanly.
        while not rig_b._rx_q.empty():
            rig_b._rx_q.get_nowait()
        rig_b.tx_count = 0
        eng_b.connect("HB9AK")
        eng_b._run_tick()
        assert rig_b.tx_count == 1
        for _ in range(9):
            rig_b._rx_q.put(noise_pkt())
        for _ in range(2):
            fake_now[0] += 5.0
            eng_b._run_tick()
            for _ in range(MAX_RX_DRAIN_PER_TICK):
                rig_b._rx_q.put(noise_pkt())
        assert eng_b.state == "CONNECTING" and rig_b.tx_count == 1
        fake_now[0] += 5.0
        eng_b._run_tick()
        fake_now[0] += 5.0
        eng_b._run_tick()
        assert eng_b.state == "CONNECTING" and rig_b.tx_count == 2

        # Grok PR #138 watchdog recheck at 305aed7 (Python): matching narrow Short-SACK must clear
        # _rx_defer_wait_since so a second backlog 40 s later gets a fresh budget and transmits DATA #2.
        from open_hf_l2.phy_bridge import ShortSack

        while not rig_b._rx_q.empty():
            rig_b._rx_q.get_nowait()
        rig_b.tx_count = 0
        eng_ss = OpenHFLinkEngine("W1AAA", rig_b, ack_timeout_sec=6.0, max_link_timeouts=3, narrow_only=True)
        with eng_ss._lock:
            eng_ss.state = "CONNECTED"
            eng_ss.peer_addr = CallsignAddress.parse("HB9AK")
            eng_ss.session_id = 0x55AA
            eng_ss.connect_originator = "local"
            eng_ss.peer_narrow_v2 = True
            eng_ss.acm.set_extended_narrow(True)
            eng_ss._last_peer_rx_mono = fake_now[0]
        eng_ss.send_stream_data(1, b"first narrow payload", fin=False, compressible=False)
        eng_ss._run_tick()
        assert rig_b.tx_count == 1
        seq1 = eng_ss._in_flight.seq

        ss_obj = ShortSack(
            session_id=0x55AA,
            ack_seq=seq1,
            ok=True,
            next_rv=0,
            sub_count=1,
            ack_bitmap=0x01,
            rec_gear="N2",
            snr_db=12.0,
            evm_db=-16.0,
            robust_bpsk=False,
        )
        ss_tx = phy.encode_narrow_short_sack(ss_obj, carrier_hz=1500.0)
        narrow_noise = lambda: RxBurstPacket(samples=np.zeros(1000, dtype=np.complex64), fs_hz=48000.0, timestamp=fake_now[0], carrier_hz=1500.0, is_baseband=True, mode_hint="narrow")
        for _ in range(9):
            rig_b._rx_q.put(narrow_noise())
        rig_b._rx_q.put(RxBurstPacket(samples=ss_tx.baseband_iq, fs_hz=48000.0, timestamp=fake_now[0], carrier_hz=1500.0, is_baseband=True, mode_hint="narrow"))

        fake_now[0] += 6.5
        eng_ss._run_tick()  # drains 8 noise, defers retry (stamps _rx_defer_wait_since)
        assert eng_ss._rx_defer_wait_since > 0.0 and rig_b.tx_count == 1
        eng_ss._run_tick()  # drains 1 noise + Short-SACK -> clears _rx_defer_wait_since!
        assert eng_ss.state == "CONNECTED" and eng_ss._in_flight is None
        assert eng_ss._rx_defer_wait_since == 0.0, "matching Short-SACK must clear _rx_defer_wait_since"

        fake_now[0] += 40.0
        eng_ss.send_stream_data(1, b"second narrow payload", fin=False, compressible=False)
        for _ in range(9):
            rig_b._rx_q.put(narrow_noise())
        eng_ss._run_tick()  # drains 8 noise, defers DATA #2 with fresh watchdog budget
        assert eng_ss.state == "CONNECTED" and rig_b.tx_count == 1
        eng_ss._run_tick()  # drains last noise and transmits DATA #2
        assert eng_ss.state == "CONNECTED" and rig_b.tx_count == 2
    finally:
        le_mod.time.monotonic = orig_mono

    print(f"[PASS] Issue #111: G0/N1 3-phase PENDING hold, RV1 defer, queued-ACK timeout, RX-backlog watchdog, & G1 detector lock ({locks}/20)")


def test_wide_connected_data_bypasses_passive_busy_while_connect_obeys_issue_140() -> None:
    """Issue #140: Wide CONNECTED Winlink FQ transmits under passive BUSY; CONNECT still obeys BUSY."""
    from open_hf_l2.callsign import CallsignAddress
    from open_hf_l2.link_engine import OpenHFLinkEngine
    from open_hf_l2.rig_io import HFChannelConditions, SimHFChannelHub

    hub = SimHFChannelHub(HFChannelConditions(snr_db=20.0))
    be = hub.register("HB9AK")
    eng = OpenHFLinkEngine("HB9AK", be, ack_timeout_sec=6.0, max_link_timeouts=3, cw_id_enabled=False)

    # 1. Active Wide CONNECTED session: passive passband BUSY must not stall FQ or arm busy watchdog.
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("HB9AUR")
        eng.session_id = 0x1400
        eng.session_carrier_hz = 1500.0
        eng._last_peer_rx_mono = time.monotonic()
    eng.open_stream(5, "winlink-b2f", compressible=False)
    eng.send_stream_data(5, b"FQ\r")
    be.forced_rx_active = True
    be.forced_burst_active = False
    eng._run_tick()
    assert eng.frames_tx == 1, "Wide CONNECTED DATA (FQ) must transmit despite passive passband BUSY"
    assert eng._busy_tx_wait_since == 0.0, "passive BUSY must not arm busy_tx_wait_since while CONNECTED"
    assert eng._queued_tx_items(lbt_held=True, conn_held=False) == [], "CONNECTED DATA must not report as held by passive BUSY"
    assert not eng.busy_hold_status()["tx_waiting_busy"]

    # Burst-held Wide CONNECTED DATA DOES surface in busy_hold_status() (#141 review Medium #3).
    with eng._lock:
        eng._in_flight = None
    eng.send_stream_data(5, b"more\r")
    be.forced_rx_active = False
    be.forced_burst_active = True
    be.forced_burst_span = (600.0, True)
    eng._run_tick()
    assert eng.frames_tx == 1, "overlapping 600 Hz burst must hold Wide CONNECTED DATA"
    bhs = eng.busy_hold_status()
    assert bhs["tx_waiting_busy"] and "DATA" in (bhs["tx_waiting_desc"] or ""), bhs
    be.forced_burst_active = False
    be.forced_burst_span = None
    eng._run_tick()
    assert eng.frames_tx == 2

    # 2. Outbound Wide CONNECT (not yet Connected) still obeys passive passband BUSY.
    eng2 = OpenHFLinkEngine("HB9AUR", hub.register("HB9AUR"), ack_timeout_sec=6.0, max_link_timeouts=3, cw_id_enabled=False)
    eng2.backend.forced_rx_active = True
    eng2.backend.forced_burst_active = False
    eng2.connect("HB9AK")
    eng2._run_tick()
    assert eng2.frames_tx == 0, "Outbound Wide CONNECT must still obey passive passband BUSY"
    assert eng2._busy_tx_wait_since > 0.0
    print("[PASS] Issue #140: Wide CONNECTED FQ transmits under passive BUSY while CONNECT still obeys BUSY")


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
    test_narrow_responder_reemits_conn_ack_and_delivers_first_wide_frames_issue_136()
    test_resume_preserves_pending_transfers_and_open_options_issue_136()
    test_short_sack_nack_rechunks_wide_in_flight_to_narrow_rv0_issue_136()
    test_cli_file_tx_trackers_unequal_sizes_and_skipped_epoch_issue_136()
    test_scanning_gateway_connect_cadence_and_hdr_only_pending_hold_issue_111()
    test_wide_connected_data_bypasses_passive_busy_while_connect_obeys_issue_140()
    print("[PASS] All M2 review hardening tests passed!")
