"""Wave 2 verification tests: HARQ RV0 recovery (#1), session stream reset (#2), session hardening (#3),
deep-fade re-chunking/G0 probing (#4), and --narrow-slots connected-mode RX (#6)."""

from __future__ import annotations

import os
import queue
import sys
import tempfile
import threading
import time
from pathlib import Path
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "modem", _REPO_ROOT / "bench", _REPO_ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_bench.audio_io import AUDIO_FS_HZ
from open_hf_l2.frames import FrameType, L2Frame, pack_l2_frame
from open_hf_l2.callsign import CallsignAddress
from open_hf_l2 import link_engine
from open_hf_l2.file_transfer import AutoFileReceiver
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.phy_bridge import HARQPhyModem
from open_hf_l2.rig_io import (
    BaseRigBackend,
    DEFAULT_NARROW_SLOTS_HZ,
    HFChannelConditions,
    MultiSlotBurstDetector,
    RxBurstPacket,
    SimHFChannelHub,
)


def _wait_until(pred, timeout_sec: float = 10.0) -> bool:
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(0.05)
    return False


def test_issue1_harq_rv0_recovery_lost_burst_and_lost_sack() -> None:
    """Issue #1: Lost first DATA burst OR lost SACK must recover in 2 TXs (1 retry) via self-decodable RV3/RV0, never looping RV1."""
    # Case 1: Lost first DATA burst (exact repro from Issue #1!)
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=101)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=0.8)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=0.8)
    rx_b = bytearray()
    b.on_stream_data = lambda sid, off, data, fin: rx_b.extend(data)
    a.start()
    b.start()
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        tx_before = a.frames_tx
        gear_before = a.acm.current_gear.gear_id
        hub.conditions.drop_next_n = 1  # Drop ONLY the first DATA RV0 burst!
        msg = b"hello" * 10
        a.send_stream_data(1, msg)
        assert _wait_until(lambda: bytes(rx_b) == msg and a.is_tx_idle(), 8.0), f"Lost-RV0 delivery failed: got {bytes(rx_b)!r}"
        data_txs = a.frames_tx - tx_before
        assert data_txs == 2, f"Expected 2 TXs (1 lost RV0 + 1 self-decodable retry), took {data_txs}!"
        assert a.acm.current_gear.gear_id == gear_before, "Lost single burst should not falsely drop ACM gear!"

        # Case 2: Lost SACK after RV0 decoded cleanly -> recovers in 2 TXs with zero duplicate delivery!
        rx_b.clear()
        tx_before2 = a.frames_tx
        sack_dropped = {"done": False}

        def _drop_first_sack(sender: str, cond: HFChannelConditions, _idx: int) -> None:
            if sender == "W2BBB" and not sack_dropped["done"]:
                sack_dropped["done"] = True
                cond.drop_next_n = 1

        # Drop W2BBB's next burst right when W1AAA sends DATA
        orig_bcast = hub.broadcast

        def _drop_sack_bcast(sender_call: str, tx_bb: np.ndarray) -> None:
            if sender_call == "W2BBB" and not sack_dropped["done"]:
                sack_dropped["done"] = True
                return
            orig_bcast(sender_call, tx_bb)

        hub.broadcast = _drop_sack_bcast  # type: ignore[method-assign]
        msg2 = b"lost-sack-recovery-payload!"
        a.send_stream_data(1, msg2)
        assert _wait_until(lambda: bytes(rx_b) == msg2 and a.is_tx_idle(), 8.0), f"Lost-SACK delivery failed: got {bytes(rx_b)!r}"
        data_txs2 = a.frames_tx - tx_before2
        assert data_txs2 == 2, f"Expected 2 TXs on lost SACK (1 RV0 + 1 retry), took {data_txs2}!"
        assert bytes(rx_b) == msg2, "Duplicate payload was delivered on lost-SACK retry!"
    finally:
        a.stop()
        b.stop()

    # Case 3: Direct unit check that SACK(ok=False, next_rv=0) is honored (NOT clamped to 1!)
    hub3 = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=103)
    eng = OpenHFLinkEngine("W1AAA", hub3.register("W1AAA"))
    eng.state = "CONNECTED"
    eng.peer_addr = CallsignAddress.parse("W2BBB")
    frm = L2Frame(
        ftype=FrameType.DATA,
        src=eng.local_addr,
        dst=eng.peer_addr,
        seq=42,
        stream_id=1,
        stream_offset=0,
        payload=b"test",
    )
    eng._set_in_flight(frm, gear_id="G4", raw_payload_len=4, raw_data=b"test")
    eng._in_flight.rv = 1  # type: ignore[union-attr]
    # Simulate receiving SACK(ok=False, next_rv=0) from peer W2BBB
    sack = L2Frame(
        ftype=FrameType.SACK,
        src=eng.peer_addr,
        dst=eng.local_addr,
        seq=99,
        meta={"ack_seq": 42, "ok": False, "next_rv": 0, "snr": 20.0, "evm": -20.0, "rec_gear": "G4"},
    )
    tx_s = eng.phy.encode_harq_burst(pack_l2_frame(sack), gear_id="G2", callsign="W2BBB", seq_num=99, rv=0)
    eng._handle_rx_packet(RxBurstPacket(samples=tx_s.baseband_iq, is_baseband=True, fs_hz=tx_s.fs_bb, timestamp=time.monotonic()))
    assert eng._in_flight is not None and eng._in_flight.rv == 0 and eng._in_flight.nack_ready is True, (
        f"SACK next_rv=0 was not honored (got rv={eng._in_flight.rv if eng._in_flight else None})!"
    )
    print("[PASS] Issue #1: Lost RV0, lost SACK (2 TXs, zero dupes) & SACK next_rv=0 honored")


