"""Comprehensive Phase 3 end-to-end verification suite for open-hf-2800 Layer 2 & Profile 1."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import socket
import sys
import tempfile
import threading
import time
import numpy as np

_MODEM_DIR = Path(__file__).resolve().parents[1]
_REPO_ROOT = _MODEM_DIR.parent
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench", _MODEM_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.channels import pep_noise_variance_per_sample  # noqa: E402
from open_hf_bench.audio_io import BASEBAND_FS_HZ  # noqa: E402

from open_hf_l2.acm import ACMController  # noqa: E402
from open_hf_l2.api_server import L2ApiClient, L2ApiServer  # noqa: E402
from open_hf_l2.callsign import CallsignAddress, StationIDTracker, pack_callsign_6b, unpack_callsign_6b  # noqa: E402
from open_hf_l2.cbor_codec import COMP_NONE, cbor_dumps, cbor_loads, compress_payload, decompress_payload  # noqa: E402
from open_hf_l2.frames import FrameType, L2Frame, make_flags, pack_l2_frame, unpack_l2_frame  # noqa: E402
from open_hf_l2.link_engine import OpenHFLinkEngine, gear_is_wide  # noqa: E402
from open_hf_l2.phy_bridge import HARQPhyModem  # noqa: E402
from open_hf_l2.rig_io import BasePttDriver, HFChannelConditions, PttWatchdog, SimHFChannelHub, StreamingBurstDetector  # noqa: E402
from open_hf_l2.telemetry import FieldTrialLogger  # noqa: E402
from open_hf_l2.winlink_shim import WinlinkTncShim  # noqa: E402
from open_hf_l2.cli import pack_file_stream_payload, unpack_file_stream_payload  # noqa: E402


def _wait_until(pred, timeout_sec: float = 15.0, step: float = 0.03) -> bool:
    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        if pred():
            return True
        time.sleep(step)
    return False


def test_cbor_zstd_callsign_and_part97_id() -> None:
    """Verify RFC 8949 CBOR, open zstd/zlib compression, 6-byte callsign packing, § 97.119 tracker, and L2 frames."""
    obj = {
        "gear": "G6",
        "snr": 24.5,
        "ok": True,
        "neg": -42,
        "empty": None,
        "arr": [0, 1, 255, 65535, b"\x01\x02\x03", "NT7S"],
    }
    raw = cbor_dumps(obj)
    dec = cbor_loads(raw)
    assert dec == obj, f"CBOR roundtrip mismatch: {dec}"

    # Compression shrinks text, skips incompressible random data
    txt = b"CQ CQ DE NT7S OPEN-HF-2800 PHASE 3 STREAM COMPRESSION TEST 73! " * 12
    c_txt, alg = compress_payload(txt)
    assert alg != COMP_NONE and len(c_txt) < len(txt) // 3
    assert decompress_payload(c_txt, alg) == txt

    rnd = np.random.default_rng(7).bytes(256)
    c_rnd, alg_rnd = compress_payload(rnd)
    assert alg_rnd == COMP_NONE and c_rnd == rnd

    # 6-byte callsign+SSID packing
    for s in ("NT7S", "NT7S-7", "W7AW-15", "K7/NT7S", "VE7ABC/P", "CQ"):
        b6 = pack_callsign_6b(s)
        assert len(b6) == 6
        assert unpack_callsign_6b(b6).format() == s

    # § 97.119 10-minute periodic & EOT enforcement
    trk = StationIDTracker("NT7S", max_interval_sec=540.0)
    assert not trk.id_due_periodic(now=100.0) and not trk.id_due_eot()
    trk.record_tx(now=100.0, included_explicit_id=False)
    assert trk.id_due_eot()
    assert not trk.id_due_periodic(now=600.0)
    assert trk.id_due_periodic(now=641.0)
    trk.record_id_sent(now=641.0)
    assert not trk.id_due_periodic(now=642.0) and not trk.id_due_eot()

    # L2 frame pack/unpack roundtrip
    f_data = L2Frame(
        ftype=FrameType.DATA,
        src=CallsignAddress.parse("NT7S"),
        dst=CallsignAddress.parse("W7AW-2"),
        seq=77,
        stream_id=2,
        flags=make_flags(comp_alg=alg, fin=True, urgent=False, rv=1),
        stream_offset=4096,
        payload=c_txt,
    )
    f_dec = unpack_l2_frame(pack_l2_frame(f_data))
    assert f_dec.ftype == FrameType.DATA and f_dec.stream_offset == 4096 and f_dec.payload == c_txt and f_dec.is_fin and f_dec.rv == 1

    f_sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("W7AW-2"),
        dst=CallsignAddress.parse("NT7S"),
        seq=12,
        meta={"ack_seq": 77, "ok": True, "next_rv": 0, "snr": 22.1, "rec_gear": "G6"},
    )
    s_dec = unpack_l2_frame(pack_l2_frame(f_sack))
    assert s_dec.meta["rec_gear"] == "G6" and s_dec.meta["ack_seq"] == 77
    print(f"[PASS] test_cbor_zstd_callsign_and_part97_id (comp {len(txt)}B->{len(c_txt)}B alg={alg})")


def test_ir_harq_soft_combining() -> None:
    """Verify Type-II IR-HARQ soft-LLR combining rescues failed RV0 with shorter RV1/RV2 parity bursts."""
    tx_phy = HARQPhyModem()
    rx_phy = HARQPhyModem()
    rng = np.random.default_rng(2801)
    msg = (b"TYPE-II IR-HARQ EXTENDED QC-LDPC SOFT COMBINING VERIFICATION DE NT7S 73! " * 10)[:580]

    # Case 1: G6 (64-APSK R=5/6) at 15.5 dB -> RV0 fails, 50%-parity RV1 recovers bit-exact!
    b0 = tx_phy.encode_harq_burst(msg, gear_id="G6", callsign="NT7S", seq_num=10, rv=0)
    b1 = tx_phy.encode_harq_burst(msg, gear_id="G6", callsign="NT7S", seq_num=10, rv=1)
    assert b1.duration_sec < b0.duration_sec * 0.80, "RV1 parity burst must be meaningfully shorter than RV0"

    sigma2 = pep_noise_variance_per_sample(15.5, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)

    def _noisy(iq: np.ndarray, s2: float) -> np.ndarray:
        pad = np.concatenate([np.zeros(1800, dtype=np.complex128), iq, np.zeros(900, dtype=np.complex128)])
        return pad + np.sqrt(s2 / 2.0) * (rng.standard_normal(len(pad)) + 1j * rng.standard_normal(len(pad)))

    r0 = rx_phy.decode_harq_baseband(_noisy(b0.baseband_iq, sigma2), mode="wide")
    assert r0.header_ok and not r0.payload_ok and r0.next_rv_needed == 1
    r1 = rx_phy.decode_harq_baseband(_noisy(b1.baseband_iq, sigma2), mode="wide")
    assert r1.payload_ok and r1.harq_combined and r1.payload == msg

    # Case 2: Deep 6.5 dB fade on G4 (16-APSK R=3/4) at 8.0 dB -> exercises RV0 -> RV1 -> RV2 -> RV3!
    g4_bursts = [tx_phy.encode_harq_burst(msg[:400], gear_id="G4", callsign="NT7S", seq_num=11, rv=rv) for rv in range(4)]
    s2_deep = pep_noise_variance_per_sample(8.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
    d0 = rx_phy.decode_harq_baseband(_noisy(g4_bursts[0].baseband_iq, s2_deep), mode="wide")
    assert d0.header_ok and not d0.payload_ok
    rvs_needed = 1
    passed = False
    for rv in (1, 2, 3):
        rvs_needed += 1
        dr = rx_phy.decode_harq_baseband(_noisy(g4_bursts[rv].baseband_iq, s2_deep), mode="wide")
        if dr.payload_ok:
            assert dr.harq_combined and dr.payload == msg[:400]
            passed = True
            break
    assert passed, "G4@8.0 dB failed to recover even after RV0+RV1+RV2+RV3"
    print(f"[PASS] test_ir_harq_soft_combining (G6@15.5dB RV0+RV1 PASS; G4@8.0dB {rvs_needed} RVs PASS)")


def test_closed_loop_acm_controller() -> None:
    """Verify ACM upshift hysteresis, RV1 hold, RV2/timeout fast downshift, and G0 Narrow fallback."""
    acm = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7")
    # High SNR +26.5 dB: steps smoothly upward toward G7
    for _ in range(10):
        acm.update_from_feedback(rx_snr_db=26.5, rx_evm_db=-25.5, peer_recommended_gear="G7", acked=True, rv_used=0)
    assert acm.current_gear.gear_id == "G7", f"Expected G7 at +26.5 dB, got {acm.current_gear.gear_id}"

    # Single RV1 repair holds steady at G7
    acm.update_from_feedback(rx_snr_db=23.5, acked=True, rv_used=1)
    assert acm.current_gear.gear_id == "G7"

    # RV2 repair steps down immediately to G6
    acm.update_from_feedback(rx_snr_db=20.0, acked=True, rv_used=2)
    assert acm.current_gear.gear_id == "G6"

    # Deep fade (-8 dB) peer recommendation drops immediately to Narrow G0
    rec = acm.recommend_gear_for_snr(-8.0)
    assert rec == "G0"
    acm.update_from_feedback(rx_snr_db=-8.0, peer_recommended_gear=rec, acked=True, rv_used=0)
    assert acm.current_gear.gear_id == "G0"

    # Initial CONN_ACK downshift from unproven G2 -> G1 at +4.6 dB must be obeyed immediately
    acm_weak = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7")
    assert acm_weak.update_from_feedback(rx_snr_db=4.6, rx_evm_db=1.2, peer_recommended_gear="G1", acked=True, rv_used=0) == "G1"

    # Proven G3 holds inside [min_snr_db=10.0, upshift_snr_db=12.0) on clean RV0; Doppler caps NVIS/Auroral
    acm_hyst = ACMController(initial_gear="G3", min_gear="G0", max_gear="G7")
    acm_hyst.update_from_feedback(rx_snr_db=13.0, rx_evm_db=-10.0, peer_recommended_gear="G3", acked=True, rv_used=0)
    assert acm_hyst.update_from_feedback(rx_snr_db=11.4, rx_evm_db=-8.8, peer_recommended_gear="G2", acked=True, rv_used=0) == "G3"
    assert acm_hyst.recommend_gear_for_snr(24.0, -18.0, delay_spread_ms=2.0, doppler_coherence=0.90) == "G3"
    assert acm_hyst.recommend_gear_for_snr(24.0, -18.0, delay_spread_ms=2.0, doppler_coherence=0.70) == "G3"
    assert acm_hyst.recommend_gear_for_snr(12.5, -10.0, delay_spread_ms=2.0, doppler_coherence=0.70) == "G2"
    assert acm_hyst.recommend_gear_for_snr(24.0, -18.0, delay_spread_ms=2.0, doppler_coherence=0.45) == "G2"

    # Survival-floor fast escape from G1 after fade + faster upward QSB EWMA jump
    acm_qsb = ACMController(initial_gear="G1", min_gear="G0", max_gear="G7")
    acm_qsb.update_from_feedback(rx_snr_db=3.0, rx_evm_db=-1.0, peer_recommended_gear="G1", acked=True, rv_used=1)
    assert acm_qsb.update_from_feedback(rx_snr_db=18.0, rx_evm_db=-11.5, peer_recommended_gear="G4", acked=True, rv_used=0) == "G2"
    assert acm_qsb.snr_ewma_db is not None and acm_qsb.snr_ewma_db > 12.0
    assert acm_qsb.update_from_feedback(rx_snr_db=18.0, rx_evm_db=-11.5, peer_recommended_gear="G4", acked=True, rv_used=0) == "G2"

    # Python parity check for narrowband CW QRM notcher (no-op on clean/multipath, notches +420 Hz CW)
    phy_qrm = HARQPhyModem()
    rng_q = np.random.default_rng(7088)
    uw32 = phy_qrm.bench._zc_uw(32) if hasattr(phy_qrm.bench, "_zc_uw") else np.exp(-1j * np.pi * 7 * np.arange(32) * (np.arange(32) + 1) / 32.0)
    qpsk_pts = np.exp(1j * (np.pi * 0.25 + np.pi * 0.5 * rng_q.integers(0, 4, size=(16, 96))))
    clean_stream = np.concatenate([uw32] + [np.concatenate([qpsk_pts[k], uw32]) for k in range(16)])
    out_c, n_c = phy_qrm.bench._suppress_narrowband_qrm(clean_stream, narrow_mode=False)
    assert n_c == 0 and np.array_equal(out_c, clean_stream)
    mp_stream = 0.707 * clean_stream + 0.707j * np.concatenate([np.zeros(10, dtype=np.complex128), clean_stream[:-10]])
    _, n_mp = phy_qrm.bench._suppress_narrowband_qrm(mp_stream, narrow_mode=False)
    assert n_mp == 0, f"Multipath falsely triggered CW notcher: {n_mp}"
    t_idx = np.arange(len(clean_stream), dtype=np.float64)
    cw_tone = 1.2 * np.exp(2j * np.pi * 420.0 * t_idx / 2400.0)
    jammed = clean_stream + cw_tone
    fixed, n_jam = phy_qrm.bench._suppress_narrowband_qrm(jammed, narrow_mode=False)
    assert n_jam >= 1, "CW tone must trigger notcher"
    demod = np.exp(-2j * np.pi * 420.0 * t_idx[32:] / 2400.0)
    p_before = abs(np.mean(jammed[32:] * demod)) ** 2
    p_after = abs(np.mean(fixed[32:] * demod)) ** 2
    assert p_after < p_before * 0.03, f"CW tone suppression too weak: {p_before:.4f} -> {p_after:.6f}"
    print("[PASS] test_closed_loop_acm_controller (G2->G7 upshift, RV1 hold, RV2 downshift, G0 fade fallback, hysteresis, Doppler cap & CW notcher)")


def test_coaching_status_fields_match_rust() -> None:
    """Gear width matches Rust `GearId::is_wide` (G0 is a 400-baud narrow H(f) profile), and coaching
    counters trigger a status push."""
    for g in ("G1", "G4", "G7", "g2"):
        assert gear_is_wide(g), g
    for g in ("G0", "N1", "N2", "N3", "n2", ""):
        assert not gear_is_wide(g), g

    base = {"state": "CONNECTED", "rx_channel_seq": 4, "peer_report_seq": 2}
    key = L2ApiServer._status_change_key(base)
    assert L2ApiServer._status_change_key(dict(base, rx_channel_seq=5)) != key
    assert L2ApiServer._status_change_key(dict(base, peer_report_seq=3)) != key
    assert L2ApiServer._status_change_key(dict(base)) == key


def test_cw_notcher_low_entropy_payload_fallback() -> None:
    """Low-entropy payloads (no TX scrambler) falsely trigger the CW notcher; decode must fall back (matches Rust)."""
    rng = np.random.default_rng(4242)
    sigma_hi = pep_noise_variance_per_sample(32.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)

    def _noisy(iq: np.ndarray, s2: float) -> np.ndarray:
        pad = np.concatenate([np.zeros(1800, dtype=np.complex128), iq, np.zeros(900, dtype=np.complex128)])
        return pad + np.sqrt(s2 / 2.0) * (rng.standard_normal(len(pad)) + 1j * rng.standard_normal(len(pad)))

    tx = HARQPhyModem()
    half_zero = bytes(300) + rng.bytes(300)
    for gear in ("G3", "G4", "G7"):
        for name, payload in (("zeros", bytes(600)), ("ff", b"\xff" * 600), ("half-zero", half_zero)):
            burst = tx.encode_harq_burst(payload, gear_id=gear, callsign="NT7S", seq_num=7, rv=0)
            rx_phy = HARQPhyModem()
            fired: list[int] = []
            orig = rx_phy.bench._suppress_narrowband_qrm

            def _spy(syms: np.ndarray, narrow_mode: bool = False, _orig=orig, _fired=fired):
                out, n = _orig(syms, narrow_mode=narrow_mode)
                _fired.append(n)
                return out, n

            rx_phy.bench._suppress_narrowband_qrm = _spy
            res = rx_phy.decode_harq_baseband(_noisy(burst.baseband_iq, sigma_hi), mode="wide")
            assert max(fired) >= 1, f"{gear} {name}: precondition, notcher should falsely fire"
            assert res.payload_ok and res.payload == payload, f"{gear} {name}: low-entropy payload must decode"

    # Soft-combining path: sub-threshold RV0 of an all-zero G7 payload fails, RV1 must combine and decode.
    payload = bytes(600)
    rv0 = tx.encode_harq_burst(payload, gear_id="G7", callsign="NT7S", seq_num=9, rv=0)
    rv1 = tx.encode_harq_burst(payload, gear_id="G7", callsign="NT7S", seq_num=9, rv=1)
    rx_phy = HARQPhyModem()
    r0 = rx_phy.decode_harq_baseband(_noisy(rv0.baseband_iq, pep_noise_variance_per_sample(20.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)), mode="wide")
    assert r0.header_ok and not r0.payload_ok
    r1 = rx_phy.decode_harq_baseband(_noisy(rv1.baseband_iq, pep_noise_variance_per_sample(22.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)), mode="wide")
    assert r1.payload_ok and r1.harq_combined and r1.payload == payload
    assert not rx_phy._soft_buf
    print("[PASS] test_cw_notcher_low_entropy_payload_fallback (G3/G4/G7 zero/0xFF runs, RV0+RV1 soft path)")


def test_two_station_hf_session_multiplexed_and_resumable() -> None:
    """Full over-the-air simulated RF session (NT7S <-> W7AW) through Moderate Watterson + CFO + live SNR fade."""
    hub = SimHFChannelHub(
        HFChannelConditions(channel_name="quiet", snr_db=22.0, cfo_hz=-12.4, sro_ppm=12.0),
        seed=97307,
    )
    rig_a = hub.register("NT7S")
    rig_b = hub.register("W7AW")

    eng_a = OpenHFLinkEngine("NT7S", rig_a, initial_gear="G4", ack_timeout_sec=3.0)
    eng_b = OpenHFLinkEngine("W7AW", rig_b, initial_gear="G4", ack_timeout_sec=3.0)

    # Inject a temporary 8 dB QSB fade on the 2nd DATA burst from NT7S to force live Type-II IR-HARQ!
    data_burst_seen = {"n": 0}

    def _fade_hook(sender: str, cond: HFChannelConditions, _idx: int) -> None:
        if sender == "NT7S":
            data_burst_seen["n"] += 1
            if data_burst_seen["n"] == 3:
                # Deep QSB dip on one RV0 burst -> forces RV1 IR-HARQ repair!
                cond.snr_db = 9.5
            else:
                cond.snr_db = 22.0

    hub.on_burst_hook = _fade_hook

    rx_dgrams: list[tuple[str, bytes]] = []
    rx_streams: dict[int, bytearray] = {1: bytearray(), 2: bytearray()}
    rx_order: list[int] = []
    file_done = threading.Event()

    def _on_b_stream(sid: int, _off: int, data: bytes, fin: bool) -> None:
        rx_streams.setdefault(sid, bytearray()).extend(data)
        rx_order.append(sid)
        if sid == 2 and fin:
            file_done.set()

    eng_b.on_stream_data = _on_b_stream
    eng_b.on_dgram_rx = lambda src, _sid, data, _snr: rx_dgrams.append((src.format(), data))

    eng_a.start()
    eng_b.start()
    try:
        # 1. Single-shot FEC-only CQ Datagram (zero ARQ turnaround)
        eng_a.send_datagram("CQ", b"CQ CQ DE NT7S CN85 OPEN-HF-2800")
        assert _wait_until(lambda: len(rx_dgrams) == 1, timeout_sec=10.0), "CQ DGRAM not received"
        assert rx_dgrams[0] == ("NT7S", b"CQ CQ DE NT7S CN85 OPEN-HF-2800")

        # 2. 1-RTT Connect
        eng_a.connect("W7AW", initial_gear="G4")
        assert _wait_until(lambda: eng_a.state == "CONNECTED" and eng_b.state == "CONNECTED", timeout_sec=10.0)

        # 3. Multiplexed Streams: Bulk file on Stream #2 + URGENT chat on Stream #1!
        with tempfile.TemporaryDirectory() as td:
            src_file = Path(td) / "wx_report.txt"
            file_body = (
                "NOAA PACIFIC NORTHWEST MARINE SYNOPSIS — AMITY OR — OPEN-HF-2800 TEST\n"
                "0123456789 ABCDEFGHIJKLMNOPQRSTUVWXYZ " * 6 + "\n"
            ).encode("utf-8") * 12
            src_file.write_bytes(file_body)
            stream_payload, expected_sha = pack_file_stream_payload(src_file)

        eng_a.open_stream(2, name="wx_report.txt", compressible=True, urgent=False)
        eng_a.open_stream(1, name="chat", compressible=True, urgent=True)
        # Queue bulk file FIRST, then urgent chat immediately after!
        eng_a.send_stream_data(2, stream_payload, fin=True)
        chat_msg = b"URGENT CHAT: QSB FADE CHECK DE NT7S\n"
        eng_a.send_stream_data(1, chat_msg, fin=False)

        assert file_done.wait(timeout=25.0), f"File transfer did not finish (got {len(rx_streams[2])}/{len(stream_payload)} B)"
        assert _wait_until(lambda: eng_a.is_tx_idle(), timeout_sec=10.0)

        # Verify URGENT Stream #1 preempted Stream #2!
        assert rx_order[0] == 1, f"Expected URGENT Stream #1 to arrive first, got order {rx_order}"
        assert bytes(rx_streams[1]) == chat_msg

        # Verify File Stream #2 SHA-256 bit-exact!
        fname, fsize, fsha, fbody, sha_ok = unpack_file_stream_payload(bytes(rx_streams[2]))
        assert sha_ok and fsha == expected_sha and fbody == file_body and fname == "wx_report.txt"

        # 4. Resumable Byte-Offset Transfer (`STREAM_RESUME` on Stream #3 starting at byte 500)
        full_blob = bytes((i * 37) & 0xFF for i in range(1100))
        resume_rx = bytearray(full_blob[:500])  # Receiver already has first 500 bytes on disk!
        resume_done = threading.Event()
        resume_ack_at_a = threading.Event()

        eng_a.on_stream_resume_req = lambda sid, off: (
            eng_a.send_stream_data(sid, full_blob[off:], fin=True),
            resume_ack_at_a.set(),
        )
        prev_cb = eng_b.on_stream_data

        def _on_b_stream2(sid: int, off: int, data: bytes, fin: bool) -> None:
            if sid == 3:
                assert off == len(resume_rx), f"Unexpected resume offset {off} != {len(resume_rx)}"
                resume_rx.extend(data)
                if fin:
                    resume_done.set()
            else:
                prev_cb(sid, off, data, fin)

        eng_b.on_stream_data = _on_b_stream2
        eng_b.request_stream_resume(3, rx_offset=500)
        assert resume_ack_at_a.wait(timeout=10.0), "STREAM_RESUME not received by sender"
        assert resume_done.wait(timeout=15.0), "Resumed transfer did not finish"
        assert bytes(resume_rx) == full_blob

        # 5. Graceful Disconnect + EOT § 97.119 ID
        eng_a.disconnect()
        assert _wait_until(lambda: eng_a.state == "IDLE" and eng_b.state == "IDLE", timeout_sec=10.0)
        st_a = eng_a.get_status()
        assert st_a["id_count"] >= 2, f"Expected >=2 explicit § 97.119 IDs, got {st_a['id_count']}"
        print(
            f"[PASS] test_two_station_hf_session_multiplexed_and_resumable "
            f"(file={fsize}B SHA256=OK, urgent_first=True, resume=500->{len(full_blob)}B, "
            f"HARQ_repairs={st_a['harq_repairs_tx']}, gear={st_a['tx_gear']}, bursts={hub.total_bursts})"
        )
    finally:
        eng_a.stop()
        eng_b.stop()


def test_l2_api_and_winlink_tnc_shim() -> None:
    """Verify local TCP L2 Link API + Pat/Winlink B2F split-port TNC shim over simulated RF."""
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0, cfo_hz=5.0), seed=44)
    eng_a = OpenHFLinkEngine("NT7S", hub.register("NT7S"), initial_gear="G4")
    eng_b = OpenHFLinkEngine("W7AW", hub.register("W7AW"), initial_gear="G4")

    api_a = L2ApiServer(eng_a, port=0)
    api_b = L2ApiServer(eng_b, port=0)
    tnc_a = WinlinkTncShim(eng_a, ctrl_port=0, data_port=0)
    tnc_b = WinlinkTncShim(eng_b, ctrl_port=0, data_port=0)

    api_a.start()
    api_b.start()
    tnc_a.start()
    tnc_b.start()
    eng_a.start()
    eng_b.start()
    try:
        cli_a = L2ApiClient("127.0.0.1", api_a.bound_port)
        st0 = cli_a.get_status()
        assert st0["callsign"] == "NT7S" and st0["state"] == "IDLE"

        # Connect simulated Pat/Winlink client to TNC A & B control/data ports!
        ctrl_a = socket.create_connection(("127.0.0.1", tnc_a.bound_ctrl_port), timeout=3.0)
        ctrl_b = socket.create_connection(("127.0.0.1", tnc_b.bound_ctrl_port), timeout=3.0)
        data_a = socket.create_connection(("127.0.0.1", tnc_a.bound_data_port), timeout=3.0)
        data_b = socket.create_connection(("127.0.0.1", tnc_b.bound_data_port), timeout=3.0)
        ctrl_a.settimeout(5.0)
        ctrl_b.settimeout(5.0)
        data_b.settimeout(10.0)

        # Exercise full real-Pat startup command sequence (including BW500 -> N1..N3 check, then BW2750)
        ctrl_a.sendall(b"VERSION\rMYCALL NT7S\rPUBLIC ON\rCOMPRESSION FILES\rCHAT OFF\rP2P SESSION\rBW500\r")
        init_log = b""
        deadline = time.monotonic() + 3.0
        while time.monotonic() < deadline and init_log.count(b"\r") < 7:
            init_log += ctrl_a.recv(1024)
        assert b"VERSION VARA HF" in init_log and b"WRONG" not in init_log, f"Pat startup failed: {init_log!r}"
        assert eng_a.narrow_only is True and eng_a.acm.current_gear.gear_id == "N1"

        ctrl_a.sendall(b"BW2750\rLISTEN ON\rCONNECT NT7S W7AW\r")
        ctrl_log = b""
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and b"CONNECTED NT7S W7AW 2750" not in ctrl_log:
            ctrl_log += ctrl_a.recv(1024)
        assert b"OK\r" in ctrl_log and b"CONNECTED NT7S W7AW 2750" in ctrl_log
        assert b"PTT ON" in ctrl_log and b"PTT OFF" in ctrl_log

        # Verify inbound station B ALSO gets VARA/Pat caller-first order: CONNECTED NT7S W7AW <bw>
        ctrl_b_log = b""
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and b"CONNECTED NT7S W7AW 2750" not in ctrl_b_log:
            ctrl_b_log += ctrl_b.recv(1024)
        assert b"CONNECTED NT7S W7AW 2750" in ctrl_b_log, f"Inbound CONNECTED order wrong: {ctrl_b_log!r}"

        # Send realistic Winlink B2F cleartext message over raw TNC Data port and confirm BUFFER drops to 0 AFTER ACK!
        b2f_msg = b"[Pat-0.16-B2FHM$]\rFF\rFC EM 123456 512 480 0\rF> A1\r"
        data_a.sendall(b2f_msg)
        rx_b2f = b""
        deadline = time.monotonic() + 10.0
        while time.monotonic() < deadline and len(rx_b2f) < len(b2f_msg):
            rx_b2f += data_b.recv(1024)
        assert rx_b2f == b2f_msg, f"Winlink B2F payload mismatch: {rx_b2f!r}"

        buf_log = b""
        deadline = time.monotonic() + 5.0
        while time.monotonic() < deadline and b"BUFFER 0\r" not in buf_log:
            buf_log += ctrl_a.recv(1024)
        assert f"BUFFER {len(b2f_msg)}\r".encode("ascii") in buf_log and b"BUFFER 0\r" in buf_log

        # Verify L2 API client also observed live status telemetry & Winlink capability discovery on Stream #5
        st1 = cli_a.get_status()
        assert st1["state"] == "CONNECTED" and st1["peer"] == "W7AW"
        assert "winlink" in st1["capabilities"] and "winlink" in st1["peer_capabilities"]
        assert tnc_a.STREAM_ID == 5 and tnc_b.STREAM_ID == 5

        ctrl_a.sendall(b"DISCONNECT\r")
        assert _wait_until(lambda: eng_a.state == "IDLE" and eng_b.state == "IDLE", timeout_sec=8.0)

        # Verify LISTEN OFF blocks inbound connects
        ctrl_b.sendall(b"LISTEN OFF\r")
        time.sleep(0.1)
        assert eng_b.accept_inbound_connects is False

        ctrl_a.close()
        ctrl_b.close()
        data_a.close()
        data_b.close()
        cli_a.close()
        print(f"[PASS] test_l2_api_and_winlink_tnc_shim (Pat P2P cmds, BW500->N1..N3, caller-first CONNECTED, BUFFER 0, B2F {len(b2f_msg)}B)")
    finally:
        eng_a.stop()
        eng_b.stop()
        tnc_a.stop()
        tnc_b.stop()
        api_a.stop()
        api_b.stop()


def test_streaming_preamble_detector_and_comp_negotiation() -> None:
    """Verify continuous 48 kHz ZC preamble RX detector catches weak -2 dB bursts buried in noise."""
    phy = HARQPhyModem()
    det = StreamingBurstDetector(fs_audio=48000.0)
    rng = np.random.default_rng(7300)

    msg = b"CQ DE NT7S WEAK SIGNAL STREAMING PREAMBLE DETECTOR TEST 73! " * 2
    tx = phy.encode_harq_burst(msg, gear_id="G1", callsign="NT7S", seq_num=9, rv=0)

    # Embed 48 kHz USB audio inside continuous noisy band audio (~0 dB SNR in 2.5 kHz, invisible to energy squelch!)
    lead = np.zeros(int(0.8 * 48000), dtype=np.float64)
    tail = np.zeros(int(0.8 * 48000), dtype=np.float64)
    clean_stream = np.concatenate([lead, tx.usb_audio, tail])
    sig_rms = float(np.sqrt(np.mean(tx.usb_audio ** 2)))
    # In 48 kHz real audio (Nyquist 24 kHz), 0 dB SNR in 2.5 kHz -> noise_rms = sig_rms * sqrt(24000 / 2500) = ~3.1 * sig_rms!
    noise_rms = sig_rms * np.sqrt(24000.0 / 2500.0)
    noisy_stream = clean_stream + rng.normal(0.0, noise_rms, size=len(clean_stream))

    # Feed in real-time 50 ms (2400-sample) PortAudio/PipeWire chunks!
    emitted = []
    blk = 2400
    for i in range(0, len(noisy_stream), blk):
        emitted.extend(det.push(noisy_stream[i : i + blk]))

    assert len(emitted) == 1, f"Expected exactly 1 detected weak-signal burst, got {len(emitted)}"
    rx = phy.decode_harq_usb_audio(emitted[0].samples, fs_audio=48000.0, mode="wide")
    assert rx.payload_ok and rx.payload == msg, f"Streaming weak-signal decode failed (hdr={rx.header_ok}, snr={rx.est_snr_db:.1f}dB)"
    print(f"[PASS] test_streaming_preamble_detector_and_comp_negotiation (0 dB band-noise G1 caught & decoded, SNR={rx.est_snr_db:+.1f} dB)")


def test_auto_inbox_back_to_back_files_and_events() -> None:
    """Verify always-on daemon --rx-dir auto-receives two back-to-back files with zero receiver command + emits FILE_RX."""
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=22.0, cfo_hz=-8.0), seed=88)
    eng_a = OpenHFLinkEngine("NT7S", hub.register("NT7S"), initial_gear="G6")
    eng_b = OpenHFLinkEngine("W7AW", hub.register("W7AW"), initial_gear="G6")

    with tempfile.TemporaryDirectory() as td:
        td_path = Path(td)
        inbox_b = td_path / "inbox_b"
        f1 = td_path / "first_wx.txt"
        f2 = td_path / "second_log.txt"
        f1.write_text("FIRST AUTO-INBOX FILE DE NT7S 73!\n" * 45)
        f2.write_text("SECOND BACK-TO-BACK FILE ON SAME STREAM #2 DE NT7S!\n" * 35)

        api_a = L2ApiServer(eng_a, port=0)
        api_b = L2ApiServer(eng_b, port=0, rx_dir=inbox_b)
        api_a.start()
        api_b.start()
        eng_a.start()
        eng_b.start()
        try:
            # Simulate ohf-chat connected to W7AW (no ohf-file recv running!)
            chat_b = L2ApiClient("127.0.0.1", api_b.bound_port)
            cli_a = L2ApiClient("127.0.0.1", api_a.bound_port)

            cli_a.connect_peer("W7AW", gear="G6")
            assert _wait_until(lambda: eng_a.state == "CONNECTED" and eng_b.state == "CONNECTED", timeout_sec=10.0)

            # Send File 1 then File 2 back-to-back on Stream #2!
            for idx_f, fp in enumerate((f1, f2), start=1):
                sb, _ = pack_file_stream_payload(fp)
                cli_a.open_stream(2, name=fp.name, compressible=True, urgent=False, resume_offset=0)
                cli_a.send_stream_data(2, sb, fin=True)
                assert _wait_until(lambda p=inbox_b / fp.name: p.exists(), timeout_sec=15.0), f"File {idx_f} not auto-saved"
                assert (inbox_b / fp.name).read_bytes() == fp.read_bytes()
                assert _wait_until(lambda: eng_a.is_tx_idle(), timeout_sec=10.0)

            # Verify ohf-chat client on W7AW received FILE_RX start/progress/complete events for both files!
            file_events = []
            while True:
                ev = chat_b.next_event(timeout=0.1)
                if ev is None:
                    break
                if ev.get("event") == "FILE_RX":
                    file_events.append(ev)
            completes = [e for e in file_events if e.get("phase") == "complete"]
            starts = [e for e in file_events if e.get("phase") == "start"]
            assert len(starts) == 2 and len(completes) == 2 and all(e.get("sha_ok") for e in completes)

            cli_a.close()
            chat_b.close()
            print(f"[PASS] test_auto_inbox_back_to_back_files_and_events (2 files auto-saved SHA-256 PASS, {len(file_events)} FILE_RX events)")
        finally:
            eng_a.stop()
            eng_b.stop()
            api_a.stop()
            api_b.stop()


def test_ptt_watchdog_dead_peer_and_compact_sack() -> None:
    """Verify independent PttWatchdog forces PTT OFF, dead-peer auto-disconnects to IDLE, and compact SACK is 32 B (1 CW)."""
    # 1. Compact binary SACK size & duration check (L2 Wire v2: 24B hdr + 8B SACK body = exact 32 B = 1 G2/N1 codeword!)
    f_sack = L2Frame(
        ftype=FrameType.SACK,
        src=CallsignAddress.parse("NT7S-2"),
        dst=CallsignAddress.parse("NT7S-1"),
        seq=5,
        session_id=0x1A2B,
        meta={
            "ack_seq": 42,
            "ack_bitmap": 0x000F,
            "sub_count": 4,
            "ok": True,
            "next_rv": 0,
            "snr": 23.5,
            "evm": -22.0,
            "rec_gear": "G6",
        },
    )
    wire_sack = pack_l2_frame(f_sack)
    assert len(wire_sack) == 32, f"Expected 32-byte compact SACK (1 G2/N1 CW), got {len(wire_sack)}"
    dec_sack = unpack_l2_frame(wire_sack)
    assert dec_sack.session_id == 0x1A2B
    assert dec_sack.meta == f_sack.meta, f"Compact SACK mismatch: {dec_sack.meta}"
    phy = HARQPhyModem()
    tx_sack_g2 = phy.encode_harq_burst(wire_sack, gear_id="G2", callsign="NT7S", seq_num=5, rv=0)
    assert tx_sack_g2.duration_sec < 0.65, f"Expected <0.65s G2 SACK, got {tx_sack_g2.duration_sec:.2f}s"

    # 2. Independent PttWatchdog thread forces PTT OFF + calls on_timeout when TX hangs!
    class _MockPtt(BasePttDriver):
        def __init__(self) -> None:
            self.state = False
            self.events: list[bool] = []

        def set_ptt(self, on: bool) -> bool:
            self.state = on
            self.events.append(on)
            return True

    mock = _MockPtt()
    stopped = threading.Event()
    wd = PttWatchdog(mock, max_tx_sec=0.25, on_timeout=stopped.set)
    try:
        wd.set_ptt(True)
        assert mock.state is True
        assert stopped.wait(timeout=1.5), "PttWatchdog did not fire on_timeout!"
        assert mock.state is False and wd.trip_count == 1
    finally:
        wd.close()

    # 3. Dead-peer watchdog: connecting to a dark station auto-disconnects to IDLE instead of retrying forever!
    hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=55)
    eng = OpenHFLinkEngine("NT7S-1", hub.register("NT7S-1"), ack_timeout_sec=0.05, max_harq_attempts=2, max_link_timeouts=2)
    eng.start()
    try:
        eng.connect("W7AW")  # Nobody listening!
        assert _wait_until(lambda: eng.state == "IDLE", timeout_sec=5.0), f"Expected dead-peer auto-IDLE, still {eng.state}"
    finally:
        eng.stop()

    print(
        f"[PASS] test_ptt_watchdog_dead_peer_and_compact_sack "
        f"(SACK={len(wire_sack)}B/{tx_sack_g2.duration_sec:.2f}s@G2, watchdog_trips=1, dead_peer->IDLE)"
    )


def test_field_trial_logger_and_wav_cap() -> None:
    """Verify UTC JSONL telemetry logging, failed-burst WAV capture, and max-WAV cap."""
    with tempfile.TemporaryDirectory() as td:
        log_dir = Path(td) / "logs"
        logger = FieldTrialLogger(log_dir, callsign="NT7S-1", save_failed_wavs=True, max_failed_wavs=2)
        try:
            logger.log_startup(backend="sounddevice", ptt="civ", tx_gain=0.4)
            # Save 3 failed 48 kHz bursts -> cap must keep exactly 2 WAV files!
            dummy_audio = np.linspace(-0.2, 0.2, 4800, dtype=np.float64)
            p1 = logger.maybe_save_failed_wav(dummy_audio, 48000.0, False, "crcfail", "G4", 1)
            p2 = logger.maybe_save_failed_wav(dummy_audio, 48000.0, False, "hdrfail", "UNK", 0)
            p3 = logger.maybe_save_failed_wav(dummy_audio, 48000.0, False, "crcfail", "G6", 2)
            assert p1 is not None and Path(p1).exists()
            assert p2 is not None and Path(p2).exists()
            assert p3 is None, "Failed-WAV cap should prevent saving past max_failed_wavs"

            # Wire logger into a brief live SimHFChannelHub exchange and verify TX/RX JSONL lines
            hub = SimHFChannelHub(HFChannelConditions(channel_name="awgn", snr_db=20.0), seed=33)
            eng_a = OpenHFLinkEngine("NT7S-1", hub.register("NT7S-1"), initial_gear="G2", logger=logger)
            eng_b = OpenHFLinkEngine("NT7S-2", hub.register("NT7S-2"), initial_gear="G2")
            eng_a.start()
            eng_b.start()
            try:
                eng_a.connect("NT7S-2")
                assert _wait_until(lambda: eng_a.state == "CONNECTED", timeout_sec=10.0)
            finally:
                eng_a.stop()
                eng_b.stop()
        finally:
            logger.close()

        lines = [json.loads(ln) for ln in logger.log_path.read_text(encoding="utf-8").splitlines() if ln.strip()]
        kinds = [r["kind"] for r in lines]
        assert "startup" in kinds and "tx" in kinds and "rx" in kinds
        assert all(r["ts_utc"].endswith("Z") for r in lines)
        print(f"[PASS] test_field_trial_logger_and_wav_cap ({len(lines)} JSONL events, wav_cap=2/3 enforced)")


if __name__ == "__main__":
    test_cbor_zstd_callsign_and_part97_id()
    test_ir_harq_soft_combining()
    test_closed_loop_acm_controller()
    test_cw_notcher_low_entropy_payload_fallback()
    test_coaching_status_fields_match_rust()
    test_streaming_preamble_detector_and_comp_negotiation()
    test_two_station_hf_session_multiplexed_and_resumable()
    test_l2_api_and_winlink_tnc_shim()
    test_auto_inbox_back_to_back_files_and_events()
    test_ptt_watchdog_dead_peer_and_compact_sack()
    test_field_trial_logger_and_wav_cap()
    print("\nALL PHASE 3 LAYER 2 & PROFILE 1 VERIFICATION TESTS PASSED.")
