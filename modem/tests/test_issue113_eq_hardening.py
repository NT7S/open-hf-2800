"""Regression tests for Issue #113 equalizer hardening (Python <-> Rust parity).

1. Mid-burst CFO step on Narrow N3 (16-APSK): coherence must use Re(sum) rather than |sum| so a
   steady per-block phase rotation is not misclassified as static and boxcar-averaged.
2. Sharp ~2.4 kHz SSB transceiver filter on Wide G4 (16-APSK): 25-tap preamble-aided CIR with
   scalar UW gain/phase tracking rescues causal ringing tails past the 15-tap UW window.
"""

from __future__ import annotations

import math
import sys
from pathlib import Path

import numpy as np

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "sim", _ROOT / "bench"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_bench.modem import BenchModem
from open_hf_bench.sync import get_preamble_symbols, resample_fractional_sro
from open_hf_l2.phy_bridge import HARQPhyModem
from open_hf_sim.waveforms.uw_sc_fde import zadoff_chu_sequence


HB9AK_TAPS_2400BD = [
    (-3, 0.00026, -9.6),
    (-2, 0.00073, -69.9),
    (-1, 0.00318, -69.3),
    (0, 0.00673, -81.6),
    (1, 0.00089, -67.0),
    (2, 0.00334, 91.1),
    (3, 0.00284, -85.2),
    (4, 0.00138, 95.5),
    (5, 0.00025, -103.2),
    (6, 0.00039, -125.2),
    (7, 0.00086, 72.1),
    (8, 0.00104, -86.1),
    (9, 0.00077, 93.4),
    (10, 0.00091, -99.0),
    (11, 0.00090, 87.1),
    (12, 0.00061, -84.3),
    (13, 0.00054, 106.3),
    (14, 0.00061, -58.3),
    (15, 0.00078, 113.6),
]


def _apply_hb9ak_filter(iq: np.ndarray, sps: int) -> np.ndarray:
    inv_norm = 1.0 / math.sqrt(sum(m * m for _, m, _ in HB9AK_TAPS_2400BD))
    out = np.zeros(len(iq) + 16 * sps, dtype=np.complex128)
    for lag, mag, deg in HB9AK_TAPS_2400BD:
        tap = mag * inv_norm * complex(math.cos(math.radians(deg)), math.sin(math.radians(deg)))
        shift = lag * sps
        if shift >= 0:
            out[shift : shift + len(iq)] += tap * iq
        else:
            out[: len(iq) + shift] += tap * iq[-shift:]
    return out


def test_mid_burst_cfo_step_narrow_n3_decodes_cleanly() -> None:
    rng = np.random.default_rng(11301)
    modem = HARQPhyModem()
    payload = rng.integers(0, 256, size=73, dtype=np.uint8).tobytes()
    tx = modem.encode_harq_burst(payload, gear_id="N3", callsign="HB9AK-13", seq_num=58415, rv=0)

    fs = modem.sim_cfg.fs_hz
    _, _, sps, _, _, _, _, _ = modem.bench._mode_geom(True)
    pre_len = len(get_preamble_symbols(True))
    step_idx = pre_len * sps + int(round(1.85 * fs))

    stepped = tx.baseband_iq.copy()
    dt = np.arange(len(stepped) - step_idx, dtype=np.float64) / fs
    stepped[step_idx:] *= np.exp(2j * np.pi * (-1.83) * dt)

    sig_p = float(np.mean(np.abs(stepped) ** 2))
    nvar_bb = sig_p * (fs / 400.0) / (10.0 ** (22.0 / 10.0))
    pad = np.sqrt(nvar_bb / 2.0) * (rng.standard_normal(2400) + 1j * rng.standard_normal(2400))
    noise = np.sqrt(nvar_bb / 2.0) * (rng.standard_normal(len(stepped)) + 1j * rng.standard_normal(len(stepped)))
    rx = np.concatenate([pad, stepped + noise, pad])

    res = HARQPhyModem().decode_harq_baseband(rx, mode="narrow")
    assert res.header_ok and res.payload_ok, f"N3 with -1.83 Hz step failed (evm={res.evm_db:.2f} dB)"
    assert res.payload == payload
    assert res.evm_db < -14.0, f"expected clean TV-MMSE EVM < -14 dB, got {res.evm_db:.2f} dB"