def test_issue2_stream_offsets_reset_between_sessions() -> None:
    """Issue #2: Exact repro — B chats with A, disconnects, then chats with C in BOTH directions with zero dropped/stuck data."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=202)
    rx_log: dict[str, list[bytes]] = {"W1AAA": [], "W2BBB": [], "W3CCC": []}

    def _station(call: str) -> OpenHFLinkEngine:
        e = OpenHFLinkEngine(call, hub.register(call), ack_timeout_sec=1.0)
        e.on_stream_data = lambda sid, off, data, fin, c=call: rx_log[c].append(data)
        e.start()
        return e

    a, b = _station("W1AAA"), _station("W2BBB")
    c: OpenHFLinkEngine | None = None
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        a.send_stream_data(1, b"hello from A")
        b.send_stream_data(1, b"reply from B to A")
        assert _wait_until(lambda: rx_log["W2BBB"] == [b"hello from A"] and rx_log["W1AAA"] == [b"reply from B to A"], 8.0)
        a.disconnect()
        assert _wait_until(lambda: a.state == "IDLE" and b.state == "IDLE", 8.0)
        a.stop()

        # Now C connects to B and exchanges chat on Stream 1 (no FIN!) in BOTH directions!
        c = _station("W3CCC")
        c.connect("W2BBB")
        assert _wait_until(lambda: c.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        c.send_stream_data(1, b"from C")
        b.send_stream_data(1, b"from B to C")
        assert _wait_until(
            lambda: b"from C" in rx_log["W2BBB"] and b"from B to C" in rx_log["W3CCC"],
            8.0,
        ), f"Session stream offsets leaked! rx_log={rx_log}"

        # Also verify AutoFileReceiver tracks partial_peer so Station A's partial file is never resumed with Station C
        import tempfile
        from open_hf_l2.file_transfer import AutoFileReceiver, pack_file_stream_payload

        with tempfile.TemporaryDirectory() as td:
            td_p = Path(td)
            p_a = td_p / "note.txt"
            p_a.write_bytes(b"A" * 512)
            p_c = td_p / "c.txt"
            p_c.write_bytes(b"C" * 64)
            frx = AutoFileReceiver(td_p / "inbox")
            stream_a, _ = pack_file_stream_payload(p_a)
            frx.feed_chunk(0, stream_a[:100], False, peer="W1AAA")
            assert frx.partial_peer == "W1AAA" and frx.partial_bytes == 100
            # New session with W3CCC starts at offset 0 -> resets cleanly and updates peer to W3CCC
            stream_c, _ = pack_file_stream_payload(p_c)
            done = frx.feed_chunk(0, stream_c, True, peer="W3CCC")
            assert done is not None and done["name"] == "c.txt" and done["sha_ok"] is True
            assert frx.partial_peer is None and frx.partial_bytes == 0
    finally:
        a.stop()
        b.stop()
        if c is not None:
            c.stop()
    print("[PASS] Issue #2: Stream offsets & AutoFileReceiver peer state reset cleanly between sessions")


def test_issue3_third_station_cannot_hijack_or_disconnect() -> None:
    """Issue #3: Exact repro — C calling or sending DISCONNECT/DATA to busy B cannot hijack or tear down A<->B."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=303)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=1.0)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=1.0)
    c = OpenHFLinkEngine("W3CCC", hub.register("W3CCC"), ack_timeout_sec=1.0)
    rx_b: list[bytes] = []
    b.on_stream_data = lambda sid, off, data, fin: rx_b.append(data)
    for e in (a, b, c):
        e.start()
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)

        # C attempts to hijack B with CONNECT
        c.connect("W2BBB")
        time.sleep(1.5)
        assert b.state == "CONNECTED" and b.peer_addr is not None and b.peer_addr.format() == "W1AAA", (
            f"C hijacked B! b.state={b.state}, b.peer={b.peer_addr}"
        )
        assert c.state != "CONNECTED", "C should not have connected to busy B!"
        c.abort()

        # C spoofs a DISCONNECT addressed to B -> B MUST ignore it!
        spoof_disc = L2Frame(
            ftype=FrameType.DISCONNECT,
            src=CallsignAddress.parse("W3CCC"),
            dst=CallsignAddress.parse("W2BBB"),
            seq=55,
            meta={"id": "DE W3CCC SK"},
        )
        tx_d = c.phy.encode_harq_burst(pack_l2_frame(spoof_disc), gear_id="G1", callsign="W3CCC", seq_num=55)
        c.backend.transmit(tx_d.baseband_iq, tx_d.usb_audio)
        time.sleep(0.5)
        assert b.state == "CONNECTED" and b.peer_addr.format() == "W1AAA", "Third-party DISCONNECT tore down A<->B!"

        # C injects a spoofed DATA frame addressed to B -> B MUST ignore it!
        spoof_data = L2Frame(
            ftype=FrameType.DATA,
            src=CallsignAddress.parse("W3CCC"),
            dst=CallsignAddress.parse("W2BBB"),
            seq=56,
            stream_id=1,
            stream_offset=0,
            payload=b"rogue data",
        )
        tx_x = c.phy.encode_harq_burst(pack_l2_frame(spoof_data), gear_id="G1", callsign="W3CCC", seq_num=56)
        c.backend.transmit(tx_x.baseband_iq, tx_x.usb_audio)
        time.sleep(0.5)
        assert b"rogue data" not in rx_b, "Third-party DATA was accepted into active session!"

        # Legitimate A->B traffic still flows cleanly!
        a.send_stream_data(1, b"still connected A to B")
        assert _wait_until(lambda: b"still connected A to B" in rx_b, 8.0), "Legitimate A->B data failed after C interference!"
    finally:
        for e in (a, b, c):
            e.stop()
    print("[PASS] Issue #3: Third-station CONNECT, DISCONNECT, and DATA rejected while A<->B stays intact")


