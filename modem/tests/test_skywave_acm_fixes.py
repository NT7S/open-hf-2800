#!/usr/bin/env python3
"""Regression tests for 20m skywave ACM, asymmetric SACK, non-FIN DATA yield, and retry separation."""

from __future__ import annotations

import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "modem"))
sys.path.insert(0, str(ROOT / "bench"))

from open_hf_bench.framing import BurstHeader  # noqa: E402
from open_hf_l2.acm import (  # noqa: E402
    GEAR_INDEX,
    GEAR_LADDER,
    NARROW_GEAR_INDEX,
    NARROW_GEAR_INDEX_LEGACY,
    NARROW_GEAR_LADDER,
    NARROW_GEAR_LADDER_LEGACY,
    ACMController,
)
from open_hf_l2.callsign import CallsignAddress  # noqa: E402
from open_hf_l2.frames import FrameType, L2Frame, SubFrame, make_flags, pack_l2_frame  # noqa: E402
from open_hf_l2.link_engine import (  # noqa: E402
    CAP_FAST_TURN,
    NARROW_SNR_OFFSET_DB,
    SACK_UPGRADE_MAX_REPORT_AGE_SEC,
    OpenHFLinkEngine,
)
from open_hf_l2.phy_bridge import HARQPhyModem, HARQRxResult  # noqa: E402
from open_hf_l2.rig_io import HFChannelConditions, RxBurstPacket, SimHFChannelHub  # noqa: E402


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

    # Wide-ladder N1 thresholds are the legacy narrow ladder's moved to the 2500-Hz scale (matches Rust).
    w = GEAR_LADDER[GEAR_INDEX["N1"]]
    n = NARROW_GEAR_LADDER_LEGACY[NARROW_GEAR_INDEX_LEGACY["N1"]]
    assert abs(w.min_snr_db + NARROW_SNR_OFFSET_DB - n.min_snr_db) < 1e-9
    assert abs(w.upshift_snr_db + NARROW_SNR_OFFSET_DB - n.upshift_snr_db) < 1e-9

    wide_only = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", allow_narrow_fallback=False, narrow_only=False)
    assert wide_only.ladder[wide_only.min_idx].gear_id == "G1"
    print("[PASS] Wide ACM bridges G0 -> N1 -> G1 and excludes N1 when narrow fallback disabled")


def test_loss_cascade_skips_n1_bridge() -> None:
    """Lost bursts step down G2->G1->G0 as before N1 was inserted (matches Rust acm.rs test)."""
    for start, want in (
        ("G2", ["G1", "G0", "G0"]),
        ("G3", ["G1", "G0", "G0"]),
        ("G4", ["G2", "G1", "G0"]),
        ("N1", ["G0", "G0", "G0"]),
    ):
        acm = ACMController(initial_gear=start, min_gear="G0", max_gear="G7")
        got = [acm.update_from_feedback(rx_snr_db=None, acked=False) for _ in range(3)]
        assert got == want, (start, got)
    nar = ACMController(initial_gear="N3", min_gear="G0", max_gear="N3", narrow_only=True)
    assert nar.update_from_feedback(rx_snr_db=None, acked=False) == "N1"
    print("[PASS] Loss cascade skips the N1 bridge on the wide ladder")