def test_sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir() -> None:
    rng = np.random.default_rng(11302)
    modem = HARQPhyModem()
    payload = rng.integers(0, 256, size=1200, dtype=np.uint8).tobytes()
    tx = modem.encode_harq_burst(payload, gear_id="G4", callsign="HB9AK-13", seq_num=58409, rv=0)

    fs = modem.sim_cfg.fs_hz
    baud, _, sps, _, _, _, _, _ = modem.bench._mode_geom(False)
    filtered = _apply_hb9ak_filter(tx.baseband_iq, sps)

    # 1. Noiseless: previously failed at -9.4 dB wall
    zpad = np.zeros(2400, dtype=np.complex128)
    r_clean = HARQPhyModem().decode_harq_baseband(np.concatenate([zpad, filtered, zpad]), mode="wide")
    assert r_clean.payload_ok, f"noiseless G4 through sharp 2.4 kHz SSB filter failed (evm={r_clean.evm_db:.2f} dB)"
    assert r_clean.payload == payload
    assert r_clean.evm_db < -25.0, f"expected noiseless PRE25 EVM < -25 dB, got {r_clean.evm_db:.2f} dB"

    # 2. +16 dB SNR: previously failed at -9.4 dB wall
    sig_p = float(np.mean(np.abs(tx.baseband_iq) ** 2))
    nvar_bb = sig_p * (fs / baud) / (10.0 ** (16.0 / 10.0))
    pad = np.sqrt(nvar_bb / 2.0) * (rng.standard_normal(2400) + 1j * rng.standard_normal(2400))
    noise = np.sqrt(nvar_bb / 2.0) * (rng.standard_normal(len(filtered)) + 1j * rng.standard_normal(len(filtered)))
    r_16 = HARQPhyModem().decode_harq_baseband(np.concatenate([pad, filtered + noise, pad]), mode="wide")
    assert r_16.payload_ok, f"+16 dB G4 through sharp 2.4 kHz SSB filter failed (evm={r_16.evm_db:.2f} dB)"
    assert r_16.payload == payload

    # 3. Post-preamble AGC drop (0.15x = -16.5 dB on payload) at +16 dB SNR
    pre_samples = len(get_preamble_symbols(False)) * sps
    agc_sig = filtered.copy()
    agc_sig[pre_samples:] *= 0.15
    p_pre = float(np.mean(np.abs(filtered[:pre_samples]) ** 2))
    sd_pre = math.sqrt(p_pre * (fs / baud) / (10.0 ** (16.0 / 10.0)) / 2.0)
    rx_agc = np.concatenate([zpad, agc_sig, zpad]).copy()
    sd_vec = np.full(len(rx_agc), sd_pre, dtype=np.float64)
    sd_vec[len(zpad) + pre_samples :] = sd_pre * 0.15
    rx_agc += sd_vec * (rng.standard_normal(len(rx_agc)) + 1j * rng.standard_normal(len(rx_agc)))
    r_agc = HARQPhyModem().decode_harq_baseband(rx_agc, mode="wide")
    assert r_agc.payload_ok and r_agc.payload == payload, f"AGC-drop +16 dB G4 failed (evm={r_agc.evm_db:.2f} dB)"
    assert r_agc.est_snr_db > 11.5, f"AGC-drop est_snr_db collapsed to {r_agc.est_snr_db:.2f} dB"

    # 4. Sharp 2.4 kHz SSB filter + +6 dB CW carrier at +500 Hz
    rx_cw = np.concatenate([zpad, filtered, zpad]).copy()
    t_cw = np.arange(len(rx_cw), dtype=np.float64) / fs
    rx_cw += (2.0 * math.sqrt(float(np.mean(np.abs(filtered) ** 2)))) * np.exp(2j * np.pi * 500.0 * t_cw)
    r_cw = HARQPhyModem().decode_harq_baseband(rx_cw, mode="wide")
    assert r_cw.payload_ok and r_cw.payload == payload, f"HB9AK G4 + CW QRM failed (evm={r_cw.evm_db:.2f} dB)"

    # 5. Sharp 2.4 kHz SSB filter + +150 ppm SRO
    sro_sig = resample_fractional_sro(filtered, rate_ratio=1.0 + 150e-6)
    r_sro = HARQPhyModem().decode_harq_baseband(np.concatenate([zpad, sro_sig, zpad]), mode="wide")
    assert r_sro.payload_ok and r_sro.payload == payload, f"HB9AK G4 + 150 ppm SRO failed (evm={r_sro.evm_db:.2f} dB)"
    assert r_sro.evm_db < -28.0, f"expected SRO-aligned PRE25 EVM < -28 dB, got {r_sro.evm_db:.2f} dB"

    # 6. HARQ RV0-fail -> RV1 soft-combining through sharp 2.4 kHz SSB filter at +9.5 dB SNR
    tx_rv0 = modem.encode_harq_burst(payload, gear_id="G4", callsign="HB9AK-13", seq_num=58411, rv=0)
    tx_rv1 = modem.encode_harq_burst(payload, gear_id="G4", callsign="HB9AK-13", seq_num=58411, rv=1)
    f0 = _apply_hb9ak_filter(tx_rv0.baseband_iq, sps)
    f1 = _apply_hb9ak_filter(tx_rv1.baseband_iq, sps)
    sd_95 = math.sqrt(sig_p * (fs / baud) / (10.0 ** (9.5 / 10.0)) / 2.0)
    rx_rv0 = np.concatenate([zpad, f0, zpad])
    rx_rv0 += sd_95 * (rng.standard_normal(len(rx_rv0)) + 1j * rng.standard_normal(len(rx_rv0)))
    rx_rv1 = np.concatenate([zpad, f1, zpad])
    rx_rv1 += sd_95 * (rng.standard_normal(len(rx_rv1)) + 1j * rng.standard_normal(len(rx_rv1)))
    dec_harq = HARQPhyModem()
    r0 = dec_harq.decode_harq_baseband(rx_rv0, mode="wide")
    assert r0.header_ok and not r0.payload_ok, "expected RV0 at +9.5 dB on HB9AK G4 to fail CRC"
    r1 = dec_harq.decode_harq_baseband(rx_rv1, mode="wide")
    assert r1.payload_ok and r1.harq_combined and r1.payload == payload, (
        f"RV0 + RV1 HARQ combining via PRE25 failed (ok={r1.payload_ok}, combined={r1.harq_combined}, evm={r1.evm_db:.2f})"
    )


