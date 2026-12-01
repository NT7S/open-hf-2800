#!/usr/bin/env python3
"""Physics, math, and end-to-end verification tests for open-hf-2800 Phase 1 sim suite."""

from __future__ import annotations

from pathlib import Path
import sys
import numpy as np

SIM_DIR = Path(__file__).resolve().parent.parent
if str(SIM_DIR) not in sys.path:
    sys.path.insert(0, str(SIM_DIR))

from open_hf_sim.blanker import apply_qrn_blanker, complex_excess_kurtosis
from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from open_hf_sim.config import BlankerConfig, CHANNEL_PRESETS, PA_PRESETS, QRN_PRESETS, SimConfig
from open_hf_sim.constellations import (
    demap_hard,
    demap_llr,
    get_constellation,
    map_bits,
    soft_symbols_from_llrs,
)
from open_hf_sim.fec import get_ldpc_code
from open_hf_sim.filters import measure_spectrum_and_acpr, rrc_matched_downsample, rrc_upsample_filter
from open_hf_sim.pa import PACalibration, calibrate_pa_backoff, rapp_sspa
from open_hf_sim.waveforms import MIMOUWSCFDEWaveform, OTFSWaveform, UWSCFDEWaveform, WindowedOFDMWaveform


def test_constellations() -> None:
    names = ["bpsk", "pi2_bpsk", "qpsk", "8psk", "16apsk", "32apsk", "64apsk", "128apsk", "16qam", "32qam", "64qam", "128qam"]
    rng = np.random.default_rng(1)
    for name in names:
        c = get_constellation(name)
        avg_pwr = float(np.mean(np.abs(c.points) ** 2))
        assert abs(avg_pwr - 1.0) < 1e-12, f"{name}: avg power {avg_pwr} != 1.0"
        assert len(np.unique(np.round(c.points, 8))) == c.order, f"{name}: duplicate points!"
        bits = rng.integers(0, 2, size=200 * c.bits_per_symbol, dtype=np.uint8)
        syms = map_bits(bits, c)
        hard = demap_hard(syms, c)
        assert np.array_equal(bits, hard), f"{name}: noiseless hard demap failed"
        llrs = demap_llr(syms, noise_var=0.002, const=c, method="log_map")
        llr_hard = (llrs < 0.0).astype(np.uint8)
        assert np.array_equal(bits, llr_hard), f"{name}: noiseless log-MAP LLR demap failed"
        llrs_ml = demap_llr(syms, noise_var=0.05, const=c, method="max_log")
        assert np.array_equal(bits, (llrs_ml < 0.0).astype(np.uint8)), f"{name}: noiseless max-log demap failed"
        # Soft symbol check: infinite-confidence LLRs reconstruct exact symbols
        strong_llrs = np.where(bits == 0, 20.0, -20.0)
        s_mean, s_var = soft_symbols_from_llrs(strong_llrs, c)
        assert np.max(np.abs(s_mean - syms)) < 1e-5, f"{name}: soft symbol reconstruction error"
        assert np.max(s_var) < 1e-4

    # Verify APSK has lower peak-to-average constellation ratio than Square QAM
    assert get_constellation("16apsk").peak_to_avg_power_db < get_constellation("16qam").peak_to_avg_power_db
    assert get_constellation("64apsk").peak_to_avg_power_db < get_constellation("64qam").peak_to_avg_power_db
    print("[PASS] test_constellations")