def test_issue4_deep_fade_rechunks_and_reaches_g0() -> None:
    """Issue #4: Sudden fade from G7 to -5 dB re-chunks large G7 data to fit G1/G0 (n_blocks <= 255) and stays CONNECTED at G0."""
    # 1. Explicit guard on n_blocks > 255 in encode_harq_burst (clear ValueError instead of struct.error)
    phy = HARQPhyModem()
    for g in ("G1", "G0"):
        try:
            phy.encode_harq_burst(os.urandom(1102), g, "W1AAA", 1)
            raise AssertionError(f"Expected ValueError for 1102 B in {g}")
        except ValueError as exc:
            assert "255" in str(exc)

    # 2. Live sudden deep fade: start connected at G7 (+26 dB), drop suddenly to -5 dB mid-transfer!
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=26.0), seed=404)
    a = OpenHFLinkEngine(
        "W1AAA",
        hub.register("W1AAA"),
        initial_gear="G7",
        ack_timeout_sec=0.4,
        max_harq_attempts=2,
        max_link_timeouts=3,
    )
    b = OpenHFLinkEngine(
        "W2BBB",
        hub.register("W2BBB"),
        initial_gear="G7",
        ack_timeout_sec=0.4,
        max_harq_attempts=2,
        max_link_timeouts=3,
    )
    rx_b = bytearray()
    b.on_stream_data = lambda sid, off, data, fin: rx_b.extend(data)
    a.start()
    b.start()
    try:
        a.connect("W2BBB", initial_gear="G7")
        assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 8.0)
        # Ensure ACM is at G7
        a.acm.current_idx = a.acm.index_map["G7"]
        assert a.acm.current_gear.gear_id == "G7"

        # Sudden deep fade from +26 dB -> -5 dB BEFORE sending a full 1,150-byte G7 chunk!
        hub.conditions.snr_db = -5.0
        payload = bytes((i % 251) for i in range(1150))
        a.send_stream_data(2, payload, compressible=False)

        # Wait until at least one re-chunked narrow survival block (N1 or G0) is decoded and delivered at -5 dB
        assert _wait_until(lambda: len(rx_b) >= 48 and a.state == "CONNECTED", 20.0), (
            f"Link failed to survive sudden G7->-5dB fade! a.state={a.state}, gear={a.acm.current_gear.gear_id}, rx_len={len(rx_b)}"
        )
        assert a.acm.current_gear.gear_id in ("G0", "N1"), (
            f"Expected fallback to narrow survival gear (N1/G0) at -5 dB, got {a.acm.current_gear.gear_id}"
        )
        assert bytes(rx_b) == payload[: len(rx_b)], "Re-chunked bytes after G7->narrow fade were corrupted!"
    finally:
        a.stop()
        b.stop()
    print(f"[PASS] Issue #4: Sudden G7->-5dB fade re-chunked cleanly to {a.acm.current_gear.gear_id} and survived ({len(rx_b)} B bit-exact at -5 dB)")