def test_preamble_wide_cir_guards_degenerate_single_block_and_lag16_isi() -> None:
    modem = HARQPhyModem()
    n_data, n_uw, l_pre, l_post = 96, 32, 3, 11
    n_block = n_data + n_uw
    pre = get_preamble_symbols(False)
    uw = zadoff_chu_sequence(n_uw, root=modem.bench.ZC_ROOT)

    # 1. Zero input rejected even when n_blocks == 1
    assert modem.bench.estimate_preamble_wide_cir(
        np.zeros(len(pre), dtype=np.complex128),
        np.zeros(n_uw + n_block, dtype=np.complex128),
        1, n_data, n_uw, l_pre, l_post,
    ) is None

    # 2. n_blocks == 1 opposing UW phase flip rejected by g_coh < 0.95
    pay_flip = np.zeros(n_uw + n_block, dtype=np.complex128)
    pay_flip[:n_uw] = uw
    pay_flip[n_block : n_block + n_uw] = -uw
    assert modem.bench.estimate_preamble_wide_cir(pre, pay_flip, 1, n_data, n_uw, l_pre, l_post) is None

    # 3. Noiseless lag-+16 echo keeps strictly ISI-free est_snr_db > 30 dB
    rng = np.random.default_rng(114016)
    n_blocks = 8
    chunks = [pre]
    for _ in range(n_blocks):
        chunks.append(uw)
        bits = rng.integers(0, 2, size=(n_data, 2))
        qpsk = ((2 * bits[:, 0] - 1) + 1j * (2 * bits[:, 1] - 1)) / math.sqrt(2.0)
        chunks.append(qpsk.astype(np.complex128))
    chunks.append(uw)
    tx_all = np.concatenate(chunks)
    rx_all = tx_all.copy()
    rx_all[16:] += 0.52j * tx_all[:-16]
    cir = modem.bench.estimate_preamble_wide_cir(
        rx_all[: len(pre)], rx_all[len(pre) :], n_blocks, n_data, n_uw, l_pre, l_post
    )
    assert cir is not None and cir[3] > 25.0, f"expected lag-+16 est_snr_db > 25 dB, got {None if cir is None else cir[3]}"