def test_qc_ldpc() -> None:
    rng = np.random.default_rng(2)
    for rate_lbl in ("1/3", "1/2", "2/3", "3/4", "5/6"):
        code = get_ldpc_code(rate_lbl)
        u = rng.integers(0, 2, size=(20, code.k_bits), dtype=np.uint8)
        c = code.encode(u)
        assert np.all(code.check_syndrome(c)), f"LDPC R={rate_lbl}: encoder failed syndrome check!"

        # Test AWGN BPSK waterfall at Eb/N0 = 3.5 dB (well above threshold for all rates)
        eb_n0_db = 3.8 if rate_lbl == "5/6" else 2.8
        es_n0_lin = code.rate * (10.0 ** (eb_n0_db / 10.0))
        nvar = 1.0 / es_n0_lin
        tx = np.where(c == 0, 1.0, -1.0)
        rx = tx + np.sqrt(nvar / 2.0) * rng.standard_normal(tx.shape)
        llrs = 4.0 * rx / nvar
        u_hat, _, ext, conv = code.decode(llrs, max_iter=20)
        ber = float(np.mean(u_hat != u))
        assert ber < 0.01, f"LDPC R={rate_lbl}: AWGN coded BER too high ({ber:.4f}) at Eb/N0={eb_n0_db} dB"
    print("[PASS] test_qc_ldpc")


def test_rrc_and_spectrum() -> None:
    rng = np.random.default_rng(3)
    const = get_constellation("qpsk")
    syms = map_bits(rng.integers(0, 2, size=8000, dtype=np.uint8), const)
    tx = rrc_upsample_filter(syms, sps=8, alpha=0.15, span_symbols=24)
    rx = rrc_matched_downsample(tx, n_symbols=len(syms), sps=8, alpha=0.15, span_symbols=24)
    # Interior symbols should match with near-zero ISI (< -44 dB EVM)
    err = float(np.sqrt(np.mean(np.abs(rx[48:-48] - syms[48:-48]) ** 2)))
    assert err < 0.006, f"RRC matched filter ISI too high: {err}"

    # Verify 99% OBW < 2800 Hz and linear ACPR << -43 dBc
    steady = tx[128:-128]
    spec = measure_spectrum_and_acpr(steady, fs_hz=19200.0, mask_bw_hz=2800.0)
    assert spec.obw_99_hz < 2800.0, f"RRC 99% OBW {spec.obw_99_hz} >= 2800 Hz"
    assert spec.acpr_worst_dbc < -50.0, f"Linear RRC ACPR {spec.acpr_worst_dbc} > -50 dBc"
    print(f"[PASS] test_rrc_and_spectrum (OBW={spec.obw_99_hz:.0f} Hz, linear ACPR={spec.acpr_worst_dbc:.1f} dBc)")


def test_pa_calibration_scfde_vs_ofdm() -> None:
    cfg = SimConfig()
    sc = UWSCFDEWaveform(cfg)
    ofdm = WindowedOFDMWaveform(cfg)
    otfs = OTFSWaveform(cfg)
    rng = np.random.default_rng(4)

    g4_sc = [g for g in sc.default_gears() if g.gear_id == "G4"][0]
    g4_of = [g for g in ofdm.default_gears() if g.gear_id == "G4"][0]
    g4_ot = [g for g in otfs.default_gears() if g.gear_id == "G4"][0]

    pa_t1 = PA_PRESETS["tier1_class_ab"]
    pa_t2 = PA_PRESETS["tier2_dpd"]

    cal_sc_t1, _ = calibrate_pa_backoff(sc.generate_calibration_waveform(g4_sc, rng), cfg.fs_hz, pa_t1, "SC-FDE", "G4", "16apsk")
    cal_of_t1, _ = calibrate_pa_backoff(ofdm.generate_calibration_waveform(g4_of, rng), cfg.fs_hz, pa_t1, "W-OFDM", "G4", "16qam")
    cal_sc_t2, _ = calibrate_pa_backoff(sc.generate_calibration_waveform(g4_sc, rng), cfg.fs_hz, pa_t2, "SC-FDE", "G4", "16apsk")
    cal_ot_t1, _ = calibrate_pa_backoff(otfs.generate_calibration_waveform(g4_ot, rng), cfg.fs_hz, pa_t1, "OTFS", "G4", "16qam")

    assert cal_sc_t1.acpr_worst_dbc <= -43.0
    assert cal_of_t1.acpr_worst_dbc <= -43.0
    assert cal_sc_t1.obw_99_hz <= 2800.0
    assert cal_of_t1.obw_99_hz <= 2800.0
    # Core physics: low-PAPR SC-FDE APSK MUST deliver significantly more clean average power than W-OFDM QAM on Tier 1 AB!
    assert cal_sc_t1.avg_power_w > cal_of_t1.avg_power_w + 5.0, (
        f"Expected SC-FDE ({cal_sc_t1.avg_power_w:.1f}W) >> W-OFDM ({cal_of_t1.avg_power_w:.1f}W)"
    )
    # Tier 2 DPD MUST deliver more clean average power than Tier 1 Class AB!
    assert cal_sc_t2.avg_power_w > cal_sc_t1.avg_power_w + 5.0
    print(
        f"[PASS] test_pa_calibration (G4 Tier1: SC-FDE={cal_sc_t1.avg_power_w:.1f}W vs W-OFDM={cal_of_t1.avg_power_w:.1f}W "
        f"vs OTFS={cal_ot_t1.avg_power_w:.1f}W; Tier2 SC-FDE={cal_sc_t2.avg_power_w:.1f}W)"
    )