class _MultiSlotAudioBackend(BaseRigBackend):
    """In-memory 48 kHz audio backend wired to the real MultiSlotBurstDetector for Issue #6."""

    def __init__(self, callsign: str, narrow_slots_hz: tuple[float, ...] | None = None, enable_wide: bool = True) -> None:
        self.callsign = callsign
        self.peer: _MultiSlotAudioBackend | None = None
        self._detector = MultiSlotBurstDetector(
            fs_audio=AUDIO_FS_HZ,
            narrow_slots_hz=narrow_slots_hz,
            enable_wide=enable_wide,
            scan_interval_sec=0.15,
        )
        self._rx_q: queue.Queue[RxBurstPacket] = queue.Queue()
        self._rng = np.random.default_rng(6000 + abs(hash(callsign)) % 1000)
        self._lock = threading.Lock()
        self._feed(self._rng.normal(0.0, 0.004, size=int(0.5 * AUDIO_FS_HZ)))

    def _feed(self, samples: np.ndarray) -> None:
        step = int(0.05 * AUDIO_FS_HZ)
        with self._lock:
            for i in range(0, len(samples), step):
                for p in self._detector.push(samples[i : i + step]):
                    self._rx_q.put(p)

    def is_burst_active(self) -> bool:
        return bool(self._detector._active)

    def is_rx_active(self) -> bool:
        return bool(self._detector._active)

    def notify_peer_frame_decoded(self) -> None:
        with self._lock:
            self._detector.clear_busy_hang()

    def get_narrow_slots_hz(self) -> list[float]:
        return list(self._detector.narrow_slots_hz)

    def transmit(self, baseband_iq: np.ndarray, usb_audio: np.ndarray) -> None:
        with self._lock:
            self._detector.reset()
        if self.peer is not None:
            pad = np.zeros(int(0.45 * AUDIO_FS_HZ), dtype=np.float64)
            sig = np.concatenate([pad, usb_audio * 0.4, pad])
            sig = sig + self._rng.normal(0.0, 0.004, size=len(sig))
            self.peer._feed(sig)

    def receive(self, timeout_sec: float = 0.25) -> RxBurstPacket | None:
        try:
            return self._rx_q.get(timeout=timeout_sec)
        except queue.Empty:
            return None


