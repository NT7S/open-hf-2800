"""Regression & Rust-parity tests for v0.6.2 multi-mode HF efficiency upgrades (Waves A & B)."""

from __future__ import annotations

import math
from pathlib import Path
import sys
import numpy as np

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "sim", _REPO_ROOT / "bench", _REPO_ROOT / "modem"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_sim.blanker import apply_pre_acq_qrn_blanker, apply_qrn_blanker, robust_rms_estimate  # noqa: E402
from open_hf_sim.config import BlankerConfig, SimConfig  # noqa: E402
from open_hf_sim.constellations import (  # noqa: E402
    demap_llr,
    demap_llr_max_log_apriori,
    get_constellation,
    map_bits,
)
from open_hf_sim.fec import get_ldpc_code  # noqa: E402
from open_hf_sim.filters import rrc_upsample_filter  # noqa: E402
from open_hf_sim.l1_tables import closed_form_interleaver  # noqa: E402
from open_hf_sim.waveforms.uw_sc_fde import zadoff_chu_sequence  # noqa: E402

from open_hf_bench.audio_io import resample_fractional_sro  # noqa: E402
from open_hf_bench.framing import BurstHeader  # noqa: E402
from open_hf_bench.modem import BenchModem  # noqa: E402
from open_hf_bench.sync import track_fine_cfo_and_sro_from_uws  # noqa: E402

from open_hf_l2.acm import ACMController  # noqa: E402
from open_hf_l2.frames import CallsignAddress, FrameType, L2Frame, pack_l2_frame  # noqa: E402
from open_hf_l2.link_engine import CAP_FAST_TURN, OpenHFLinkEngine, RxBurstPacket  # noqa: E402
from open_hf_l2.phy_bridge import HARQRxResult  # noqa: E402
from open_hf_l2.rig_io import SimHFChannelHub  # noqa: E402


def test_interp_blanker_and_pre_acq_safety() -> None:
    rng = np.random.default_rng(2026)
    n = 4096
    t = np.arange(n, dtype=np.float64)
    clean = np.exp(2j * np.pi * 0.03 * t)
    spiky = clean.copy()
    spiky[500] += 40.0 + 15.0j
    spiky[1500:1503] += 35.0 - 20.0j
    spiky[2600:2610] += 50.0 + 50.0j  # long crash (>4 samples -> zero blanked)

    cfg = BlankerConfig()
    assert cfg.mode == "interp_blank"
    cleaned, frac = apply_qrn_blanker(spiky, cfg)
    assert frac > 0.0
    assert abs(cleaned[500] - clean[500]) < 0.25, "short 1-sample spike should be linearly interpolated"
    assert np.all(cleaned[2600:2610] == 0.0), "long 10-sample crash should be zero-blanked"

    # Silence-padded clean burst must NOT trigger pre-acq blanker
    padded = np.zeros(8192, dtype=np.complex128)
    padded[3000:4024] = clean[:1024]
    out_p, fired_p = apply_pre_acq_qrn_blanker(padded, cfg)
    assert not fired_p and np.array_equal(out_p, padded)


def test_bicm_id_apriori_demapper_matches_zero_and_sharpens() -> None:
    for name in ("8psk", "16apsk"):
        c = get_constellation(name)
        m = c.bits_per_symbol
        syms = np.array([c.points[0] + 0.08 - 0.05j, c.points[3] - 0.07 + 0.04j], dtype=np.complex128)
        nv = np.array([0.15, 0.15], dtype=np.float64)
        base = demap_llr(syms, nv, c, method="max_log", llr_clip=20.0)
        ap0 = demap_llr_max_log_apriori(syms, nv, np.zeros(2 * m), c, llr_clip=20.0)
        assert np.allclose(base, ap0, atol=1e-12)

        ap = np.zeros(m, dtype=np.float64)
        for b in range(1, m):
            ap[b] = 10.0 if c.bit_labels[0, b] == 0 else -10.0
        y_noisy = np.array([c.points[0] * 0.85 - 0.05 + 0.10j], dtype=np.complex128)
        l_base = demap_llr(y_noisy, np.array([0.12]), c, method="max_log", llr_clip=20.0)
        l_ext = demap_llr_max_log_apriori(y_noisy, np.array([0.12]), ap, c, llr_clip=20.0)
        assert l_ext[0] > 0.0 and l_ext[0] >= l_base[0] - 1e-6