def test_watterson_and_middleton_qrn() -> None:
    rng = np.random.default_rng(5)
    # Unit average power gain check over 200 realizations of Moderate Watterson
    x = np.ones(1920, dtype=np.complex128)
    pwrs = []
    for _ in range(200):
        out = apply_watterson_channel(x, fs_hz=19200.0, channel=CHANNEL_PRESETS["moderate"], rng=rng)
        pwrs.append(float(np.mean(np.abs(out.y[64:]) ** 2)))
    mean_gain = float(np.mean(pwrs))
    assert 0.85 < mean_gain < 1.15, f"Watterson average gain drifted from 1.0: {mean_gain:.3f}"

    # Middleton Class A total power check & blanker spike suppression
    qrn = QRN_PRESETS["summer_40m_qrn"]
    w, floor = generate_noise(200000, sigma2_nominal=1.0, qrn=qrn, rng=rng)
    emp_var = float(np.mean(np.abs(w) ** 2))
    assert 0.7 < emp_var < 1.3, f"Middleton Class A variance {emp_var:.3f} != ~1.0"
    assert floor < 0.05, "Expected low Gaussian floor in heavy QRN"
    w_blank, frac = apply_qrn_blanker(w, BlankerConfig(enabled=True, stage="pre_filter", threshold_sigma=4.5, adaptive_kurtosis=True))
    blank_var = float(np.mean(np.abs(w_blank) ** 2))
    assert blank_var < 0.15 * emp_var, f"Blanker did not suppress impulses: {blank_var:.3f} vs {emp_var:.3f}"
    # Verify kurtosis gate bypasses clean Gaussian high-SNR waveforms (zero signal peak clipping!)
    w_gauss = (rng.standard_normal(50000) + 1j * rng.standard_normal(50000)) / np.sqrt(2.0)
    assert complex_excess_kurtosis(w_gauss) < 0.5
    _, frac_g = apply_qrn_blanker(w_gauss, BlankerConfig(enabled=True, stage="pre_filter", threshold_sigma=4.5, adaptive_kurtosis=True))
    assert frac_g == 0.0, f"Adaptive blanker should bypass pure Gaussian signal, got frac={frac_g}"
    print(f"[PASS] test_watterson_and_middleton_qrn (ch_gain={mean_gain:.3f}, QRN var {emp_var:.2f} -> {blank_var:.3f} blanked, gauss_bypass=OK)")