def test_issue6_narrow_slots_hears_1500hz_and_slot_connects() -> None:
    """Issue #6: A station with --narrow-only --narrow-slots default hears narrow CONNECTs at BOTH 1500 Hz and 1700 Hz."""
    # 1. Direct detector check: clean N1 burst at 1500 Hz on MultiSlotBurstDetector(default slots) decodes cleanly with 0 false fails!
    phy = HARQPhyModem()
    det = MultiSlotBurstDetector(fs_audio=AUDIO_FS_HZ, narrow_slots_hz=DEFAULT_NARROW_SLOTS_HZ, enable_wide=True, scan_interval_sec=0.15)
    tx_1500 = phy.encode_harq_burst(b"N1 connect at 1500 Hz", gear_id="N1", callsign="W1AAA", seq_num=1, carrier_hz=1500.0)
    pad = np.zeros(int(0.45 * AUDIO_FS_HZ), dtype=np.float64)
    audio_1500 = np.concatenate([pad, tx_1500.usb_audio, pad])
    pkts = []
    step = int(0.05 * AUDIO_FS_HZ)
    for i in range(0, len(audio_1500), step):
        pkts.extend(det.push(audio_1500[i : i + step]))
    assert len(pkts) == 1 and round(pkts[0].carrier_hz) == 1500, f"Expected 1 clean 1500 Hz packet, got {[(p.carrier_hz, p.header_precheck_ok) for p in pkts]}"
    rx = phy.decode_harq_usb_audio(pkts[0].samples, carrier_hz=pkts[0].carrier_hz, mode=pkts[0].mode_hint)
    assert rx.header_ok and rx.payload_ok and rx.payload == b"N1 connect at 1500 Hz"

    # 1b. Wide-mode station with --narrow-slots default also decodes G0 fade-fallback burst at 1500 Hz!
    det.reset()
    tx_g0 = phy.encode_harq_burst(b"G0 fallback 1500", gear_id="G0", callsign="W1AAA", seq_num=2, carrier_hz=1500.0)
    audio_g0 = np.concatenate([pad, tx_g0.usb_audio, pad])
    pkts_g0 = []
    for i in range(0, len(audio_g0), step):
        pkts_g0.extend(det.push(audio_g0[i : i + step]))
    assert len(pkts_g0) == 1 and round(pkts_g0[0].carrier_hz) == 1500, f"Expected 1 clean G0 1500 Hz packet, got {[(p.carrier_hz, p.header_precheck_ok) for p in pkts_g0]}"
    rx_g0 = phy.decode_harq_usb_audio(pkts_g0[0].samples, carrier_hz=pkts_g0[0].carrier_hz, mode=pkts_g0[0].mode_hint)
    assert rx_g0.header_ok and rx_g0.payload_ok and rx_g0.payload == b"G0 fallback 1500"

    # 2. Full two-station connected session: caller connects at 1500 Hz to a --narrow-only --narrow-slots default station!
    ra = _MultiSlotAudioBackend("W1AAA", narrow_slots_hz=None, enable_wide=False)
    rb = _MultiSlotAudioBackend("W2BBB", narrow_slots_hz=DEFAULT_NARROW_SLOTS_HZ, enable_wide=False)
    ra.peer, rb.peer = rb, ra
    ea = OpenHFLinkEngine("W1AAA", ra, narrow_only=True, ack_timeout_sec=10.0)
    eb = OpenHFLinkEngine("W2BBB", rb, narrow_only=True, ack_timeout_sec=10.0)
    rx_b = bytearray()
    eb.on_stream_data = lambda sid, off, data, fin: rx_b.extend(data)
    ea.start()
    eb.start()
    try:
        ea.connect("W2BBB")  # default 1500 Hz narrow CONNECT
        assert _wait_until(lambda: ea.state == "CONNECTED" and eb.state == "CONNECTED", 20.0), (
            f"1500 Hz narrow CONNECT failed under --narrow-slots default! a={ea.state}, b={eb.state}"
        )
        assert round(eb.session_carrier_hz) == 1500
        ea.send_stream_data(1, b"narrow 1500Hz session ok")
        assert _wait_until(lambda: bytes(rx_b) == b"narrow 1500Hz session ok", 20.0)
        ea.disconnect()
        assert _wait_until(lambda: ea.state == "IDLE" and eb.state == "IDLE" and eb.is_tx_idle(), 15.0)

        # 3. Slot-bound narrow CONNECT at 1700 Hz -> session runs cleanly on 1700 Hz!
        rx_b.clear()
        ra2 = _MultiSlotAudioBackend("W1AAA", narrow_slots_hz=DEFAULT_NARROW_SLOTS_HZ, enable_wide=False)
        ra2.peer, rb.peer = rb, ra2
        ea.stop()
        ea = OpenHFLinkEngine("W1AAA", ra2, narrow_only=True, ack_timeout_sec=10.0)
        ea.start()
        ea.connect("W2BBB", carrier_hz=1700.0)
        assert _wait_until(lambda: ea.state == "CONNECTED" and eb.state == "CONNECTED", 20.0), (
            f"1700 Hz slot-bound narrow CONNECT failed! a={ea.state}, b={eb.state}"
        )
        assert round(eb.session_carrier_hz) == 1700, f"Expected session bound to 1700 Hz, got {eb.session_carrier_hz}"
        ea.send_stream_data(1, b"narrow 1700Hz slot session ok")
        assert _wait_until(lambda: bytes(rx_b) == b"narrow 1700Hz slot session ok", 20.0)
        ea.disconnect()
        assert _wait_until(lambda: ea.state == "IDLE" and eb.state == "IDLE" and eb.is_tx_idle(), 15.0)

        # 4. Wide-capable caller connects to off-center 1700 Hz slot -> auto-forces 500 Hz narrow for that session!
        rx_b.clear()
        ea.stop()
        ea = OpenHFLinkEngine("W1AAA", ra2, narrow_only=False, ack_timeout_sec=10.0)
        ea.start()
        ea.connect("W2BBB", carrier_hz=1700.0)
        assert ea.narrow_only is True and round(ea.session_carrier_hz) == 1700
        assert _wait_until(lambda: ea.state == "CONNECTED" and eb.state == "CONNECTED", 20.0)
        ea.disconnect()
        assert _wait_until(lambda: ea.state == "IDLE" and eb.state == "IDLE", 15.0)
        assert ea.narrow_only is False, "Temporary slot-forced narrow mode should restore to wide after disconnect!"
    finally:
        ea.stop()
        eb.stop()
    print("[PASS] Issue #6: --narrow-slots default decodes 1500 Hz N1/G0 and binds/restores slot-originated (1700 Hz) sessions")


