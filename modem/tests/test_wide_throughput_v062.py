"""Regression tests for v0.6.2 wide-mode throughput, steady ACM, FAST_TURN, and rig turnaround parity."""

from __future__ import annotations

import socket
import sys
import threading
from pathlib import Path

_REPO = Path(__file__).resolve().parents[2]
for _p in (_REPO / "modem", _REPO / "bench", _REPO / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_bench.framing import BurstHeader  # noqa: E402
from open_hf_l2.acm import ACMController, ALL_GEARS_BY_ID  # noqa: E402
from open_hf_l2.frames import FLAG_FAST_TURN, FrameType, L2Frame  # noqa: E402
from open_hf_l2.link_engine import CAP_FAST_TURN, OpenHFLinkEngine, _peer_caps_with_flags  # noqa: E402
from open_hf_l2.phy_bridge import HARQRxResult  # noqa: E402
from open_hf_l2.rig_io import PttWatchdog, RigctldPtt, VoxPtt  # noqa: E402


def test_python_steady_acm_matches_rust() -> None:
    assert ALL_GEARS_BY_ID["G5"].net_bps == 6750

    acm_rec = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    # Steady groundwave +17.0 dB SNR / -16.8 dB EVM: fading caps at G4, steady unlocks G5
    assert acm_rec.recommend_gear_for_snr(17.0, -16.8, delay_spread_ms=0.15, doppler_coherence=0.996, steady_channel=False) == "G4"
    assert acm_rec.recommend_gear_for_snr(17.0, -16.8, delay_spread_ms=0.15, doppler_coherence=0.996, steady_channel=True) == "G5"
    # G6/G7 PA-compression EVM guard remains strict even on steady channels
    assert acm_rec.recommend_gear_for_snr(25.0, -20.0, delay_spread_ms=0.10, doppler_coherence=0.999, steady_channel=True) == "G5"

    # apply_conn_ack_feedback: clean link jumps directly; G1-probe G7 caps to G6 unless proven
    acm_cap = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    assert acm_cap.apply_conn_ack_feedback(25.0, -24.0, "G7") == "G6"
    acm_g7 = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    assert acm_g7.apply_conn_ack_feedback(26.5, -25.5, "G7") == "G7"
    acm_fade = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    assert acm_fade.apply_conn_ack_feedback(22.0, -17.0, "G6") == "G4"

    # Adaptive steady burst expansion + retry snap-back + 1-ACK steady upshift
    acm = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7", narrow_only=False)
    assert acm.effective_max_subframes(False) == 4
    assert acm.apply_conn_ack_feedback(17.5, -17.0, "G4") == "G4"
    assert acm.effective_max_subframes(False) == 8
    assert acm.effective_max_subframes(True) == 5
    assert acm.update_from_feedback(17.6, -17.1, "G5", acked=True, rv_used=0) == "G5"
    assert acm.effective_max_subframes(False) == 9
    assert acm.update_from_feedback(17.0, -16.5, "G5", acked=True, rv_used=1) == "G5"
    assert acm.clean_rv0_streak == 0
    assert acm.effective_max_subframes(False) == 5


def test_python_steady_classifier_and_fast_turn_flag() -> None:
    hdr = BurstHeader(
        gear_id="G4",
        narrow_mode=False,
        n_payload_blocks=30,
        payload_len=1000,
        callsign="HB9AUR",
        seq_num=1,
        version=2,
        rv=0,
        is_beacon=False,
    )
    rx = HARQRxResult(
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
        est_snr_db=17.0,
        evm_db=-16.5,
        delay_spread_ms=0.20,
        doppler_coherence=0.995,
        est_doppler_hz=0.25,
        ch_h_profile_db=[-2.0, -1.0, -0.5, -0.2, 0.0, 0.2, 0.1, -0.1, 0.0, 0.3, 0.1, -0.2, -0.5, -1.0, -1.5, -2.5],
        blanked_fraction=0.0,
        cw_notched_bins=0,
    )
    assert not OpenHFLinkEngine._is_wide_channel_steady(rx, 1, 0.4, 0.0)
    assert OpenHFLinkEngine._is_wide_channel_steady(rx, 2, 0.4, 0.0)
    # Missing/short passband profile must fail closed (Grok M3)
    saved_prof = rx.ch_h_profile_db
    rx.ch_h_profile_db = None
    assert not OpenHFLinkEngine._is_wide_channel_steady(rx, 3, 0.4, 0.0)
    rx.ch_h_profile_db = []
    assert not OpenHFLinkEngine._is_wide_channel_steady(rx, 3, 0.4, 0.0)
    rx.ch_h_profile_db = saved_prof
    rx.cw_notched_bins = 1
    assert not OpenHFLinkEngine._is_wide_channel_steady(rx, 2, 0.4, 0.0)
    rx.cw_notched_bins = 0
    assert not OpenHFLinkEngine._is_wide_channel_steady(rx, 2, 1.5, 0.0)

    from open_hf_l2.callsign import CallsignAddress

    f = L2Frame(
        ftype=FrameType.CONN_ACK,
        src=CallsignAddress.parse("HB9AUR"),
        dst=CallsignAddress.parse("NT7S"),
        flags=FLAG_FAST_TURN,
    )
    assert CAP_FAST_TURN in _peer_caps_with_flags(f)


def test_python_vox_flag_and_rigctld_persistent_ptt_socket() -> None:
    vox = VoxPtt()
    assert vox.is_vox is True
    wd = PttWatchdog(vox, max_tx_sec=5.0)
    assert wd.is_vox is True
    wd.close()

    srv_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv_sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv_sock.bind(("127.0.0.1", 0))
    srv_sock.listen(4)
    port = srv_sock.getsockname()[1]
    accepts = [0]

    def _serve() -> None:
        for _ in range(2):
            conn, _ = srv_sock.accept()
            accepts[0] += 1
            with conn:
                for cmd_idx in range(2):
                    line = conn.recv(64)
                    if not line:
                        break
                    if cmd_idx == 0:
                        # Split TCP reply across two sends to verify newline framing!
                        conn.sendall(b"RPRT")
                        import time
                        time.sleep(0.005)
                        conn.sendall(b" 0\n")
                    else:
                        conn.sendall(b"RPRT 0\n")

    th = threading.Thread(target=_serve, daemon=True)
    th.start()
    try:
        rig = RigctldPtt("127.0.0.1", port, timeout=1.5)
        assert rig.is_vox is False
        assert rig.set_ptt(True) is True
        assert rig.set_ptt(False) is True
        assert accepts[0] == 1, f"expected persistent socket reuse, got {accepts[0]} accepts"
        # Next cycle reconnects cleanly once after server closed the first socket
        assert rig.set_ptt(True) is True
        assert rig.set_ptt(False) is True
        assert accepts[0] == 2, f"expected transparent reconnect, got {accepts[0]} accepts"
        rig.close()
    finally:
        th.join(timeout=2.0)
        srv_sock.close()


if __name__ == "__main__":
    test_python_steady_acm_matches_rust()
    test_python_steady_classifier_and_fast_turn_flag()
    test_python_vox_flag_and_rigctld_persistent_ptt_socket()
    print("ALL v0.6.2 PYTHON PARITY TESTS PASSED!")