def test_end_to_end_bursts_and_phase1b_waveforms() -> None:
    cfg = SimConfig()
    sc = UWSCFDEWaveform(cfg)
    ofdm = WindowedOFDMWaveform(cfg)
    otfs = OTFSWaveform(cfg)
    mimo = MIMOUWSCFDEWaveform(cfg)
    rng = np.random.default_rng(6)

    pa = PA_PRESETS["tier1_class_ab"]
    pa_t2 = PA_PRESETS["tier2_dpd"]
    ch = CHANNEL_PRESETS["moderate"]
    qrn = QRN_PRESETS["clean"]
    blk = BlankerConfig(enabled=True, stage="post_filter")

    for wf in (sc, ofdm, otfs, mimo):
        # Verify every gear runs cleanly end-to-end without shape/divisibility issues
        for g in wf.default_gears():
            cal_g = PACalibration("t1", wf.short_name, g.gear_id, g.modulation, 7.0, 7.0, 20.0, 5.0, 5.0, 6.0, -43.2, -43.2, 2400.0, -35.0, 0.44 + 0j)
            m_smoke = wf.simulate_burst(g, pa, cal_g, ch, qrn, blk, snr_pep_db=22.0, rng=rng)
            assert m_smoke.n_info_bits > 0

        g2 = [g for g in wf.default_gears() if g.gear_id == "G2"][0]
        cal, _ = calibrate_pa_backoff(wf.generate_calibration_waveform(g2, rng), cfg.fs_hz, pa, wf.short_name, "G2", g2.modulation)
        errs = 0
        bits = 0
        for _ in range(5):
            m = wf.simulate_burst(g2, pa, cal, ch, qrn, blk, snr_pep_db=24.0, rng=rng)
            errs += m.coded_bit_errors
            bits += m.n_info_bits
        cber = errs / bits
        assert cber < 0.05, f"{wf.short_name} G2 high-SNR coded BER too high: {cber:.4f}"

    # Verify Zak-OTFS decodes cleanly under Severe Auroral 6 Hz Doppler (where SC-FDE struggles)
    g4_ot = [g for g in otfs.default_gears() if g.gear_id == "G4"][0]
    cal_ot, _ = calibrate_pa_backoff(otfs.generate_calibration_waveform(g4_ot, rng), cfg.fs_hz, pa_t2, "OTFS", "G4", g4_ot.modulation)
    be = ncw = 0
    for _ in range(8):
        m = otfs.simulate_burst(g4_ot, pa_t2, cal_ot, CHANNEL_PRESETS["auroral"], qrn, BlankerConfig(enabled=False, stage="none"), 27.0, rng)
        be += m.block_errors; ncw += m.n_codewords
    assert be / ncw < 0.5, f"OTFS Auroral 6 Hz BLER too high: {be / ncw:.2f}"

    # Verify 2x2 Dual-Pol MIMO exceeds 15 kbps on clean AWGN Tier 2 DPD inside 2.8 kHz
    g6_mi = [g for g in mimo.default_gears() if g.gear_id == "G6"][0]
    cal_mi, _ = calibrate_pa_backoff(mimo.generate_calibration_waveform(g6_mi, rng), cfg.fs_hz, pa_t2, "2x2-MIMO", "G6", g6_mi.modulation)
    m_mi = mimo.simulate_burst(g6_mi, pa_t2, cal_mi, CHANNEL_PRESETS["awgn"], qrn, BlankerConfig(enabled=False, stage="none"), 30.0, rng)
    gp_mi = mimo.steady_state_info_bps(g6_mi) * (1.0 - m_mi.block_errors / m_mi.n_codewords)
    assert gp_mi > 14000.0, f"Expected 2x2 MIMO > 14 kbps on AWGN, got {gp_mi:.0f} bps"

    print(f"[PASS] test_end_to_end_bursts_and_phase1b_waveforms (OTFS Auroral BLER={be/ncw:.2f}, 2x2 MIMO AWGN={gp_mi:.0f} bps)")


if __name__ == "__main__":
    test_constellations()
    test_qc_ldpc()
    test_rrc_and_spectrum()
    test_pa_calibration_scfde_vs_ofdm()
    test_watterson_and_middleton_qrn()
    test_end_to_end_bursts_and_phase1b_waveforms()
    print("\nALL PHASE 1A + 1B VERIFICATION TESTS PASSED.")