def _pair(hub: SimHFChannelHub, **kw) -> tuple[OpenHFLinkEngine, OpenHFLinkEngine, list[tuple[int, bytes]]]:
    """Two started engines, W1AAA connected to W2BBB, plus the list of (stream_id, data) W2BBB receives."""
    kw = {"ack_timeout_sec": 0.5, **kw}
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), **kw)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), **kw)
    rx: list[tuple[int, bytes]] = []
    b.on_stream_data = lambda sid, off, data, fin: rx.append((sid, data))
    a.start()
    b.start()
    a.connect("W2BBB")
    assert _wait_until(lambda: a.state == "CONNECTED" and b.state == "CONNECTED", 10.0)
    assert _wait_until(lambda: a.is_tx_idle() and b.is_tx_idle(), 5.0)
    return a, b, rx


def _mute(hub: SimHFChannelHub, callsign: str) -> dict[str, bool]:
    """Lose everything `callsign` transmits until the returned dict's 'on' is set to False."""
    real, ctl = hub.broadcast, {"on": True}

    def _broadcast(sender, *args, **kwargs):
        return None if (ctl["on"] and sender == callsign) else real(sender, *args, **kwargs)

    hub.broadcast = _broadcast
    return ctl


def test_issue3_lost_disconnect_does_not_lock_station_out() -> None:
    """Issue #3: a session whose peer vanished yields to a new caller; a quiet but live session does not."""
    for peer_alive in (False, True):
        hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=303)
        a, b, rx = _pair(hub)
        c = OpenHFLinkEngine("W3CCC", hub.register("W3CCC"), ack_timeout_sec=0.5, max_link_timeouts=10)
        c.start()
        try:
            if not peer_alive:
                muted = _mute(hub, "W1AAA")  # A's DISCONNECT is lost
                a.disconnect()
                assert _wait_until(lambda: a.state == "IDLE", 5.0)
                muted["on"] = False
            b._last_peer_rx_mono -= link_engine.PEER_SILENT_PROBE_SEC  # pretend the peer has been quiet for a while
            c.connect("W2BBB")
            if peer_alive:
                assert _wait_until(lambda: time.monotonic() - b._last_peer_rx_mono < 5.0, 10.0), "Live peer never answered the probe"
                time.sleep(3.0)
                assert b.peer_addr is not None and b.peer_addr.callsign == "W1AAA", "Quiet but live session was dropped!"
                assert a.state == "CONNECTED" and c.state != "CONNECTED"
                assert rx == [], "Probe leaked to the application"
            else:
                assert _wait_until(lambda: c.state == "CONNECTED", 20.0), "Station stayed locked to a vanished peer"
        finally:
            a.stop()
            b.stop()
            c.stop()
    print("[PASS] Issue #3: vanished peer yields to a new caller, quiet live peer does not")