def test_asymmetric_sack_n1_reply_data_yield_and_retry_separation() -> None:
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("K5PO", hub.register("K5PO"), ack_timeout_sec=6.0)

    # 1. N1 bridge on narrow bursts in [5..7.8) dB and tau >= 3.25 ms
    assert eng._reply_and_rec_gear(_make_narrow_rx(4.5, 0.5), False, "G1") == ("G0", "G0")
    assert eng._reply_and_rec_gear(_make_narrow_rx(7.5, -3.5), False, "G1") == ("N1", "N1")
    assert eng._reply_and_rec_gear(_make_narrow_rx(12.0, -9.0, 3.5), False, "G1") == ("N1", "N1")
    _, rec_w = eng._reply_and_rec_gear(_make_narrow_rx(11.0, -7.0, 0.2), False, "G1")
    assert rec_w not in ("G0", "N1", "N2", "N3")

    # 2. Asymmetric SACK upgrade + duplicate fallback
    eng.state = "CONNECTED"
    eng.peer_addr = CallsignAddress.parse("NT7S-2")
    eng.session_id = 42
    eng.acm.current_idx = eng.acm.index_map["G2"]
    eng.acm.snr_ewma_db = 8.0
    eng._outbound_report_mono = time.monotonic()
    weak_rx = _make_narrow_rx(4.5, 0.5)
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=False)
    item = eng._pending_control_tx.pop()
    assert item.gear_id == "G1", f"expected G1 asymmetric SACK, got {item.gear_id}"
    assert item.frame.meta["rec_gear"] == "G0"

    # 2b. Severe multipath (delay_spread_ms >= 3.25 ms) must NOT upgrade narrow SACK to wide G1
    longpath_rx = _make_narrow_rx(16.0, -9.0, 3.5)
    eng._send_sack(eng.peer_addr, 11, True, 0, longpath_rx, session_id=42, force_robust=False)
    lp_item = eng._pending_control_tx.pop()
    assert lp_item.gear_id == "N1", f"expected N1 SACK on >=3.25ms multipath, got {lp_item.gear_id}"

    # 2a. A peer that did not advertise the N1 bridge gets rec_gear G0 instead of N1; one that did gets N1.
    for feat, want in ((False, "G0"), (True, "N1")):
        eng.peer_wide_n1_bridge = feat
        eng._send_sack(eng.peer_addr, 20, True, 0, longpath_rx, session_id=42, force_robust=False)
        it = eng._pending_control_tx.pop()
        assert it.gear_id == "N1" and it.frame.meta["rec_gear"] == want, (feat, it.gear_id, it.frame.meta["rec_gear"])

    # Re-establish G1 last_sent_sack, then test duplicate fallback
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=False)
    _ = eng._pending_control_tx.pop()
    eng._send_sack(eng.peer_addr, 10, True, 0, weak_rx, session_id=42, force_robust=True)
    fb = eng._pending_control_tx.pop()
    assert fb.gear_id == "G0", f"expected G0 fallback on force_robust, got {fb.gear_id}"

    # 2c. The lost G1 SACK blocks upgrades until a newer outbound report; stale reports never upgrade.
    eng._send_sack(eng.peer_addr, 12, True, 0, weak_rx, session_id=42, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G0", "lost upgraded SACK must not be retried on stale data"
    eng._outbound_report_mono = eng._sack_upgrade_blocked_mono + 1.0
    eng._send_sack(eng.peer_addr, 13, True, 0, weak_rx, session_id=42, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G1", "newer outbound report re-enables G1 SACK"
    eng._outbound_report_mono = time.monotonic() - SACK_UPGRADE_MAX_REPORT_AGE_SEC - 1.0
    eng._send_sack(eng.peer_addr, 14, True, 0, weak_rx, session_id=42, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G0", "stale outbound SNR must not upgrade the SACK"

    # 2d. Peer feedback on one of our narrow (G0) SACKs is put on the wide ACM scale (-7.8 dB).
    eng._send_sack(eng.peer_addr, 15, True, 0, weak_rx, session_id=42, force_robust=False)
    g0_sack = eng._pending_control_tx.pop()
    assert g0_sack.gear_id == "G0"
    eng.acm.snr_ewma_db = None
    eng.acm.evm_ewma_db = None
    fb_frame = L2Frame(
        ftype=FrameType.SACK,
        src=eng.peer_addr,
        dst=eng.local_addr,
        seq=900,
        session_id=42,
        meta={"ack_seq": g0_sack.frame.seq, "ok": True, "next_rv": 0, "sub_count": 0, "snr": 10.0, "evm": -10.0},
    )
    bb_fb = HARQPhyModem().encode_harq_burst(pack_l2_frame(fb_frame), "G1", "NT7S-2", 900, 0).baseband_iq
    eng._handle_rx_packet(
        RxBurstPacket(samples=bb_fb, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="wide")
    )
    assert eng.acm.snr_ewma_db is not None and abs(eng.acm.snr_ewma_db - 2.2) < 0.05, eng.acm.snr_ewma_db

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


def test_connect_handshake_advertises_wide_n1_bridge() -> None:
    hub = SimHFChannelHub(HFChannelConditions(snr_db=25.0), seed=131)
    a = OpenHFLinkEngine("W1AAA", hub.register("W1AAA"), ack_timeout_sec=1.0)
    b = OpenHFLinkEngine("W2BBB", hub.register("W2BBB"), ack_timeout_sec=1.0)
    a.start()
    b.start()
    try:
        a.connect("W2BBB")
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and not (a.state == "CONNECTED" and b.state == "CONNECTED"):
            time.sleep(0.05)
        assert a.state == "CONNECTED" and b.state == "CONNECTED"
        assert a.peer_wide_n1_bridge and b.peer_wide_n1_bridge
    finally:
        a.stop()
        b.stop()
    print("[PASS] CONNECT / CONN_ACK advertise the wide-ladder N1 bridge")


def test_narrow_500hz_fast_acm_and_adaptive_sack_stepdown() -> None:
    """OHF500 Phase A: fast CONN_ACK jump, 1-ACK headroom upshift, and adaptive N2/N3 SACK + step-down."""
    # 0. Inbound-only handle_connect (rx_snr_db=None, including duplicate CONNECT) never upshifts responder
    acm_in = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
    assert acm_in.update_from_feedback(rx_snr_db=None, rx_evm_db=None, peer_recommended_gear="N3", acked=True, rv_used=0) == "N1"
    assert acm_in.update_from_feedback(rx_snr_db=None, rx_evm_db=None, peer_recommended_gear="N3", acked=True, rv_used=0) == "N1"

    # 1. Narrow ACM jumps directly on initial CONN_ACK when headroom >= +1.5 dB, +1 otherwise, and 1-ACK/jump2
    acm = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
    assert acm.update_from_feedback(rx_snr_db=18.0, rx_evm_db=-20.0, peer_recommended_gear="N3", acked=True, rv_used=0) == "N3"

    acm_mod = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
    assert acm_mod.update_from_feedback(rx_snr_db=16.0, rx_evm_db=-18.0, peer_recommended_gear="N3", acked=True, rv_used=0) == "N2"

    acm2 = ACMController(initial_gear="N1", min_gear="G0", max_gear="N3", narrow_only=True)
    acm2.snr_ewma_db = 14.0
    assert acm2.update_from_feedback(rx_snr_db=14.0, rx_evm_db=-16.0, peer_recommended_gear="N2", acked=True, rv_used=0) == "N2"

    acm_j2 = ACMController(initial_gear="G0", min_gear="G0", max_gear="N3", narrow_only=True)
    acm_j2.snr_ewma_db = 14.0
    assert acm_j2.update_from_feedback(rx_snr_db=14.0, rx_evm_db=-16.0, peer_recommended_gear="N2", acked=True, rv_used=0) == "N2"

    assert HARQPhyModem.HEADER_COMBINE_TTL_SEC >= 40.0, "header Chase-combining TTL must cover 19.34 s narrow retries"

    # 2. Adaptive narrow SACK requires fresh outbound SNR, stays N1 for stateless DGRAMs,
    #    blocks ping-pong after force_robust until a newer outbound report, and holds G0 on 3rd dup.
    hub = SimHFChannelHub(HFChannelConditions(snr_db=20.0), seed=5001)
    eng = OpenHFLinkEngine("K5PO", hub.register("K5PO"), narrow_only=True, initial_gear="N1", ack_timeout_sec=6.0)
    peer = CallsignAddress.parse("NT7S-2")
    other = CallsignAddress.parse("W7AW")
    eng.state = "CONNECTED"
    eng.peer_addr = peer
    eng.session_id = 77
    eng.acm.current_idx = eng.acm.index_map["N3"]

    def _pop_sack_gear(dst: CallsignAddress, sid: int, snr: float, evm: float, ok: bool = True, force_robust: bool = False) -> str:
        rx = _make_narrow_rx(snr, evm, 0.0)
        eng._send_sack(dst, 10, ok, 0, rx, reply_narrow=True, session_id=sid, force_robust=force_robust)
        return str(eng._pending_control_tx.pop().gear_id)

    # No outbound report yet -> must stay N1
    assert _pop_sack_gear(peer, 77, 19.0, -21.0) == "N1"
    eng.acm.snr_ewma_db = 19.0
    eng._outbound_report_mono = time.monotonic()

    assert _pop_sack_gear(peer, 77, 19.0, -21.0) == "N3", "strong N3 narrow session should send N3 SACK"
    assert _pop_sack_gear(other, 0, 19.0, -21.0) == "N1", "stateless DGRAM ACK must stay at N1"
    assert _pop_sack_gear(peer, 77, 14.5, -16.0) == "N2", "mid-strong N2 narrow session should send N2 SACK"
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, ok=False) == "N1", "HARQ NACK must stay at robust N1"
    assert _pop_sack_gear(peer, 77, 19.0, -21.0) == "N3"
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, force_robust=True) == "N1"
    # Next normal burst must NOT ping-pong back to N3 until a newer outbound report arrives!
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, force_robust=False) == "N1"
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, force_robust=True) == "G0"
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, force_robust=True) == "G0"
    # Fresh outbound report re-enables N3 SACK
    eng._outbound_report_mono = time.monotonic() + 1.0
    assert _pop_sack_gear(peer, 77, 19.0, -21.0, force_robust=False) == "N3"

    # 3. Wide fallback uses G0=48x1 / N1=128x2 while narrow uses 96x1 / 128x3, and a late
    #    ok=True SACK for a just-rechunked sequence clears superseded bytes instead of livelocking.
    assert GEAR_LADDER[GEAR_INDEX["G0"]].max_chunk_bytes == 48
    assert GEAR_LADDER[GEAR_INDEX["N1"]].max_chunk_bytes == 128
    assert GEAR_LADDER[GEAR_INDEX["N1"]].max_subframes == 2
    assert NARROW_GEAR_LADDER_LEGACY[NARROW_GEAR_INDEX_LEGACY["G0"]].max_chunk_bytes == 96
    assert NARROW_GEAR_LADDER_LEGACY[NARROW_GEAR_INDEX_LEGACY["N1"]].max_chunk_bytes == 128
    assert NARROW_GEAR_LADDER_LEGACY[NARROW_GEAR_INDEX_LEGACY["N1"]].max_subframes == 3
    assert NARROW_GEAR_LADDER[NARROW_GEAR_INDEX["G0"]].max_chunk_bytes == 112
    assert NARROW_GEAR_LADDER[NARROW_GEAR_INDEX["N1"]].max_chunk_bytes == 136
    assert NARROW_GEAR_LADDER[NARROW_GEAR_INDEX["N1"]].max_subframes == 3

    hub_r = SimHFChannelHub(HFChannelConditions(snr_db=20.0), seed=5002)
    eng_w = OpenHFLinkEngine("W1AAA", hub_r.register("W1AAA"), initial_gear="G2", max_gear="G4", ack_timeout_sec=1.0)
    peer_w = CallsignAddress.parse("W2BBB")
    eng_w.state = "CONNECTED"
    eng_w.peer_addr = peer_w
    eng_w.session_id = 0x414
    eng_w.open_stream(2, name="file", urgent=False, compressible=False)
    eng_w.send_stream_data(2, bytes(i & 0xFF for i in range(1500)), compressible=False)
    nxt = eng_w._pick_next_data_frame()
    assert nxt is not None
    frm, g_id, subs = nxt
    old_seq = frm.seq
    eng_w._set_in_flight(frm, gear_id=g_id, subframes=subs)
    eng_w.acm.current_idx = eng_w.acm.index_map["G0"]
    assert eng_w._rechunk_in_flight_for_current_gear(eng_w._in_flight) is not None
    assert eng_w._in_flight is not None and eng_w._in_flight.seq != old_seq
    assert len(eng_w._in_flight.subframes[0].raw_data) == 48
    late_sack = L2Frame(
        ftype=FrameType.SACK,
        src=peer_w,
        dst=CallsignAddress.parse("W1AAA"),
        seq=99,
        session_id=0x414,
        meta={"ack_seq": old_seq, "ok": True, "snr": 10.0, "evm": -12.0, "rec_gear": "G2"},
    )
    phy_w = HARQPhyModem()
    bb_sack = phy_w.encode_harq_burst(pack_l2_frame(late_sack), "G1", "W2BBB", 99, 0).baseband_iq
    eng_w._handle_rx_packet(
        RxBurstPacket(samples=bb_sack, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="wide")
    )
    assert eng_w._in_flight is None, "late OK SACK must clear superseded rechunked in_flight"
    assert not eng_w._retry_subframes, "covered 0..1024 retry bytes must be removed"
    assert eng_w._streams[2].tx_acked_offset == 1024
    assert len(eng_w._streams[2].tx_buf) == 476
    print("[PASS] OHF500 Phase A: fast narrow ACM, adaptive N2/N3 SACK, wide G0/N1 isolation & late-SACK recovery")


