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

from open_hf_bench.sync import get_preamble_symbols
from open_hf_l2.phy_bridge import HARQPhyModem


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


if __name__ == "__main__":
    test_mid_burst_cfo_step_narrow_n3_decodes_cleanly()
    test_sharp_2400hz_ssb_filter_g4_decodes_via_preamble_cir()
    print("PASS: test_issue113_eq_hardening.py (2/2)")