def test_issue4_rechunk_after_lost_sacks_loses_nothing() -> None:
    """Issue #4: if a big chunk arrived but its SACKs were lost, smaller retries must not leave a gap."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=404)
    a, b, rx = _pair(hub, max_harq_attempts=2)
    try:
        a.acm.current_idx = a.acm.index_map["G7"]
        payload = os.urandom(4000)
        muted = _mute(hub, "W2BBB")
        a.send_stream_data(2, payload, compressible=False, fin=True)
        assert _wait_until(lambda: a.acm.current_gear.gear_id != "G7", 15.0)
        muted["on"] = False
        assert _wait_until(lambda: a.is_tx_idle(), 40.0)
        assert b"".join(d for _, d in rx) == payload, f"Got {sum(len(d) for _, d in rx)} of {len(payload)} B"
    finally:
        a.stop()
        b.stop()
    print("[PASS] Issue #4: re-chunked retries deliver every byte exactly once")


def test_issue4_deep_fade_completes_both_ways() -> None:
    """Issue #4: at -5 dB the ACKs must get back too, so the transfer finishes instead of timing out."""
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=405)
    a, b, rx = _pair(hub, max_harq_attempts=2)
    try:
        hub.conditions.snr_db = -5.0
        payload = os.urandom(300)
        a.send_stream_data(2, payload, compressible=False)
        assert _wait_until(lambda: a.is_tx_idle() or a.state == "IDLE", 60.0)
        assert a.state == "CONNECTED", "Link dropped at -5 dB"
        assert b"".join(d for _, d in rx) == payload
    finally:
        a.stop()
        b.stop()
    print("[PASS] Issue #4: 300 B transfer completes at -5 dB with ACKs")