def test_coherent_cw_subtractor_keyed_ook_and_sparse_5ms_echo() -> None:
    bm = BenchModem()
    # Near-zero even-length 32..=64 buffer must not crash Hann envelope (adversarial audit fix #3)
    out_z64, _ = bm._subtract_single_cw_tone(np.zeros(64, dtype=np.complex128), 0.5)
    assert out_z64.shape == (64,) and np.all(out_z64 == 0.0)
    rng = np.random.default_rng(7711)
    uw = zadoff_chu_sequence(32, root=bm.ZC_ROOT)
    qpsk = np.exp(1j * (np.pi * 0.25 + np.pi * 0.5 * rng.integers(0, 4, size=(16, 96))))
    clean = np.concatenate([uw] + [np.concatenate([qpsk[k], uw]) for k in range(16)])

    # Keyed 50% duty-cycle OOK CW at +420 Hz
    idx = np.arange(len(clean), dtype=np.float64)
    keyed = clean.copy()
    mask_on = ((np.arange(len(clean)) // 256) % 2) == 0
    keyed[mask_on] += 1.4 * np.exp(2j * np.pi * 420.0 * idx[mask_on] / 2400.0)
    fixed, n_notches = bm._suppress_narrowband_qrm(keyed, narrow_mode=False)
    assert n_notches >= 1
    key_up_err = []
    for i in range(len(clean)):
        if (i // 256) % 2 == 1 and 48 <= (i % 256) < 208:
            key_up_err.append(abs(fixed[i] - clean[i]) ** 2)
    assert float(np.mean(key_up_err)) < 0.01

    # Sparse extended-lag 5.0 ms (+12 sym) long-path echo decode
    ldpc = get_ldpc_code("3/4")
    const = get_constellation("8psk")
    n_cw = 3
    info_bits = rng.integers(0, 2, size=(n_cw, ldpc.k_bits), dtype=np.uint8)
    coded = np.concatenate([ldpc.encode(info_bits[i]) for i in range(n_cw)])
    perm, _ = closed_form_interleaver(len(coded), tag=1)
    n_blocks = 6
    tx_bits = np.zeros(n_blocks * 96 * const.bits_per_symbol, dtype=np.uint8)
    tx_bits[: len(coded)] = coded[perm]
    pay_syms = map_bits(tx_bits, const).reshape(n_blocks, 96)
    tx = np.concatenate([uw] + [np.concatenate([pay_syms[k], uw]) for k in range(n_blocks)])
    rx = 0.70710678 * tx + 0.70710678j * np.concatenate([np.zeros(12, dtype=np.complex128), tx[:-12]])
    tau_ms, _ = bm.measure_uw_channel_metrics(rx, n_blocks, 96, 32, 3, 11, 2400.0)
    assert tau_ms >= 2.0, f"expected >=2.0 ms RMS delay spread for 5 ms echo, got {tau_ms:.2f}"
    dec_bits, _, _, conv, _, _ = bm._equalize_and_decode_blocks(
        rx, n_blocks, 96, 32, 3, 11, "8psk", "3/4", n_cw, 1, turbo_passes=3
    )
    assert bool(np.all(conv)) and np.array_equal(dec_bits, info_bits.reshape(-1))


def test_sro_tracker_true_sro_and_path_swap_rejection() -> None:
    rng = np.random.default_rng(9123)
    n_data, n_uw, sps, n_blocks = 96, 32, 8, 12
    uw = zadoff_chu_sequence(n_uw, root=5)
    qpsk = np.exp(1j * (np.pi * 0.25 + np.pi * 0.5 * rng.integers(0, 4, size=(n_blocks, n_data))))
    syms = np.concatenate([uw] + [np.concatenate([qpsk[k], uw]) for k in range(n_blocks)])
    tx_bb = rrc_upsample_filter(syms, sps=sps, alpha=0.15, span_symbols=24)
    start = float(12 * sps)

    rx_sro = resample_fractional_sro(tx_bb, rate_ratio=1.0 / (1.0 + 80e-6))
    trk_sro = track_fine_cfo_and_sro_from_uws(rx_sro, start, n_blocks, n_data, n_uw, 2400.0, 0.15)
    assert abs(trk_sro.sro_ppm - 80.0) < 15.0, f"expected ~80 ppm, got {trk_sro.sro_ppm:.2f}"

    mid = len(tx_bb) // 2
    rx_swap = np.zeros_like(tx_bb)
    rx_swap[:mid] = tx_bb[:mid]
    rx_swap[mid:] = tx_bb[mid - sps : len(tx_bb) - sps]
    trk_swap = track_fine_cfo_and_sro_from_uws(rx_swap, start, n_blocks, n_data, n_uw, 2400.0, 0.15)
    assert abs(trk_swap.sro_ppm) < 5.0, f"path-swap must not look like SRO, got {trk_swap.sro_ppm:.2f}"


def test_wave_b_acm_and_reverse_sack_hint_parity() -> None:
    # 1. Low-SNR BPSK G1 steady + subframe expansion
    acm_g1 = ACMController(initial_gear="G1", min_gear="G0", max_gear="G7")
    acm_g1.update_from_feedback(rx_snr_db=2.0, rx_evm_db=None, peer_recommended_gear="G1", acked=True, rv_used=0)
    assert not acm_g1.is_outbound_steady()
    acm_g1.update_from_feedback(rx_snr_db=2.2, rx_evm_db=None, peer_recommended_gear="G1", acked=True, rv_used=0)
    assert acm_g1.is_outbound_steady()
    assert acm_g1.effective_max_subframes(False) == 4

    # 2. G0 -> G1 skip-N1 & G0 -> N1 fast recovery
    acm_skip = ACMController(initial_gear="G0", min_gear="G0", max_gear="G7")
    acm_skip.update_from_feedback(rx_snr_db=-6.0, peer_recommended_gear="G0", acked=True, rv_used=0)
    assert acm_skip.update_from_feedback(rx_snr_db=1.0, peer_recommended_gear="G1", acked=True, rv_used=0) == "G1"

    acm_n1 = ACMController(initial_gear="G0", min_gear="G0", max_gear="G7")
    acm_n1.update_from_feedback(rx_snr_db=-6.0, peer_recommended_gear="G0", acked=True, rv_used=0)
    assert acm_n1.update_from_feedback(rx_snr_db=-2.0, peer_recommended_gear="N1", acked=True, rv_used=0) == "N1"

    # 3. RV1 below-floor stepdown
    acm_rv1 = ACMController(initial_gear="G4", min_gear="G0", max_gear="G7")
    assert acm_rv1.update_from_feedback(rx_snr_db=13.0, rx_evm_db=-10.0, peer_recommended_gear="G3", acked=True, rv_used=1) == "G4"
    assert acm_rv1.update_from_feedback(rx_snr_db=11.0, rx_evm_db=-9.0, peer_recommended_gear="G3", acked=True, rv_used=1) == "G3"

    # 4. consecutive_rv0_acks >= 2 jump+2 precedence over rising_qsb_step
    acm_j2 = ACMController(initial_gear="G2", min_gear="G0", max_gear="G7")
    acm_j2.update_from_feedback(rx_snr_db=11.0, rx_evm_db=-8.2, peer_recommended_gear="G2", acked=True, rv_used=0)
    acm_j2.update_from_feedback(rx_snr_db=11.4, rx_evm_db=-8.1, peer_recommended_gear="G2", acked=True, rv_used=0)
    assert acm_j2.update_from_feedback(rx_snr_db=19.6, rx_evm_db=-12.5, peer_recommended_gear="G5", acked=True, rv_used=0) == "G4"

    # 5. Zero-byte 2-bit reverse-SACK hint on FLAG_FAST_TURN wide sessions
    hub = SimHFChannelHub()
    eng = OpenHFLinkEngine("NT7S", hub.register("NT7S"))
    peer = CallsignAddress.parse("W7AW")
    eng.state = "CONNECTED"
    eng.peer_addr = peer
    eng.session_id = 0x1234
    eng._last_peer_rx_wide_snr_db = 14.0
    eng._last_peer_rx_coh = 0.95
    eng._last_peer_rx_tau_ms = 0.3
    eng.open_stream(1)
    eng._streams[1].tx_buf.extend(b"legacy")
    f_leg, _, _ = eng._pick_next_data_frame()  # type: ignore[misc]
    assert f_leg.rv == 0

    eng.peer_capabilities.append(CAP_FAST_TURN)
    eng._streams[1].tx_buf.extend(b"hi")
    f_hi, _, _ = eng._pick_next_data_frame()  # type: ignore[misc]
    assert f_hi.rv == 3

    eng._last_peer_rx_wide_snr_db = -3.0
    eng._streams[1].tx_buf.extend(b"low")
    f_low, _, _ = eng._pick_next_data_frame()  # type: ignore[misc]
    assert f_low.rv == 1

    # Active link timeouts must suppress stale pre-fade hints (rv=0).
    eng._last_peer_rx_wide_snr_db = 25.0
    eng._consecutive_link_timeouts = 1
    eng._streams[1].tx_buf.extend(b"fade")
    f_fade, _, _ = eng._pick_next_data_frame()  # type: ignore[misc]
    assert f_fade.rv == 0
    eng._consecutive_link_timeouts = 0

    rx_hi = HARQRxResult(
        detected=True, header_ok=True, payload_ok=True,
        header=BurstHeader(gear_id="G3", narrow_mode=False, n_payload_blocks=8, payload_len=100, callsign="W7AW", seq_num=10),
        payload=b"", rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
        total_cfo_hz=0.0, sro_ppm=0.0, est_snr_db=18.0, evm_db=-17.0,
        delay_spread_ms=0.2, doppler_coherence=0.99, ch_h_profile_db=[0.0] * 16,
    )
    eng.acm.current_idx = eng.acm.index_map["G3"]
    eng._peer_sack_hint = 1
    eng._send_sack(peer, 40, True, 0, rx_hi, session_id=0x1234, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G1"

    eng._peer_sack_hint = 3
    eng.acm.current_idx = eng.acm.index_map["G1"]
    eng._send_sack(peer, 41, True, 0, rx_hi, session_id=0x1234, force_robust=False)
    assert eng._pending_control_tx.pop().gear_id == "G2"

    eng._send_sack(peer, 41, True, 0, rx_hi, session_id=0x1234, force_robust=True)
    assert eng._pending_control_tx.pop().gear_id == "G1"

    # Multipath >= 3.25 ms on a narrow burst must NOT be upgraded to wide G1 by hint=2 or hint=3
    rx_mp = HARQRxResult(
        detected=True, header_ok=True, payload_ok=True,
        header=BurstHeader(gear_id="N1", narrow_mode=True, n_payload_blocks=6, payload_len=100, callsign="W7AW", seq_num=11),
        payload=b"", rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
        total_cfo_hz=0.0, sro_ppm=0.0, est_snr_db=14.0, evm_db=-10.0,
        delay_spread_ms=3.5, doppler_coherence=0.98, ch_h_profile_db=[0.0] * 16,
    )
    for h_val in (2, 3):
        eng._peer_sack_hint = h_val
        eng._send_sack(peer, 42, True, 0, rx_mp, session_id=0x1234, force_robust=False)
        assert eng._pending_control_tx.pop().gear_id == "N1"

    # Gate 3 steady-passband check: accept 2.4 kHz SSB roofing filter ([3..13] flat, 0.65 ms Icom DSP)
    # while rejecting 2.2 kHz narrow IF (>3.2 dB ripple in [3..13]) and multipath (>= 0.75 ms).
    rx_ssb24 = HARQRxResult(
        detected=True, header_ok=True, payload_ok=True,
        header=BurstHeader(gear_id="G4", narrow_mode=False, n_payload_blocks=8, payload_len=100, callsign="W7AW", seq_num=12),
        payload=b"", rv=0, harq_combined=False, harq_rv_count=1, next_rv_needed=0,
        total_cfo_hz=0.0, sro_ppm=0.0, est_snr_db=22.0, evm_db=-21.0,
        delay_spread_ms=0.65, doppler_coherence=0.995, est_doppler_hz=0.1,
        ch_h_profile_db=[-9.0, -6.0, -4.2, -1.0, 0.0, 0.3, 0.2, 0.1, 0.0, -0.1, 0.1, -0.2, -1.2, -4.5, -7.0, -10.0],
    )
    assert eng._is_wide_channel_steady(rx_ssb24, 3, 0.3, 0.0)
    rx_if22 = HARQRxResult(**{**rx_ssb24.__dict__, "ch_h_profile_db": [-9.0, -6.0, -4.2, -4.0, 0.0, 0.3, 0.2, 0.1, 0.0, -0.1, 0.1, -0.2, -1.2, -4.5, -7.0, -10.0]})
    assert not eng._is_wide_channel_steady(rx_if22, 3, 0.3, 0.0)
    rx_tau = HARQRxResult(**{**rx_ssb24.__dict__, "delay_spread_ms": 0.78})
    assert not eng._is_wide_channel_steady(rx_tau, 3, 0.3, 0.0)

    # HARQ retry (rx.rv > 0) must clear stale pre-fade _peer_sack_hint carried in frozen wire_bytes
    me = CallsignAddress.parse("NT7S")
    eng._peer_sack_hint = 3
    f_retry = L2Frame(
        ftype=FrameType.DATA,
        src=peer,
        dst=me,
        seq=77,
        session_id=0x1234,
        stream_id=1,
        stream_offset=0,
        flags=(3 << 5),
        payload=b"retry-data",
    )
    rx_rv1 = HARQRxResult(
        detected=True, header_ok=True, payload_ok=True,
        header=BurstHeader(gear_id="G3", narrow_mode=False, n_payload_blocks=4, payload_len=len(pack_l2_frame(f_retry)), callsign="W7AW", seq_num=77),
        payload=pack_l2_frame(f_retry), rv=1, harq_combined=True, harq_rv_count=2, next_rv_needed=0,
        total_cfo_hz=0.0, sro_ppm=0.0, est_snr_db=14.0, evm_db=-13.0,
        delay_spread_ms=0.2, doppler_coherence=0.99, ch_h_profile_db=[0.0] * 16,
    )
    orig_decode = eng.phy.decode_harq_baseband
    eng.phy.decode_harq_baseband = lambda *a, **k: rx_rv1  # type: ignore[method-assign]
    try:
        eng._handle_rx_packet_inner(
            RxBurstPacket(
                samples=np.zeros(64, dtype=np.complex128),
                is_baseband=True,
                fs_hz=19200.0,
                timestamp=0.0,
                carrier_hz=1500.0,
                mode_hint="auto",
            )
        )
    finally:
        eng.phy.decode_harq_baseband = orig_decode  # type: ignore[method-assign]
    assert eng._peer_sack_hint == 0, f"HARQ retry (rx.rv > 0) must clear _peer_sack_hint, got {eng._peer_sack_hint}"


def test_nan_guards_and_bench_decode_baseband_parity() -> None:
    # 1. Empty / all-NaN blanker and BICM-ID demapper guards (matches Rust)
    assert robust_rms_estimate(np.array([], dtype=np.complex128)) == 1e-12
    nans = np.full(64, np.nan + 1j * np.nan, dtype=np.complex128)
    assert robust_rms_estimate(nans) == 1e-12
    for mode in ("interp_blank", "soft_clip", "zero_blank"):
        y, frac = apply_qrn_blanker(nans, BlankerConfig(enabled=True, mode=mode))
        assert frac == 1.0
        assert np.all(np.isfinite(y.real) & np.isfinite(y.imag))
        assert np.all(y == 0.0)

    c16 = get_constellation("16apsk")
    syms = np.array([np.nan + 0j, c16.points[0]], dtype=np.complex128)
    ap = np.array([np.nan, 1.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0], dtype=np.float64)
    llrs = demap_llr_max_log_apriori(syms, np.array([0.1, 0.1]), ap, c16, llr_clip=20.0)
    assert np.all(np.isfinite(llrs))
    assert np.allclose(llrs[:4], 0.0)

    # 2. BenchModem.decode_baseband low-entropy G4 CW-notcher fallback parity
    modem = BenchModem(SimConfig())
    zero_payload = bytes([0x00] * 600)
    tx = modem.encode_burst(zero_payload, gear_id="G4", callsign="NT7S", seq_num=1)
    pad = np.zeros(1200, dtype=np.complex128)
    rx_res = modem.decode_baseband(np.concatenate([pad, tx.baseband_iq, pad]), mode="wide")
    assert rx_res.header_ok and rx_res.payload_ok, f"BenchModem low-entropy G4 decode failed: {rx_res}"
    assert rx_res.payload == zero_payload


if __name__ == "__main__":
    test_interp_blanker_and_pre_acq_safety()
    print("[PASS] test_interp_blanker_and_pre_acq_safety")
    test_bicm_id_apriori_demapper_matches_zero_and_sharpens()
    print("[PASS] test_bicm_id_apriori_demapper_matches_zero_and_sharpens")
    test_coherent_cw_subtractor_keyed_ook_and_sparse_5ms_echo()
    print("[PASS] test_coherent_cw_subtractor_keyed_ook_and_sparse_5ms_echo")
    test_sro_tracker_true_sro_and_path_swap_rejection()
    print("[PASS] test_sro_tracker_true_sro_and_path_swap_rejection")
    test_wave_b_acm_and_reverse_sack_hint_parity()
    print("[PASS] test_wave_b_acm_and_reverse_sack_hint_parity")
    test_nan_guards_and_bench_decode_baseband_parity()
    print("[PASS] test_nan_guards_and_bench_decode_baseband_parity")
    print("\nALL v0.6.2 EFFICIENCY PARITY TESTS PASSED.")