def test_narrow_500hz_phase_b_short_sack_gears_and_compat() -> None:
    from open_hf_bench.framing import ShortSack, pack_short_sack, unpack_short_sack
    from open_hf_l2.link_engine import CAP_NARROW_V2, FLAG_NARROW_V2
    from open_hf_l2.rig_io import AUDIO_FS_HZ, StreamingBurstDetector

    phy = HARQPhyModem()

    # 1. ShortSack pack/unpack round-trip & CRC-24Q rejection + Fast/Robust waveform + detector early-exit.
    for robust, max_dur_sec in ((False, 1.55), (True, 1.95)):
        ss = ShortSack(
            session_id=0x5150,
            ack_seq=73,
            ok=not robust,
            next_rv=1 if robust else 0,
            sub_count=5,
            ack_bitmap=0b0001_0101 if robust else 0,
            rec_gear="N0" if robust else "N2H",
            snr_db=3.5 if robust else 13.5,
            evm_db=-5.0 if robust else -16.5,
            robust_bpsk=robust,
        )
        raw = pack_short_sack(ss)
        assert len(raw) == 12
        dec_ss = unpack_short_sack(raw)
        assert dec_ss is not None and dec_ss.session_id == ss.session_id and dec_ss.rec_gear == ss.rec_gear
        bad = bytearray(raw)
        bad[3] ^= 0x08
        assert unpack_short_sack(bytes(bad)) is None

        tx = phy.encode_narrow_short_sack(ss)
        assert tx.duration_sec <= max_dur_sec, (robust, tx.duration_sec)
        assert tx.spectrum.obw_99_hz < 500.0

        det = StreamingBurstDetector(
            fs_audio=AUDIO_FS_HZ,
            carrier_hz=1500.0,
            enable_wide=False,
            enable_narrow=True,
            enable_busy_detector=False,
            check_narrow_every=1,
        )
        pad0 = [0.0] * int(0.5 * AUDIO_FS_HZ)
        pad1 = [0.0] * int(1.5 * AUDIO_FS_HZ)
        import numpy as np
        stream = np.concatenate([np.zeros(len(pad0)), tx.usb_audio, np.zeros(len(pad1))])
        pkts = []
        for i in range(0, len(stream), 2400):
            pkts.extend(det.push(stream[i : i + 2400]))
        assert len(pkts) == 1, f"expected 1 early-exit ShortSack packet for robust={robust}, got {len(pkts)}"
        assert len(pkts[0].samples) / AUDIO_FS_HZ <= (2.5 if robust else 2.1)
        rx = phy.decode_harq_usb_audio(pkts[0].samples, fs_audio=AUDIO_FS_HZ, carrier_hz=1500.0, mode="narrow")
        assert rx.short_sack is not None
        assert rx.short_sack.session_id == ss.session_id
        assert rx.short_sack.ack_seq == ss.ack_seq
        assert rx.short_sack.rec_gear == ss.rec_gear
        assert rx.short_sack.robust_bpsk == robust

    # 2. All 5 Phase B gears encode/decode cleanly within 500 Hz OBW (split payload geometry).
    for g, plen in (("N0", 120), ("N1H", 180), ("N2H", 240), ("N4", 300), ("N5", 400)):
        payload = bytes((i * 41 + 7) & 0xFF for i in range(plen))
        tx = phy.encode_harq_burst(payload, g, "NT7S", 12, 0)
        assert tx.spectrum.obw_99_hz < 500.0, (g, tx.spectrum.obw_99_hz)
        rx = phy.decode_harq_usb_audio(tx.usb_audio, fs_audio=AUDIO_FS_HZ, carrier_hz=1500.0, mode="narrow")
        assert rx.header_ok and rx.payload_ok and rx.payload == payload, (g, rx.header_ok, rx.payload_ok)

    # 3. FLAG_NARROW_V2 capability negotiation & legacy backward compatibility + ShortSack step-down.
    hub = SimHFChannelHub(HFChannelConditions(snr_db=20.0), seed=7172)
    eng = OpenHFLinkEngine("NT7S", hub.register("NT7S"), narrow_only=True, ack_timeout_sec=2.0)
    peer = CallsignAddress.parse("K5PO")
    me = CallsignAddress.parse("NT7S")

    eng.connect("K5PO")
    assert eng._in_flight is not None
    assert eng._in_flight.frame.flags & FLAG_NARROW_V2, "CONNECT must advertise FLAG_NARROW_V2"

    # Legacy peer (no FLAG_NARROW_V2) stays on 4-rung ladder & full L2 SACK.
    legacy_ack = L2Frame(
        ftype=FrameType.CONN_ACK,
        src=peer,
        dst=me,
        seq=1,
        session_id=eng.session_id,
        flags=make_flags(narrow=True),
        meta={"ack_seq": eng._in_flight.seq, "snr": 22.0, "rec_gear": "N3"},
    )
    bb_leg = phy.encode_harq_burst(pack_l2_frame(legacy_ack), "N1", "K5PO", 1, 0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_leg, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    assert not eng.peer_narrow_v2
    assert not eng.acm.extended_narrow
    eng._pending_control_tx.clear()
    eng._send_sack(peer, 10, True, 0, _make_narrow_rx(20.0, -22.0), reply_narrow=True, session_id=eng.session_id, sub_count=5)
    leg_ctrl = eng._pending_control_tx.pop()
    assert leg_ctrl.short_sack is None
    assert leg_ctrl.frame.meta["rec_gear"] == "N3"

    # Phase B peer (with FLAG_NARROW_V2) unlocks 7-rung ladder & ShortSack Fast -> Robust -> Legacy G0 step-down.
    eng.abort()
    v2_conn = L2Frame(
        ftype=FrameType.CONNECT,
        src=peer,
        dst=me,
        seq=5,
        session_id=0x5544,
        flags=make_flags(narrow=True) | FLAG_NARROW_V2,
        meta={"gear": "N1", "caps": ["chat", "file"]},
    )
    bb_v2 = phy.encode_harq_burst(pack_l2_frame(v2_conn), "N1", "K5PO", 5, 0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_v2, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    assert eng.peer_narrow_v2 and eng.acm.extended_narrow
    assert CAP_NARROW_V2 in eng.peer_capabilities
    conn_ack_item = eng._pending_control_tx.pop()
    assert conn_ack_item.frame.flags & FLAG_NARROW_V2

    rx_hi = _make_narrow_rx(14.0, -16.0)
    eng._send_sack(peer, 20, True, 0, rx_hi, reply_narrow=True, session_id=0x5544, sub_count=5, force_robust=False)
    ss1 = eng._pending_control_tx.pop().short_sack
    assert ss1 is not None and not ss1.robust_bpsk and ss1.rec_gear == "N2H"

    eng._send_sack(peer, 20, True, 0, rx_hi, reply_narrow=True, session_id=0x5544, sub_count=5, force_robust=True)
    ss2 = eng._pending_control_tx.pop().short_sack
    assert ss2 is not None and ss2.robust_bpsk

    eng._send_sack(peer, 20, True, 0, rx_hi, reply_narrow=True, session_id=0x5544, sub_count=5, force_robust=True)
    c3 = eng._pending_control_tx.pop()
    assert c3.short_sack is None and c3.gear_id == "G0"

    # 4. Asymmetric POTA dup-CONNECT CONN_ACK step-down: Phase B (N1 -> N0 -> G0) & legacy (N1 -> G0).
    eng.abort()
    gears_v2 = []
    for seq in (1, 2, 3, 4):
        dc = L2Frame(
            ftype=FrameType.CONNECT,
            src=peer,
            dst=me,
            seq=seq,
            session_id=0x7711,
            flags=make_flags(narrow=True) | FLAG_NARROW_V2,
            meta={"gear": "N1", "caps": ["chat", "file"]},
        )
        bb_dc = phy.encode_harq_burst(pack_l2_frame(dc), "N1", "K5PO", seq, 0).baseband_iq
        eng._handle_rx_packet(RxBurstPacket(samples=bb_dc, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
        gears_v2.append(eng._pending_control_tx.pop().gear_id)
    assert gears_v2 == ["N1", "N0", "G0", "G0"], gears_v2

    eng.abort()
    gears_leg = []
    for seq in (1, 2, 3):
        dc = L2Frame(
            ftype=FrameType.CONNECT,
            src=peer,
            dst=me,
            seq=seq,
            session_id=0x7722,
            flags=make_flags(narrow=True),
            meta={"gear": "N1", "caps": ["chat", "file"]},
        )
        bb_dc = phy.encode_harq_burst(pack_l2_frame(dc), "N1", "K5PO", seq, 0).baseband_iq
        eng._handle_rx_packet(RxBurstPacket(samples=bb_dc, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
        gears_leg.append(eng._pending_control_tx.pop().gear_id)
    assert gears_leg == ["N1", "G0", "G0"], gears_leg

    # 5. Review-hardening regressions (Short-SACK recovery, session_id=0 DGRAM, sub_count>8, dup prune, outbound connect).
    eng.abort()
    v2_conn2 = L2Frame(
        ftype=FrameType.CONNECT, src=peer, dst=me, seq=1, session_id=0x5588,
        flags=make_flags(narrow=True) | FLAG_NARROW_V2, meta={"gear": "N1", "caps": ["chat", "file"]},
    )
    bb_v2_2 = phy.encode_harq_burst(pack_l2_frame(v2_conn2), "N1", "K5PO", 1, 0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_v2_2, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    # Dup CONNECT prunes queued N1 CONN_ACK and leaves only stepped-down N0 CONN_ACK
    v2_conn2_dup = L2Frame(
        ftype=FrameType.CONNECT, src=peer, dst=me, seq=2, session_id=0x5588,
        flags=make_flags(narrow=True) | FLAG_NARROW_V2, meta={"gear": "N1", "caps": ["chat", "file"]},
    )
    bb_v2_dup = phy.encode_harq_burst(pack_l2_frame(v2_conn2_dup), "N1", "K5PO", 2, 0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_v2_dup, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    cacks = [c.gear_id for c in eng._pending_control_tx if c.frame.ftype == FrameType.CONN_ACK]
    assert cacks == ["N0"], f"expected single pruned N0 CONN_ACK, got {cacks}"
    eng._pending_control_tx.clear()

    # Routine HARQ NACK -> Robust BPSK, then clean ACK recovers to Fast QPSK
    eng._send_sack(peer, 30, False, 1, rx_hi, reply_narrow=True, session_id=0x5588, sub_count=5)
    assert eng._pending_control_tx.pop().short_sack.robust_bpsk
    eng._send_sack(peer, 31, True, 0, rx_hi, reply_narrow=True, session_id=0x5588, sub_count=5)
    assert not eng._pending_control_tx.pop().short_sack.robust_bpsk

    # Connected peer DGRAM (session_id=0) and third-party DGRAM must get full L2 SACK + legacy rec_gear
    eng._send_sack(peer, 32, True, 0, _make_narrow_rx(22.0, -24.0), reply_narrow=True, session_id=0, sub_count=0)
    dc_peer = eng._pending_control_tx.pop()
    assert dc_peer.short_sack is None and dc_peer.frame.meta["rec_gear"] == "N3"
    eng._send_sack(CallsignAddress.parse("W1AW"), 33, True, 0, _make_narrow_rx(22.0, -24.0), reply_narrow=True, session_id=0, sub_count=0)
    dc_third = eng._pending_control_tx.pop()
    assert dc_third.short_sack is None and dc_third.frame.meta["rec_gear"] == "N3"

    # sub_count > 8 / ack_bitmap > 0xFF falls back to full L2 SACK
    eng._send_sack(peer, 34, False, 0, rx_hi, reply_narrow=True, session_id=0x5588, ack_bitmap=0x101, sub_count=9)
    assert eng._pending_control_tx.pop().short_sack is None

    # Outbound connect with explicit Phase B initial_gear stays legacy until CONN_ACK confirms FLAG_NARROW_V2
    eng.abort()
    eng.connect("K5PO", initial_gear="N2H")
    assert not eng.acm.extended_narrow

    # 6. Grok review regressions:
    # 6a. Compact 8-byte SACK round-trips ALL 16 gears (including N0, N1H, N2H, N4, N5) in 32 bytes.
    from open_hf_l2.frames import L2_HDR_BYTES, unpack_l2_frame
    for gid in ("G0", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "N1", "N2", "N3", "N0", "N1H", "N2H", "N4", "N5"):
        sf = L2Frame(
            ftype=FrameType.SACK,
            src=me,
            dst=peer,
            seq=40,
            session_id=0x5588,
            flags=make_flags(narrow=(gid == "G0" or gid.startswith("N"))),
            meta={
                "ack_seq": 40,
                "ok": True,
                "next_rv": 0,
                "sub_count": 3,
                "ack_bitmap": 0b111,
                "rec_gear": gid,
                "snr": 10.5,
                "evm": -14.0,
            },
        )
        wire = pack_l2_frame(sf)
        assert len(wire) == L2_HDR_BYTES + 8, f"compact SACK must stay 32 B for {gid}"
        dec = unpack_l2_frame(wire)
        assert dec.meta["rec_gear"] == gid, f"compact SACK rec_gear round-trip failed for {gid}: got {dec.meta['rec_gear']}"

    # 6b. Short-SACK G0 fallback preserves N0 across wire pack/unpack (must NOT rewrite to G0).
    eng.abort()
    v2_conn3 = L2Frame(
        ftype=FrameType.CONNECT, src=peer, dst=me, seq=1, session_id=0x55AA,
        flags=make_flags(narrow=True) | FLAG_NARROW_V2, meta={"gear": "N1", "caps": ["chat", "file"]},
    )
    bb_v2_3 = phy.encode_harq_burst(pack_l2_frame(v2_conn3), "N1", "K5PO", 1, 0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_v2_3, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    eng._pending_control_tx.clear()
    rx_3db = _make_narrow_rx(3.0, -5.0)
    eng._send_sack(peer, 50, True, 0, rx_3db, reply_narrow=True, session_id=0x55AA, sub_count=2, force_robust=True)
    _ = eng._pending_control_tx.pop()
    eng._send_sack(peer, 50, True, 0, rx_3db, reply_narrow=True, session_id=0x55AA, sub_count=2, force_robust=True)
    fb_ctrl = eng._pending_control_tx.pop()
    assert fb_ctrl.short_sack is None and fb_ctrl.gear_id == "G0"
    fb_dec = unpack_l2_frame(pack_l2_frame(fb_ctrl.frame))
    assert fb_dec.meta["rec_gear"] == "N0", f"G0 fallback SACK must preserve N0, got {fb_dec.meta['rec_gear']}"

    # 6c. Short-SACK RX must be bound to session_carrier_hz (±150 Hz); a bound one proves the peer is v2.
    eng.abort()
    eng.state = "CONNECTED"
    eng.narrow_only = True
    eng.peer_narrow_v2 = False
    eng.peer_addr = peer
    eng.session_id = 0x6677
    eng.session_carrier_hz = 600.0
    st2 = eng.open_stream(2, name="file")
    st2.tx_acked_offset = 0
    df = L2Frame(ftype=FrameType.DATA, src=me, dst=peer, seq=77, stream_id=2, session_id=0x6677, stream_offset=0, payload=b"A" * 200)
    eng._set_in_flight(df, gear_id="N1", raw_payload_len=200, raw_data=b"A" * 200)
    ss_spoof = ShortSack(
        session_id=0x6677, ack_seq=77, ok=True, next_rv=0, sub_count=1,
        ack_bitmap=0x01, rec_gear="N5", snr_db=20.0, evm_db=-22.0, robust_bpsk=False,
    )
    ss_bb = phy.encode_narrow_short_sack(ss_spoof, carrier_hz=600.0).baseband_iq
    # Wrong carrier slot (2250 Hz vs 600 Hz) -> must NOT ACK
    eng._handle_rx_packet(RxBurstPacket(samples=ss_bb, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=2250.0, mode_hint="narrow"))
    assert eng._in_flight is not None and st2.tx_acked_offset == 0
    # Matching slot (600 Hz) with peer_narrow_v2 still False (missed CONN_ACK) -> MUST ACK,
    # advance tx_acked_offset to 200 and learn peer_narrow_v2
    eng._handle_rx_packet(RxBurstPacket(samples=ss_bb, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=600.0, mode_hint="narrow"))
    assert eng._in_flight is None and st2.tx_acked_offset == 200
    assert eng.peer_narrow_v2

    # 6d. Heard-list narrow recommendation uses Phase B ladder (recommends N5 at 22 dB).
    pkt_dummy = RxBurstPacket(samples=ss_bb, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow")
    eng._record_heard_and_spot("W1AW", _make_narrow_rx(22.0, -24.0), pkt_dummy, "DGRAM", "CQ", emit_spot=False)
    assert eng._heard["W1AW"].rec_narrow_gear == "N5", eng._heard["W1AW"].rec_narrow_gear

    # 6e. Compact SACK clears pre-set FLAG_NARROW for G1..G7, wide ACM accepts narrow initial_gear,
    #     and explicit --max-gear N4 is preserved across set_extended_narrow(False -> True).
    sf_g2 = L2Frame(
        ftype=FrameType.SACK, src=me, dst=peer, seq=41, session_id=0x5588,
        flags=make_flags(narrow=True),
        meta={"ack_seq": 41, "ok": True, "rec_gear": "G2"},
    )
    assert unpack_l2_frame(pack_l2_frame(sf_g2)).meta["rec_gear"] == "G2"
    wide_acm = ACMController(initial_gear="N2H", min_gear="G0", max_gear="G7", narrow_only=False)
    assert wide_acm.current_gear.gear_id == "G2"
    cap_n4 = ACMController(initial_gear="N1", min_gear="G0", max_gear="N4", narrow_only=True)
    assert cap_n4.ladder[cap_n4.max_idx].gear_id == "N4"
    cap_n4.set_extended_narrow(False)
    assert cap_n4.ladder[cap_n4.max_idx].gear_id == "N3"
    cap_n4.set_extended_narrow(True)
    assert cap_n4.ladder[cap_n4.max_idx].gear_id == "N4"

    # 6f. Wide-started engine with max_gear="N4" preserves ceiling N4 when entering narrow
    #     via inbound narrow Phase B CONNECT or set_narrow_only(True).
    eng_w_n4 = OpenHFLinkEngine("NT7S", hub.register("NT7S-4"), narrow_only=False, max_gear="N4")
    eng_w_n4._handle_rx_packet(RxBurstPacket(samples=bb_v2_3, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    assert eng_w_n4.narrow_only and eng_w_n4.acm.extended_narrow
    assert eng_w_n4.acm.ladder[eng_w_n4.acm.max_idx].gear_id == "N4"
    assert eng_w_n4.acm.update_from_feedback(22.5, -24.0, "N5", acked=True, rv_used=0) == "N4"
    eng_w_n4.abort()
    eng_w_n4.set_narrow_only(True)
    eng_w_n4._handle_rx_packet(RxBurstPacket(samples=bb_v2_3, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="narrow"))
    assert eng_w_n4.acm.ladder[eng_w_n4.acm.max_idx].gear_id == "N4"
    assert eng_w_n4.acm.update_from_feedback(22.5, -24.0, "N5", acked=True, rv_used=0) == "N4"
    print("[PASS] OHF500 Phase B: Short-SACK, N0..N5 split-geometry gears, detector early-exit, dup-CONNECT step-down & FLAG_NARROW_V2 compat")


def test_k5po_l2_hdr_only_reack_g2_sack_and_connected_busy_hold() -> None:
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("K5PO", hub.register("K5PO-k5po"), ack_timeout_sec=6.0)
    peer = CallsignAddress.parse("NT7S")
    me = CallsignAddress.parse("K5PO")
    eng.state = "CONNECTED"
    eng.peer_addr = peer
    eng.session_id = 0x55AA
    eng.session_carrier_hz = 1500.0
    eng.peer_capabilities = [CAP_FAST_TURN]

    # 1. HDR_ONLY on already-decoded seq=16721 must re-ACK robustly instead of NACKing.
    phy = HARQPhyModem()
    burst = L2Frame(
        ftype=FrameType.DATA_BURST,
        src=peer,
        dst=me,
        seq=16721,
        session_id=0x55AA,
        subframes=[
            SubFrame(stream_id=2, flags=0, stream_offset=i * 8, payload=f"payload{i}".encode())
            for i in range(3)
        ],
    )
    wire = pack_l2_frame(burst)
    bb_rv0 = phy.encode_harq_burst(wire, "G2", "NT7S", 16721, rv=0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_rv0, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="wide"))
    first_sack = eng._pending_control_tx.pop()
    assert first_sack.frame.meta["ok"] is True and first_sack.frame.meta["ack_bitmap"] == 0b111

    bb_rv2 = phy.encode_harq_burst(wire, "G2", "NT7S", 16721, rv=2).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_rv2, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="wide"))
    reack = eng._pending_control_tx.pop()
    assert reack.frame.meta["ack_seq"] == 16721
    assert reack.frame.meta["ok"] is True, "already-decoded HDR_ONLY must re-ACK (ok=True)"
    assert reack.frame.meta["ack_bitmap"] == 0b111 and reack.frame.meta["sub_count"] == 3
    assert reack.gear_id == "G1"

    # 2. G2 SACK threshold (>= 12.0 dB, coh >= 0.65, tau < 2.0 ms) & sack_reverse !ok protection.
    eng.acm.current_idx = eng.acm.index_map["G2"]
    eng._sack_upgrade_blocked_mono = None
    eng._last_peer_rx_wide_snr_db = 9.5
    eng._last_peer_rx_coh = 0.85
    eng._last_peer_rx_tau_ms = 0.3
    eng._get_or_create_stream_locked(1).tx_buf.extend(b"qsb-crest")
    f_crest, _, _ = eng._pick_next_data_frame()
    assert f_crest.rv == 2, f"9.5 dB crest must stay on hint=2 (G1), got {f_crest.rv}"

    eng._last_peer_rx_wide_snr_db = 13.0
    eng._last_peer_rx_coh = 0.90
    eng._last_peer_rx_tau_ms = 0.3
    eng._get_or_create_stream_locked(1).tx_buf.extend(b"clean")
    f_clean, _, _ = eng._pick_next_data_frame()
    assert f_clean.rv == 3, f"13 dB clean path should allow hint=3 (G2), got {f_clean.rv}"

    rx_clean_13 = HARQRxResult(
        detected=True,
        header_ok=True,
        payload_ok=True,
        header=BurstHeader(
            gear_id="G2",
            narrow_mode=False,
            n_payload_blocks=8,
            seq_num=51,
            rv=0,
            payload_len=300,
            callsign="NT7S",
        ),
        est_snr_db=13.0,
        evm_db=-13.0,
        delay_spread_ms=0.3,
        doppler_coherence=0.90,
        payload=b"",
        rv=0,
        harq_combined=False,
        harq_rv_count=1,
        next_rv_needed=0,
        total_cfo_hz=0.0,
        sro_ppm=0.0,
    )
    eng._send_sack(peer, 51, True, 0, rx_clean_13, session_id=0x55AA, force_robust=False)
    g2_sack = eng._pending_control_tx.pop()
    assert g2_sack.gear_id == "G2"

    nack_of_sack = L2Frame(
        ftype=FrameType.SACK,
        src=peer,
        dst=me,
        seq=900,
        session_id=0x55AA,
        meta={"ack_seq": g2_sack.frame.seq, "ok": False, "next_rv": 1, "sub_count": 0, "snr": 2.5, "evm": -2.0, "rec_gear": "N1"},
    )
    bb_ns = phy.encode_harq_burst(pack_l2_frame(nack_of_sack), "G1", "NT7S", 900, rv=0).baseband_iq
    eng._handle_rx_packet(RxBurstPacket(samples=bb_ns, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0, mode_hint="wide"))
    assert eng.acm.current_gear.gear_id == "G2", "failed control SACK must not slam DATA gear down"
    assert eng.acm.consecutive_failures == 0
    assert eng._sack_upgrade_blocked_mono is not None
    retry = eng._pending_control_tx.pop()
    assert retry.gear_id == "G1"

    # Blocked hint=3 must stay on G1 and must NOT upgrade severe-multipath N1 to G1;
    # a newer successful outbound report clears the block and re-enables G2 SACK.
    eng._peer_sack_hint = 3
    eng._send_sack(peer, 52, True, 0, rx_clean_13, session_id=0x55AA, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G1"
    rx_mp = _make_narrow_rx(14.0, -14.0, 3.5)
    eng._send_sack(peer, 53, True, 0, rx_mp, session_id=0x55AA, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "N1"
    eng._outbound_report_mono = eng._sack_upgrade_blocked_mono + 1.0
    eng._send_sack(peer, 54, True, 0, rx_clean_13, session_id=0x55AA, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G2"

    # 3. Connected in-flight waiting for peer SACK must not report as BUSY-held.
    now_m = time.monotonic()
    eng._set_in_flight(
        L2Frame(
            ftype=FrameType.DATA_BURST,
            src=me,
            dst=peer,
            seq=16718,
            session_id=0x55AA,
            subframes=[SubFrame(stream_id=2, flags=0, stream_offset=0, payload=b"in-flight")],
        ),
        "G2",
        0,
    )
    eng._in_flight.attempts = 1
    eng._in_flight.last_tx_time = now_m
    eng._in_flight.retry_timeout_sec = 6.0
    eng._in_flight.nack_ready = False
    eng._get_or_create_stream_locked(2).tx_buf.extend(b"next file chunk")
    assert eng._queued_tx_items(lbt_held=True, conn_held=True, now=now_m + 0.5) == []
    eng._in_flight.nack_ready = True
    assert len(eng._queued_tx_items(lbt_held=True, conn_held=True, now=now_m + 0.6)) == 1
    print("[PASS] K5PO L2 fixes: HDR_ONLY re-ACK, G2 SACK threshold + sack_reverse protection, connected BUSY hold")


def test_v07_wire_freeze_g1h_short_sack_hysteresis_and_dgram_retry() -> None:
    """v0.7 wire-freeze Python parity: G1H L1/L2/ACM, Short-SACK 6.5/8.5 dB hysteresis, DGRAM dup force_robust & dedup cap."""
    import numpy as np
    from open_hf_bench.framing import BurstHeader, pack_header, unpack_header
    from open_hf_l2.frames import FLAG_NARROW, FLAG_NARROW_V2, FLAG_WIDE_G1H, pack_l2_frame, unpack_l2_frame

    # 1. G1H L1 header wire disambiguation (narrow=0, wire_idx=8) vs N1 (narrow=1, wire_idx=8).
    raw_g1h = pack_header(BurstHeader(gear_id="G1H", narrow_mode=False, n_payload_blocks=6, payload_len=64, callsign="NT7S", seq_num=7))
    assert (raw_g1h[1] & 0x40) == 0 and (raw_g1h[1] & 0x0F) == 8
    dec_g1h, ok = unpack_header(raw_g1h)
    assert ok and dec_g1h is not None and dec_g1h.gear_id == "G1H" and not dec_g1h.narrow_mode

    # 2. Compact 32-byte SACK round-trips G1H with (FLAG_NARROW=0, FLAG_NARROW_V2=1, rec_g_i=0).
    me = CallsignAddress.parse("NT7S")
    peer = CallsignAddress.parse("W1AW")
    sf = L2Frame(
        ftype=FrameType.SACK, src=me, dst=peer, seq=4, session_id=0x4A21,
        meta={"ack_seq": 3, "ok": True, "sub_count": 3, "ack_bitmap": 7, "next_rv": 0, "rec_gear": "G1H", "snr": 3.0, "evm": -11.5},
    )
    sw = pack_l2_frame(sf)
    assert len(sw) == 32 and (sw[2] & FLAG_NARROW) == 0 and (sw[2] & FLAG_NARROW_V2) != 0
    assert unpack_l2_frame(sw).meta["rec_gear"] == "G1H"

    # 3. FLAG_WIDE_G1H negotiation & legacy downgrade.
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("NT7S", hub.register("NT7S"), narrow_only=False)
    eng.connect("W1AW", initial_gear="G2")
    assert eng._in_flight.frame.flags & FLAG_WIDE_G1H
    assert not eng.acm.extended_wide
    assert eng._rec_gear_for_peer("G1H", False) == "G1"
    eng.peer_wide_g1h = True
    eng.acm.set_extended_wide(True)
    assert eng._rec_gear_for_peer("G1H", False) == "G1H"
    assert eng.acm.recommend_gear_for_snr(5.0, -12.0, 0.2) == "G1H"

    # 4. Narrow Short-SACK 2.0 dB hysteresis (6.5 / 8.5 dB).
    neng = OpenHFLinkEngine("NT7S", hub.register("NT7S-N"), narrow_only=True)
    neng.state = "CONNECTED"
    neng.peer_addr = peer
    neng.session_id = 0x5150
    neng.peer_narrow_v2 = True
    neng.acm.set_extended_narrow(True)
    neng._send_sack(peer, 1, True, 0, _make_narrow_rx(7.5, -10.0, 0.2), session_id=0x5150, ack_bitmap=1, sub_count=1)
    assert not neng._pending_control_tx.pop().short_sack.robust_bpsk
    neng._send_sack(peer, 2, True, 0, _make_narrow_rx(6.0, -9.0, 0.2), session_id=0x5150, ack_bitmap=1, sub_count=1)
    assert neng._pending_control_tx.pop().short_sack.robust_bpsk
    neng._send_sack(peer, 3, True, 0, _make_narrow_rx(7.5, -10.0, 0.2), session_id=0x5150, ack_bitmap=1, sub_count=1)
    assert neng._pending_control_tx.pop().short_sack.robust_bpsk
    neng._send_sack(peer, 4, True, 0, _make_narrow_rx(8.6, -11.0, 0.2), session_id=0x5150, ack_bitmap=1, sub_count=1)
    assert not neng._pending_control_tx.pop().short_sack.robust_bpsk

    # 5. DGRAM duplicate force_robust re-SACK and <= 256 dedup cap (real L1+L2 Chase rv=0 + rv=3).
    reng = OpenHFLinkEngine("W1AW", hub.register("W1AW"), narrow_only=False)
    rx_msgs: list[bytes] = []
    reng.on_dgram_rx = lambda _src, _sid, data, _snr: rx_msgs.append(data)
    phy = HARQPhyModem()
    dg = L2Frame(ftype=FrameType.DGRAM, src=me, dst=peer, seq=88, stream_id=10, flags=make_flags(ack_req=True, eot_id=True), payload=b"HI")
    dg_wire = pack_l2_frame(dg)
    tx0 = phy.encode_harq_burst(dg_wire, gear_id="G2", callsign="NT7S", seq_num=88, rv=0)
    tx3 = phy.encode_harq_burst(dg_wire, gear_id="G2", callsign="NT7S", seq_num=88, rv=3)
    reng._handle_rx_packet(RxBurstPacket(samples=tx0.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=0.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "G2"
    reng._handle_rx_packet(RxBurstPacket(samples=tx3.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=1.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "G1"
    assert len(rx_msgs) == 1
    now_m = time.monotonic()
    for s in range(1000, 1300):
        reng._rx_dgram_dedup[("NT7S", s)] = now_m + s * 1e-4
    dg2 = L2Frame(ftype=FrameType.DGRAM, src=me, dst=peer, seq=999, stream_id=10, flags=0, payload=b"X")
    tx_cap = phy.encode_harq_burst(pack_l2_frame(dg2), gear_id="G2", callsign="NT7S", seq_num=999, rv=0)
    reng._handle_rx_packet(RxBurstPacket(samples=tx_cap.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=2.0, carrier_hz=1500.0))
    assert len(reng._rx_dgram_dedup) <= 256

    # 6. Review P1 regressions in Python parity:
    # P1 #1: stateless DGRAM SACK downgrades G1H -> G1 even when connected to a v0.7 peer.
    assert eng._rec_gear_for_peer("G1H", False, allow_wide_g1h=False) == "G1"
    # P1 #3: duplicate narrow DGRAM when idle steps down directly N1 -> G0.
    ndg = L2Frame(ftype=FrameType.DGRAM, src=me, dst=peer, seq=888, stream_id=10, flags=make_flags(ack_req=True, eot_id=True), payload=b"POTA")
    ndg_wire = pack_l2_frame(ndg)
    ntx0 = phy.encode_harq_burst(ndg_wire, gear_id="N1", callsign="NT7S", seq_num=888, rv=0)
    ntx3 = phy.encode_harq_burst(ndg_wire, gear_id="N1", callsign="NT7S", seq_num=888, rv=3)
    reng._handle_rx_packet(RxBurstPacket(samples=ntx0.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=3.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "N1"
    reng._handle_rx_packet(RxBurstPacket(samples=ntx3.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=4.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "G0"
    assert reng._sack_upgrade_blocked_mono is None
    # P1 #5: ACM set_extended_wide preserves configured max_gear="G1H" across False -> True.
    g1h_acm = ACMController(initial_gear="G1", min_gear="G0", max_gear="G1H", narrow_only=False)
    g1h_acm.set_extended_wide(False)
    assert g1h_acm.ladder[g1h_acm.max_idx].gear_id == "G1"
    g1h_acm.set_extended_wide(True)
    assert g1h_acm.ladder[g1h_acm.max_idx].gear_id == "G1H"
    # P1 #6: Short-SACK hysteresis holds Robust BPSK at 7.5 dB right after Legacy G0.
    neng._last_sent_sack["short_sack_robust"] = None
    neng._last_sent_sack["gear_id"] = "G0"
    neng._last_sent_sack["short_sack_stepped_down"] = False
    neng._send_sack(peer, 5, True, 0, _make_narrow_rx(7.5, -10.0, 0.2), session_id=0x5150, ack_bitmap=1, sub_count=1)
    assert neng._pending_control_tx.pop().short_sack.robust_bpsk
    # P2 #8: gear_id_from_wire rejects out-of-range 4-bit indices (>= 16 or < 0).
    from open_hf_bench.framing import gear_id_from_wire
    assert gear_id_from_wire(16, False) is None
    assert gear_id_from_wire(16, True) is None
    assert gear_id_from_wire(-1, False) is None

    # 7. Grok PR #156 review regressions (Python parity):
    # #1: default dgram_dedup_ttl_sec matches OHF-003 (300 s).
    assert eng.dgram_dedup_ttl_sec == 300.0
    # #3: reject explicit G1H on connectionless DGRAM.
    try:
        eng.send_datagram("W1AW", b"NO G1H", gear_id="G1H")
        raise AssertionError("send_datagram must reject gear_id='G1H'")
    except ValueError:
        pass
    # #4: compact SACK reserved wide+FLAG_NARROW_V2 codes 1..=7 decode with rec_gear omitted.
    base_sack_wire = bytearray(
        pack_l2_frame(
            L2Frame(
                ftype=FrameType.SACK,
                src=me,
                dst=peer,
                seq=1,
                session_id=0x1234,
                meta={"ack_seq": 99, "ok": True, "sub_count": 1, "ack_bitmap": 1, "next_rv": 0, "rec_gear": "G1H"},
            )
        )
    )
    for code in range(1, 8):
        w = bytearray(base_sack_wire)
        w[2] = (w[2] & ~FLAG_NARROW) | FLAG_NARROW_V2
        w[24 + 4] = (w[24 + 4] & ~(0x07 << 3)) | ((code & 0x07) << 3)
        dec = unpack_l2_frame(bytes(w))
        assert "rec_gear" not in dec.meta, f"reserved wide+FLAG_NARROW_V2 code {code} decoded as {dec.meta}"
    # #5: wide duplicate FLAG_ACK_REQ DGRAM steps down to G1 even when control_gear == G2.
    reng.control_gear = "G2"
    dg_c2 = L2Frame(ftype=FrameType.DGRAM, src=me, dst=peer, seq=404, stream_id=10, flags=make_flags(ack_req=True, eot_id=True), payload=b"G2")
    dg_c2_w = pack_l2_frame(dg_c2)
    tx_c2_0 = phy.encode_harq_burst(dg_c2_w, gear_id="G2", callsign="NT7S", seq_num=404, rv=0)
    tx_c2_3 = phy.encode_harq_burst(dg_c2_w, gear_id="G2", callsign="NT7S", seq_num=404, rv=3)
    reng._handle_rx_packet(RxBurstPacket(samples=tx_c2_0.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=5.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "G2"
    reng._handle_rx_packet(RxBurstPacket(samples=tx_c2_3.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=6.0, carrier_hz=1500.0))
    assert reng._pending_control_tx.pop().gear_id == "G1"
    # #2, #6, #8, #9: auto-retry RV0 clamp, QSY/mode cancel emitting ok=False, src-check on SACK, 16-entry eviction ok=False.
    from open_hf_l2.link_engine import _PendingAckDgram
    qsy_ack_evts: list[dict] = []
    qrig = hub.register("NT7S-Q")
    qrig.set_dial_freq_hz(14_115_000.0)
    qeng = OpenHFLinkEngine("NT7S", qrig, ignore_busy=True, cw_id_enabled=False)
    qeng.on_dgram_ack = lambda ev: qsy_ack_evts.append(ev)
    # #9: auto-retry clamps rv=1 -> rv=0 on Attempt 1.
    qeng.send_datagram("W1AW", b"RVCLAMP", gear_id="G1", seq=200, rv=1, ack_req=True, max_retries=1, retry_timeout_sec=5.0)
    assert qeng._pending_dgrams_tx[-1].rv == 0
    assert qeng._pending_dgrams_tx[-1].frame.rv == 0
    # Arm pending_ack_dgrams entry and test 200 Hz QSY immediate cancel + ok=False.
    pd_item = qeng._pending_dgrams_tx.pop()
    qeng._pending_ack_dgrams[200] = _PendingAckDgram(
        frame=pd_item.frame,
        gear_id="G1",
        carrier_hz=1500.0,
        retries_left=1,
        attempts=1,
        retry_timeout_sec=5.0,
        deadline=time.monotonic() + 5.0,
        created_at=time.monotonic(),
        ctx_dial_hz=14_115_000.0,
        ctx_ignore_busy=True,
        ctx_narrow=False,
    )
    ok_qsy, _, _ = qeng.set_dial_freq_hz(14_115_200.0)
    assert ok_qsy
    assert 200 not in qeng._pending_ack_dgrams
    assert len(qsy_ack_evts) == 1 and qsy_ack_evts[0]["ack_seq"] == 200 and qsy_ack_evts[0]["ok"] is False
    qsy_ack_evts.clear()
    # Narrow/wide toggle immediate cancel + ok=False.
    qeng.send_datagram("W1AW", b"MODE", gear_id="G1", seq=201, rv=0, ack_req=True, max_retries=1, retry_timeout_sec=5.0)
    pd_item2 = qeng._pending_dgrams_tx.pop()
    qeng._pending_ack_dgrams[201] = _PendingAckDgram(
        frame=pd_item2.frame,
        gear_id="G1",
        carrier_hz=1500.0,
        retries_left=1,
        attempts=1,
        retry_timeout_sec=5.0,
        deadline=time.monotonic() + 5.0,
        created_at=time.monotonic(),
        ctx_dial_hz=14_115_200.0,
        ctx_ignore_busy=True,
        ctx_narrow=False,
    )
    assert qeng.set_narrow_only(True)
    assert 201 not in qeng._pending_ack_dgrams
    assert len(qsy_ack_evts) == 1 and qsy_ack_evts[0]["ack_seq"] == 201 and qsy_ack_evts[0]["ok"] is False
    qsy_ack_evts.clear()
    assert qeng.set_narrow_only(False)
    # #8: third-party SACK from K1ABC does NOT clear unicast DGRAM sent to W1AW; W1AW SACK DOES.
    qeng.send_datagram("W1AW", b"SRC", gear_id="G1", seq=202, rv=0, ack_req=True, max_retries=1, retry_timeout_sec=5.0)
    pd_item3 = qeng._pending_dgrams_tx.pop()
    qeng._pending_ack_dgrams[202] = _PendingAckDgram(
        frame=pd_item3.frame,
        gear_id="G1",
        carrier_hz=1500.0,
        retries_left=1,
        attempts=1,
        retry_timeout_sec=5.0,
        deadline=time.monotonic() + 5.0,
        created_at=time.monotonic(),
        ctx_dial_hz=14_115_200.0,
        ctx_ignore_busy=True,
        ctx_narrow=False,
    )
    def _send_rx_sack(sender: str, ack_seq: int) -> None:
        sf = L2Frame(
            ftype=FrameType.SACK,
            src=CallsignAddress.parse(sender),
            dst=me,
            seq=1,
            session_id=0,
            meta={"ack_seq": ack_seq, "ok": True, "sub_count": 1, "ack_bitmap": 1, "next_rv": 0, "rec_gear": "G1"},
        )
        txs = phy.encode_harq_burst(pack_l2_frame(sf), gear_id="G1", callsign=sender, seq_num=1, rv=0)
        qeng._handle_rx_packet(RxBurstPacket(samples=txs.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=7.0, carrier_hz=1500.0))
    _send_rx_sack("K1ABC", 202)
    assert 202 in qeng._pending_ack_dgrams and not qsy_ack_evts
    _send_rx_sack("W1AW", 202)
    assert 202 not in qeng._pending_ack_dgrams
    assert len(qsy_ack_evts) == 1 and qsy_ack_evts[0]["src"] == "W1AW" and qsy_ack_evts[0]["ok"] is True
    qsy_ack_evts.clear()
    # MYCALL SSID alias compatibility: DGRAM to K5CG-10 accepts SACK from base call K5CG.
    qeng.send_datagram("K5CG-10", b"PING ALIAS", gear_id="G1", seq=203, rv=0, ack_req=True, max_retries=1, retry_timeout_sec=5.0)
    qeng._pending_dgrams_tx.pop()
    _send_rx_sack("K5CG", 203)
    assert len(qsy_ack_evts) == 1 and qsy_ack_evts[0]["src"] == "K5CG" and qsy_ack_evts[0]["ok"] is True
    print("[PASS] v0.7 wire-freeze Python parity: G1H, Short-SACK 2 dB hysteresis & DGRAM retry/dedup")


def test_graceful_disconnect_flush_and_stale_sack_issue_154() -> None:
    """Issue #154 Python parity: graceful disconnect flushes small pending TX (e.g. Winlink FQ\\r)
    before sending DISCONNECT, bypasses flush for large bulk transfers, and re-sends DISCONNECT on stale SACK."""
    from open_hf_l2.frames import StreamID
    from open_hf_l2.link_engine import GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES

    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, tr_turnaround_sec=0.0))
    rig_a = hub.register("HB9AUR")
    rig_b = hub.register("HB9AK")
    eng_a = OpenHFLinkEngine("HB9AUR", rig_a, ack_timeout_sec=1.0, cw_id_enabled=False)
    eng_b = OpenHFLinkEngine("HB9AK", rig_b, ack_timeout_sec=1.0, cw_id_enabled=False)
    rx_b = bytearray()
    eng_b.on_stream_data = lambda _sid, _off, data, _fin: rx_b.extend(data)

    for e, peer in ((eng_a, "HB9AK"), (eng_b, "HB9AUR")):
        with e._lock:
            e.state = "CONNECTED"
            e.peer_addr = CallsignAddress.parse(peer)
            e.session_id = 0x1540
            e.control_gear = "G1"

    # 1. Small closing message ("FQ\r") + immediate disconnect(): must flush & get ACK before DISCONNECT.
    eng_a.send_stream_data(int(StreamID.WINLINK), b"FQ\r", fin=False, compressible=False)
    eng_a._run_tick()  # transmits DATA seq=S rv=0
    eng_a.disconnect()
    assert eng_a.state == "CONNECTED", "disconnect() with small unacked FQ\\r must flush first"
    assert eng_a._in_flight is not None
    assert eng_a._pending_graceful_disconnect_deadline is not None

    # HB9AK receives FQ\r and transmits positive SACK.
    eng_b._run_tick()
    assert bytes(rx_b) == b"FQ\r"

    # HB9AUR receives SACK -> flush finishes -> transmits DISCONNECT -> IDLE.
    eng_a._run_tick()
    assert eng_a.state == "IDLE"

    # HB9AK receives DISCONNECT -> IDLE cleanly.
    eng_b._run_tick()
    if eng_b.state == "DISCONNECTING":
        eng_b._run_tick()
    assert eng_b.state == "IDLE"

    # 1b. Calling disconnect() while "FQ\r" is still queued in tx_buf (before first tick) also flushes cleanly.
    rx_b.clear()
    for e, peer in ((eng_a, "HB9AK"), (eng_b, "HB9AUR")):
        with e._lock:
            e.state = "CONNECTED"
            e.peer_addr = CallsignAddress.parse(peer)
            e.session_id = 0x1541
            e.control_gear = "G1"
    eng_a.send_stream_data(int(StreamID.WINLINK), b"FQ\r", fin=False, compressible=False)
    eng_a.disconnect()  # before any tick: FQ\r is still in tx_buf!
    assert eng_a.state == "CONNECTED", "disconnect() with queued tx_buf FQ\\r must flush before DISCONNECT"
    eng_a._run_tick()  # transmits FQ\r
    eng_b._run_tick()  # decodes FQ\r and sends positive SACK
    assert bytes(rx_b) == b"FQ\r"
    eng_a._run_tick()  # receives SACK -> sends DISCONNECT -> IDLE
    assert eng_a.state == "IDLE"
    eng_b._run_tick()  # receives DISCONNECT -> IDLE
    if eng_b.state == "DISCONNECTING":
        eng_b._run_tick()
    assert eng_b.state == "IDLE"

    # 2. Large bulk transfer (> GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES) tears down immediately.
    with eng_a._lock:
        eng_a.state = "CONNECTED"
        eng_a.peer_addr = CallsignAddress.parse("HB9AK")
        eng_a.session_id = 0x1542
    eng_a.send_stream_data(2, b"X" * (GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES + 256), fin=False, compressible=False)
    eng_a.disconnect()
    assert eng_a.state == "DISCONNECTING"
    eng_a._run_tick()
    assert eng_a.state == "IDLE"

    # 3. Stale SACK from recently disconnected peer while IDLE re-queues DISCONNECT
    #    preserving the session alias SSID (`MYCALL HB9AUR HB9AUR-10`).
    eng_a.set_registered_callsigns(["HB9AUR", "HB9AUR-10"])
    phy = HARQPhyModem()
    stale_sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("HB9AK"),
        dst=CallsignAddress.parse("HB9AUR-10"),
        seq=200,
        session_id=0x1542,
        meta={"ack_seq": 55, "ok": False, "next_rv": 1, "rec_gear": "G1"},
    )
    tx_s = phy.encode_harq_burst(pack_l2_frame(stale_sack), gear_id="G1", callsign="HB9AK", seq_num=200, rv=0)
    eng_a._handle_rx_packet(RxBurstPacket(samples=tx_s.baseband_iq, is_baseband=True, fs_hz=19200.0, timestamp=time.monotonic(), carrier_hz=1500.0))
    disc_ctrl = [c for c in eng_a._pending_control_tx if c.frame.ftype == FrameType.DISCONNECT and c.frame.session_id == 0x1542]
    assert disc_ctrl and disc_ctrl[0].frame.src.format() == "HB9AUR-10"
    eng_a._pending_control_tx.clear()

    # 4. TX Hold and post-disconnect bulk writes must never stall graceful disconnect, and
    #    is_disconnecting() must stay true while flushing so Winlink hangup won't abort.
    with eng_a._lock:
        eng_a.state = "CONNECTED"
        eng_a.peer_addr = CallsignAddress.parse("HB9AK")
        eng_a.session_id = 0x1545
    eng_a.send_stream_data(int(StreamID.WINLINK), b"FQ\r", fin=False, compressible=False)
    eng_a.disconnect()
    assert eng_a.is_disconnecting(), "is_disconnecting() must be True while flushing FQ\\r"
    eng_a.send_stream_data(2, b"X" * (GRACEFUL_DISCONNECT_MAX_FLUSH_BYTES + 256), fin=False, compressible=False)
    eng_a._run_tick()
    assert eng_a.state == "IDLE"

    with eng_a._lock:
        eng_a.state = "CONNECTED"
        eng_a.peer_addr = CallsignAddress.parse("HB9AK")
        eng_a.session_id = 0x1546
    eng_a.set_tx_hold(True)
    eng_a.send_stream_data(int(StreamID.WINLINK), b"FQ\r", fin=False, compressible=False)
    eng_a.disconnect()
    assert eng_a.state == "DISCONNECTING"
    eng_a.set_tx_hold(False)
    eng_a._run_tick()
    assert eng_a.state == "IDLE"
    print("[PASS] Issue #154 Python parity: graceful DISCONNECT TX flush, bulk/tx_hold bypass & multi-SSID stale-SACK re-DISCONNECT")


if __name__ == "__main__":
    test_wide_acm_n1_bridge_and_no_narrow_fallback()
    test_loss_cascade_skips_n1_bridge()
    test_asymmetric_sack_n1_reply_data_yield_and_retry_separation()
    test_connect_handshake_advertises_wide_n1_bridge()
    test_narrow_500hz_fast_acm_and_adaptive_sack_stepdown()
    test_narrow_500hz_phase_b_short_sack_gears_and_compat()
    test_k5po_l2_hdr_only_reack_g2_sack_and_connected_busy_hold()
    test_v07_wire_freeze_g1h_short_sack_hysteresis_and_dgram_retry()
    test_graceful_disconnect_flush_and_stale_sack_issue_154()
    print("[PASS] All skywave ACM & collision fixes passed!")