def test_issue2_restart_queue_and_stream_settings() -> None:
    """Issue #2: a restarted peer starts clean; queued data and stream settings survive a new session."""
    # Restart without DISCONNECT. With sequential numbering both CONNECTs would carry seq 1.
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=202)
    a, b, rx = _pair(hub)
    a.send_stream_data(1, b"before restart")
    assert _wait_until(lambda: a.is_tx_idle(), 10.0)
    a.stop()
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=0.5)
    a.start()
    try:
        a.connect("W2BBB")
        assert _wait_until(lambda: a.state == "CONNECTED", 10.0)
        a.send_stream_data(1, b"after restart")
        assert _wait_until(lambda: (1, b"after restart") in rx, 10.0), f"Restarted peer's data was dropped: {rx}"
    finally:
        a.stop()
        b.stop()

    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=203)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=0.5)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=0.5)
    got = bytearray()
    b.on_stream_data = lambda sid, off, data, fin: got.extend(data)
    b.open_stream(1, name="chat", urgent=True, compressible=False)
    a.start()
    b.start()
    try:
        a.send_stream_data(1, b"queued first")
        a.connect("W2BBB")
        assert _wait_until(lambda: bytes(got) == b"queued first", 10.0), "Data queued before connect() was lost"
        st = b._streams[1]
        assert (st.name, st.urgent, st.compressible) == ("chat", True, False), "Inbound CONNECT or DATA wiped stream settings"
    finally:
        a.stop()
        b.stop()
    print("[PASS] Issue #2: restarted peer, pre-connect queue and stream settings")


def test_partial_file_only_resumes_from_its_sender() -> None:
    """A partial file remembers its sender across a restart, and an unknown sender is never resumed."""
    with tempfile.TemporaryDirectory() as td:
        r = AutoFileReceiver(Path(td))
        r.feed_chunk(0, b"x" * 100, False, peer="W1AAA")
        r = AutoFileReceiver(Path(td))
        assert r.can_resume_from("W1AAA") and not r.can_resume_from("W3CCC") and not r.can_resume_from(None)
        r.part_peer_path.unlink()
        assert not AutoFileReceiver(Path(td)).can_resume_from("W1AAA")
    print("[PASS] Partial file resumes only from the station that sent it")


if __name__ == "__main__":
    test_issue1_harq_rv0_recovery_lost_burst_and_lost_sack()
    test_issue2_stream_offsets_reset_between_sessions()
    test_issue3_third_station_cannot_hijack_or_disconnect()
    test_issue4_deep_fade_rechunks_and_reaches_g0()
    test_issue6_narrow_slots_hears_1500hz_and_slot_connects()
    test_issue3_lost_disconnect_does_not_lock_station_out()
    test_issue4_rechunk_after_lost_sacks_loses_nothing()
    test_issue4_deep_fade_completes_both_ways()
    test_issue2_restart_queue_and_stream_settings()
    test_partial_file_only_resumes_from_its_sender()
    print("\nALL WAVE 2 L2 RELIABILITY TESTS PASSED!")
