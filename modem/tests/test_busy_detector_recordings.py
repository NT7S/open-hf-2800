"""Busy detector checks against real off-air HF recordings (see data/hf_offair/README.md), plus on-frequency-at-startup cases."""

from __future__ import annotations

import sys
import wave
from pathlib import Path

import numpy as np

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "bench", _ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_bench.audio_io import AUDIO_FS_HZ
from open_hf_l2.rig_io import ChannelBusyDetector

FS = int(AUDIO_FS_HZ)
CHUNK = FS // 20  # 50 ms
DATA = Path(__file__).resolve().parent / "data" / "hf_offair"

# Minimum share of the clip that must read busy. Clips start mid-signal, with no quiet lead-in to learn from.
SIGNALS = {
    "cw": 0.6, "rtty": 0.9, "psk31": 0.9, "ft8": 0.9, "jt65": 0.9, "olivia": 0.9,
    "pactor1": 0.9, "packet": 0.8, "sstv": 0.9,
}
SPEECH = ((13.2, 18.3), (32.3, 40.1))
REPORT_ONLY = ("pactor3_known_miss", "clover2000_known_miss", "freedv_known_miss", "local_noise_160m")


def _load(name: str) -> np.ndarray:
    """Read an 8 kHz clip and resample it to the detector's 48 kHz."""
    with wave.open(str(DATA / f"{name}.wav")) as w:
        x = np.frombuffer(w.readframes(w.getnframes()), dtype="<i2").astype(np.float64) / 32768.0
        n = len(x) * FS // w.getframerate()
    spec = np.fft.rfft(x)
    out = np.zeros(n // 2 + 1, dtype=complex)
    out[: len(spec)] = spec
    return np.fft.irfft(out, n) * (n / len(x))


def _busy(x: np.ndarray) -> np.ndarray:
    """Busy state after each 50 ms chunk, from a freshly started detector."""
    det = ChannelBusyDetector(fs_audio=FS)
    return np.array([det.push(x[i : i + CHUNK]) for i in range(0, len(x) - CHUNK + 1, CHUNK)])


def test_real_signals_present_at_startup() -> None:
    for name, need in SIGNALS.items():
        got = float(_busy(_load(name)).mean())
        print(f"  {name:10s} busy {got:4.0%} (need {need:.0%})")
        assert got >= need, f"{name}: busy only {got:.0%} of the clip, need {need:.0%}"
    for name in REPORT_ONLY:
        print(f"  {name:22s} busy {_busy(_load(name)).mean():4.0%} (known limit, not checked)")
    print("[PASS] Real CW/RTTY/PSK31/FT8/JT65/Olivia/PACTOR-I/packet/SSTV detected from startup")


def test_real_ssb_speech_and_gaps() -> None:
    """Receivers with working AGC: busy while the operator talks, clear in the gaps."""
    for name in ("ssb_rx_a", "ssb_rx_b", "ssb_rx_c"):
        st = _busy(_load(name))
        t = (np.arange(len(st)) + 0.5) * CHUNK / FS
        talk = np.zeros(len(st), dtype=bool)
        near = np.zeros(len(st), dtype=bool)
        for a, b in SPEECH:
            talk |= (t >= a) & (t <= b)
            near |= (t >= a - 0.5) & (t <= b + 1.5)
        on, off = float(st[talk].mean()), float(st[~near].mean())
        print(f"  {name}: busy {on:4.0%} in speech, {off:4.0%} in gaps")
        assert on >= 0.7, f"{name}: busy only {on:.0%} of speech"
        assert off <= 0.15, f"{name}: busy {off:.0%} of the gaps"
    print("[PASS] Real SSB: busy in speech, clear in gaps on three receivers")


def test_long_over_is_not_forgotten() -> None:
    """A steady RTTY over that starts before we do must still read busy two minutes later, then clear."""
    rng = np.random.default_rng(1)
    n = 120 * FS
    t = np.arange(n) / FS
    bits = rng.integers(0, 2, int(120 * 45.45) + 2)[(t * 45.45).astype(int)]
    rtty = 0.05 * np.sin(2.0 * np.pi * np.cumsum(915.0 + 170.0 * bits) / FS)
    x = np.concatenate([rtty + rng.normal(0.0, 0.01, n), rng.normal(0.0, 0.01, 5 * FS)])
    st = _busy(x)
    assert st[100 * 20 : 120 * 20].all(), "Long RTTY over was learned as background noise"
    assert not st[-20:].any(), "Busy did not clear after the RTTY over ended"
    print("[PASS] Two-minute RTTY over stays busy, then clears")


if __name__ == "__main__":
    test_real_signals_present_at_startup()
    test_real_ssb_speech_and_gaps()
    test_long_over_is_not_forgotten()
    print("\nALL BUSY DETECTOR RECORDING TESTS PASSED!")
