#!/usr/bin/env python3
"""Regression tests for 20m skywave ACM, asymmetric SACK, non-FIN DATA yield, and retry separation."""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "modem"))
sys.path.insert(0, str(ROOT / "bench"))

from open_hf_bench.framing import BurstHeader  # noqa: E402
from open_hf_l2.acm import ACMController  # noqa: E402
from open_hf_l2.callsign import CallsignAddress  # noqa: E402
from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem, HARQRxResult  # noqa: E402
from open_hf_l2.rig_io import RxBurstPacket, SimHFChannelHub  # noqa: E402


def _make_narrow_rx(snr: float, evm: float, tau: float = 0.0) -> HARQRxResult:
    hdr = BurstHeader(
        gear_id="G0",
        narrow_mode=True,
        n_payload_blocks=3,
        payload_len=48,
        callsign="NT7S-2",
        seq_num=1,
        rv=0,
    )
    return HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=hdr,
        payload=b"",
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
        est_snr_db=snr,
        evm_db=evm,
        delay_spread_ms=tau,
        doppler_coherence=0.94,
    )


def test_wide_acm_n1_bridge_and_no_narrow_fallback() -> None:
    acm = ACMController(initial_gear="G0", min_gear="G0", max_gear="G7", allow_narrow_fallback=True, narrow_only=False)
    assert acm.index_map["N1"] == 1
    assert acm.index_map["G1"] == 2
    assert acm.recommend_gear_for_snr(-0.8) == "N1"
    acm.update_from_feedback(rx_snr_db=-0.8, peer_recommended_gear="N1", acked=True, rv_used=0)
    assert acm.update_from_feedback(rx_snr_db=-0.8, peer_recommended_gear="N1", acked=True, rv_used=0) == "N1"

    wide_only = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", allow_narrow_fallback=False, narrow_only=False)
    assert wide_only.ladder[wide_only.min_idx].gear_id == "G1"
    print("[PASS] Wide ACM bridges G0 -> N1 -> G1 and excludes N1 when narrow fallback disabled")


def test_asymmetric_sack_n1_reply_data_yield_and_retry_separation() -> None:
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("K5PO", hub.register("K5PO"), ack_timeout_sec=6.0)

    # 1. N1 bridge on narrow bursts in [6..10) dB and tau >= 2.25 ms
    assert eng._reply_and_rec_gear(_make_narrow_rx(4.5, 0.5), False, "G1") == ("G0", "G0")
    assert eng._reply_and_rec_gear(_make_narrow_rx(7.5, -3.5), False, "G1") == ("N1", "N1")
    assert eng._reply_and_rec_gear(_make_narrow_rx(12.0, -9.0, 2.5), False, "G1") == ("N1", "N1")
    _, rec_w = eng._reply_and_rec_gear(_make_narrow_rx(11.0, -7.0, 0.2), False, "G1")
    assert rec_w not in ("G0", "N1", "N2", "N3")

    # 2. Asymmetric SACK upgrade + duplicate fallback
    eng.state = "CONNECTED"
    eng.peer_addr = CallsignAddress.parse("NT7S-2")
    eng.session_id = 42
    eng.acm.current_idx = eng.acm.index_map["G2"]
    eng.acm.snr_ewma_db = 8.0
    weak_rx = _make_narrow_rx(4.5, 0.5)
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=False)
    item = eng._pending_control_tx.pop()
    assert item.gear_id == "G1", f"expected G1 asymmetric SACK, got {item.gear_id}"
    assert item.frame.meta["rec_gear"] == "G0"

    # 2b. Severe multipath (delay_spread_ms >= 2.25 ms) must NOT upgrade narrow SACK to wide G1
    longpath_rx = _make_narrow_rx(16.0, -9.0, 2.5)
    eng._send_sack(eng.peer_addr, 11, True, 0, longpath_rx, session_id=42, force_robust=False)
    lp_item = eng._pending_control_tx.pop()
    assert lp_item.gear_id == "N1", f"expected N1 SACK on >=2.25ms multipath, got {lp_item.gear_id}"

    # Re-establish G1 last_sent_sack, then test duplicate fallback
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=False)
    _ = eng._pending_control_tx.pop()
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=True)
    fb = eng._pending_control_tx.pop()
    assert fb.gear_id == "G0", f"expected G0 fallback on force_robust, got {fb.gear_id}"

    # 3. Non-FIN bulk DATA arms post-SACK yield; urgent chat does not
    phy = HARQPhyModem()
    bulk = L2Frame(
        ftype=FrameType.DATA,
        src=eng.peer_addr,
        dst=eng.local_addr,
        seq=50,
        session_id=42,
        stream_id=2,
        flags=make_flags(fin=False, urgent=False),
        payload=b"bulk_chunk",
    )
    bb_bulk = phy.encode_harq_burst(pack_l2_frame(bulk), "G0", "NT7S-2", 50, 0).baseband_iq
    eng._handle_rx_packet(
        RxBurstPacket(samples=bb_bulk, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow")
    )
    bulk_sack = eng._pending_control_tx.pop()
    assert bulk_sack.expect_peer_followup is True

    chat = L2Frame(
        ftype=FrameType.DATA,
        src=eng.peer_addr,
        dst=eng.local_addr,
        seq=51,
        session_id=42,
        stream_id=1,
        flags=make_flags(fin=False, urgent=True),
        payload=b"hi",
    )
    bb_chat = phy.encode_harq_burst(pack_l2_frame(chat), "G0", "NT7S-2", 51, 0).baseband_iq
    eng._handle_rx_packet(
        RxBurstPacket(samples=bb_chat, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow")
    )
    chat_sack = eng._pending_control_tx.pop()
    assert chat_sack.expect_peer_followup is False

    # 4. Caller vs responder retry timeout separation
    eng.connect_originator = "local"
    caller_max = max(eng._compute_retry_timeout_locked(True, False) for _ in range(16))
    assert abs(caller_max - eng.ack_timeout_sec) < 1e-9
    eng.connect_originator = "remote"
    resp_min = min(eng._compute_retry_timeout_locked(True, False) for _ in range(16))
    assert resp_min - caller_max >= 1.0, f"resp_min={resp_min:.2f} caller_max={caller_max:.2f}"
    print("[PASS] Asymmetric SACK, N1 bridge, non-FIN DATA yield, and retry separation")


if __name__ == "__main__":
    test_wide_acm_n1_bridge_and_no_narrow_fallback()
    test_asymmetric_sack_n1_reply_data_yield_and_retry_separation()
    print("[PASS] All skywave ACM & collision fixes passed!")