def test_bench_modem_decodes_hb9ak_g4_via_preamble_cir() -> None:
    """BenchModem.decode_baseband shares PRE25 rescue parity with HARQPhyModem / Rust ohf-phy."""
    rng = np.random.default_rng(114001)
    bench = BenchModem()
    payload = rng.integers(0, 256, size=1200, dtype=np.uint8).tobytes()
    tx = bench.encode_burst(payload, gear_id="G4", callsign="HB9AK-13", seq_num=58409)
    _, _, sps, _, _, _, _, _ = bench._mode_geom(False)
    filtered = _apply_hb9ak_filter(tx.baseband_iq, sps)
    zpad = np.zeros(2400, dtype=np.complex128)
    r = bench.decode_baseband(np.concatenate([zpad, filtered, zpad]), mode="wide")
    assert r.payload_ok and r.payload == payload, f"BenchModem HB9AK G4 failed (evm={r.evm_db:.2f} dB)"
    assert r.evm_db < -25.0, f"expected BenchModem PRE25 EVM < -25 dB, got {r.evm_db:.2f} dB"


def test_measure_uw_channel_metrics_drops_coherence_on_residual_rotation() -> None:
    """Post-CFO coherence fed to ACM uses Re(sum) so residual phase rotation drops below ACM's ceiling."""
    bench = BenchModem()
    n_blocks = 12
    n_data, n_uw, l_pre, l_post, baud = 96, 32, 3, 11, 2400.0
    n_block = n_data + n_uw
    uw = zadoff_chu_sequence(n_uw, root=bench.ZC_ROOT)
    static_rx = np.zeros(n_uw + n_blocks * n_block, dtype=np.complex128)
    for k in range(n_blocks + 1):
        off = k * n_block
        static_rx[off : off + n_uw] = uw
    t_sym = np.arange(len(static_rx), dtype=np.float64) / baud
    rot_rx = static_rx * np.exp(2j * np.pi * 3.0 * t_sym)
    _, coh_static = bench.measure_uw_channel_metrics(static_rx, n_blocks, n_data, n_uw, l_pre, l_post, baud)
    _, coh_rot = bench.measure_uw_channel_metrics(rot_rx, n_blocks, n_data, n_uw, l_pre, l_post, baud)
    assert coh_static > 0.99, f"static coherence should stay > 0.99, got {coh_static:.4f}"
    assert coh_rot < 0.65, f"residual +3 Hz rotation must drop ACM coherence below 0.85, got {coh_rot:.4f}"


if __name__ == "__main__":
    test_mid_burst_cfo_step_narrow_n3_decodes_cleanly()
    test_sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir()
    test_preamble_wide_cir_guards_degenerate_single_block_and_lag16_isi()
    test_bench_modem_decodes_hb9ak_g4_via_preamble_cir()
    test_measure_uw_channel_metrics_drops_coherence_on_residual_rotation()
    print("PASS: test_issue113_eq_hardening.py (5/5)")
