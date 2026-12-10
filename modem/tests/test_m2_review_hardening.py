"""Regression tests for M2 review hardening items (shared Rust/Python parity).

Covers:
  1. Bounded decompression in cbor_codec.py (rejects zstd & zlib bombs).
  2. Flag-based stale-DISCONNECT interrogation reply in link_engine.py (survives >10 s BUSY hold).
  3. AutoFileReceiver append-only `.part`, hdr.size cap, collision suffix, and `.corrupt` bad hash.
  4. Heard list cap, per-stream rx_ooo byte cap, and logging of unparseable SACK rec_gear.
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
from open_hf_l2.file_transfer import AutoFileReceiver, pack_file_stream_payload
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


if __name__ == "__main__":
    test_decompress_rejects_zstd_and_zlib_bombs()
    test_unattended_stale_disconnect_survives_busy_hold_over_10s()
    test_auto_file_receiver_caps_size_avoids_overwrite_and_marks_corrupt()
    test_heard_and_rx_ooo_caps_and_bad_sack_rec_gear_logged()
    print("[PASS] All M2 review hardening tests passed!")
