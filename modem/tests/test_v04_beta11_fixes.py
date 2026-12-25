"""Regression tests for v0.4.0-beta.11 on-air interop and turnaround fixes."""

from __future__ import annotations

from pathlib import Path
import sys
import time

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "sim", _ROOT / "bench", _ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.callsign import CallsignAddress
from open_hf_l2.frames import FrameType, L2Frame, SubFrame, pack_l2_frame
from open_hf_l2.link_engine import OpenHFLinkEngine
from open_hf_l2.phy_bridge import HARQPhyModem
from open_hf_l2.rig_io import BaseRigBackend, RxBurstPacket, SimHFChannelHub, SimRigBackend


def test_ssid_peer_receives_harq_nack_on_crc_fail() -> None:
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("NT7S-2", SimRigBackend(hub, "NT7S-2"), cw_id_enabled=False)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-1")
        eng.session_id = 0x1234
        eng.session_carrier_hz = 1500.0

    tx_phy = HARQPhyModem()
    frame = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("NT7S-1"),
        dst=CallsignAddress.parse("NT7S-2"),
        seq=47482,
        session_id=0x1234,
        payload=bytes([0x5A]) * 600,
    )
    tx_bb = tx_phy.encode_harq_burst(pack_l2_frame(frame), "G5", "NT7S-1", 47482, rv=0).baseband_iq.copy()
    tx_bb[(len(tx_bb) * 6) // 10 :] = 0.0
    eng._handle_rx_packet(RxBurstPacket(samples=tx_bb, fs_hz=48000, timestamp=time.monotonic(), is_baseband=True, carrier_hz=1500.0))

    with eng._lock:
        assert len(eng._pending_control_tx) == 1, f"expected NACK SACK for SSID peer, got {eng._pending_control_tx}"
        sack = eng._pending_control_tx[0].frame
        assert sack.ftype == FrameType.SACK
        assert sack.dst.format() == "NT7S-1"
        assert sack.meta["ack_seq"] == 47482
        assert sack.meta["ok"] is False
        assert sack.meta["next_rv"] == 1
    print("[PASS] SSID peer receives HARQ NACK SACK on payload CRC fail")


def test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear() -> None:
    tx_times: list[float] = []
    busy_cleared_before_tx: list[bool] = []
    eng_holder: list[OpenHFLinkEngine] = []

    class _GuardedRig(BaseRigBackend):
        def transmit(self, baseband_iq, usb_audio) -> None:
            tx_times.append(time.monotonic())
            if eng_holder:
                busy_cleared_before_tx.append(eng_holder[0]._busy_hold_started == 0.0)

        def receive(self, timeout_sec: float = 0.05):
            return None

        def rx_turnaround_guard_sec(self) -> float:
            return 0.12

        def post_sack_yield_sec(self) -> float:
            return 0.50

    eng = OpenHFLinkEngine("NT7S-1", _GuardedRig(), cw_id_enabled=False)
    eng_holder.append(eng)
    with eng._lock:
        eng.state = "CONNECTED"
        eng.peer_addr = CallsignAddress.parse("NT7S-2")
        eng.session_id = 0x4242
        eng.session_carrier_hz = 1500.0
    eng.send_stream_data(1, b"hello mid-file", fin=False, urgent=True, compressible=False)

    tx_phy = HARQPhyModem()
    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=CallsignAddress.parse("NT7S-2"),
        dst=CallsignAddress.parse("NT7S-1"),
        seq=100,
        session_id=0x4242,
        subframes=[
            SubFrame(stream_id=2, flags=0, stream_offset=i * 6, payload=f"chunk{i + 1}".encode())
            for i in range(4)
        ],
    )
    bb = tx_phy.encode_harq_burst(pack_l2_frame(burst), "G3", "NT7S-2", 100, rv=0).baseband_iq
    t0 = time.monotonic()
    eng._handle_rx_packet(RxBurstPacket(samples=bb, fs_hz=48000, timestamp=t0, is_baseband=True, carrier_hz=1500.0))

    eng._run_tick()
    assert len(tx_times) == 1
    assert (tx_times[0] - t0) >= 0.11, f"SACK fired too early: {tx_times[0] - t0:.3f}s"
    assert eng._sack_yield_until > time.monotonic(), "non-FIN DATA_BURST SACK must arm post-SACK yield"

    eng._run_tick()
    assert len(tx_times) == 1, "outbound DATA collided during post-SACK yield window"

    with eng._lock:
        eng._sack_yield_until = time.monotonic() - 0.01
        eng._busy_hold_started = time.monotonic() - 0.2
        eng._busy_hold_items = ["DATA (link with NT7S-2)"]
    eng._run_tick()
    assert len(tx_times) == 2, "outbound DATA should transmit once yield expires"
    assert busy_cleared_before_tx[-1] is True, "_busy_hold_started must clear before DATA transmit()"
    print("[PASS] RX turnaround guard, post-SACK yield, and DATA busy-hold clear")


if __name__ == "__main__":
    test_ssid_peer_receives_harq_nack_on_crc_fail()
    test_rx_turnaround_guard_post_sack_yield_and_data_busy_hold_clear()
    print("[PASS] All v0.4.0-beta.11 regression tests passed!")
