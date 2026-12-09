"""BUSY detector vs QRN-like impulsive noise, slow band-noise swells, and a Flex DAX-like floor.

Synthetic only: audio captured from Andrew's DAX devices has not been measured yet.
"""

from __future__ import annotations

import sys
from pathlib import Path

import numpy as np

_ROOT = Path(__file__).resolve().parents[2]
for _p in (_ROOT / "modem", _ROOT / "bench", _ROOT / "sim"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from open_hf_l2.rig_io import ChannelBusyDetector, busy_sensitivity_settings, busy_sensitivity_summary  # noqa: E402

FS = 48_000


def _floor(rng: np.random.Generator, secs: float, dbfs: float = -60.0, rolloff: float = 30.0) -> np.ndarray:
    n = int(secs * FS)
    x = rng.normal(0, 1, n)
    X = np.fft.rfft(x)
    f = np.fft.rfftfreq(n, 1 / FS)
    g = np.ones_like(f)
    lo, hi = 300.0, 2700.0
    below = f < lo
    above = f > hi
    g[below] = 10 ** (-rolloff * np.log2(lo / np.maximum(f[below], 1)) / 20)
    g[above] = 10 ** (-rolloff * np.log2(f[above] / hi) / 20)
    y = np.fft.irfft(X * g, n)
    return y * 10 ** (dbfs / 20) / np.std(y)


def _detector(preset: str = "normal", extra: float = 0.0) -> ChannelBusyDetector:
    s = busy_sensitivity_settings(preset, extra)
    return ChannelBusyDetector(
        fs_audio=FS,
        threshold_offset_db=s["offset_db"],
        votes_needed=s["votes_needed"],
        votes_window=s["votes_window"],
    )


def _busy_fraction(x: np.ndarray, preset: str = "normal", skip_sec: float = 20.0) -> float:
    d = _detector(preset)
    hop = d.hop
    busy = []
    for i in range(0, len(x) - hop + 1, hop):
        d.push(x[i : i + hop])
        busy.append(bool(d.is_busy))
    return float(np.mean(busy[int(skip_sec * FS / hop) :]))


def _crashes(rng: np.random.Generator, x: np.ndarray, dur: float, period: float, db: float) -> np.ndarray:
    for t0 in np.arange(20.0, len(x) / FS - 1.0, period):
        i = int(t0 * FS)
        m = int(dur * FS)
        x[i : i + m] += rng.normal(0, 1, m) * np.exp(-np.linspace(0, 3, m)) * 10 ** ((-60 + db) / 20)
    return x


def _cw(rng: np.random.Generator, x: np.ndarray, snr_db: float) -> np.ndarray:
    for t0 in np.arange(20.0, len(x) / FS - 5.0, 10.0):
        i = int(t0 * FS)
        m = int(3.0 * FS)
        x[i : i + m] += 10 ** ((-60 + snr_db) / 20) * np.sqrt(2) * np.sin(2 * np.pi * 800 * np.arange(m) / FS)
    return x


def test_impulsive_qrn_longer_than_20ms_does_not_trip_busy() -> None:
    rng = np.random.default_rng(21)
    assert _busy_fraction(_crashes(rng, _floor(rng, 120), 0.05, 3.0, 25)) == 0.0
    assert _busy_fraction(_crashes(rng, _floor(rng, 120), 0.12, 1.0, 15)) == 0.0


def test_low_sensitivity_rejects_slow_band_noise_swells_but_keeps_real_signals() -> None:
    rng = np.random.default_rng(21)
    t = np.arange(120 * FS) / FS
    swell = _floor(rng, 120) * 10 ** (6 * np.sin(2 * np.pi * t / 4.0) / 20)
    assert _busy_fraction(swell, "normal") > 0.2  # the reported false-BUSY behaviour
    assert _busy_fraction(swell, "low") < 0.01
    cw = _cw(rng, _floor(rng, 120), 6.0)
    assert _busy_fraction(cw, "low") > 0.25  # a real CW signal still reads busy under Low


def test_normal_is_the_upstream_default() -> None:
    s = busy_sensitivity_settings("normal")
    assert s == {"offset_db": 0.0, "votes_needed": 5, "votes_window": 7}
    d = ChannelBusyDetector(fs_audio=FS)
    assert (d.wideband_thresh_db, d.tonal_thresh_db, d.peak_thresh_db) == (6.0, 9.0, 8.0)


def test_dax_like_floor_reads_clear() -> None:
    """Flat Flex-like DAX floor: -60 dBFS, slice-filter rolloff, small DC, 48 kHz (WASAPI)."""
    rng = np.random.default_rng(7)
    for rolloff in (30.0, 12.0, 6.0):
        x = _floor(rng, 90, rolloff=rolloff) + 1e-4  # DC about -80 dBFS
        assert _busy_fraction(x, skip_sec=0.0) == 0.0, rolloff
    # Digital silence / near-silence as a WASAPI DAX path can deliver.
    assert _busy_fraction(np.zeros(60 * FS), skip_sec=0.0) == 0.0
    assert _busy_fraction(_floor(rng, 60, dbfs=-95.0), skip_sec=0.0) == 0.0


def test_startup_line_shows_the_sign_of_a_negative_offset() -> None:
    low = busy_sensitivity_settings("low", -2.0)
    assert "thresholds +1.0 dB" in busy_sensitivity_summary("low", low)
    neg = busy_sensitivity_settings("normal", -2.0)
    line = busy_sensitivity_summary("normal", neg)
    assert "thresholds -2.0 dB" in line and "+-" not in line, line
    assert "thresholds +1.5 dB" in busy_sensitivity_summary("normal", busy_sensitivity_settings("normal", 1.5))


def test_non_finite_extra_offset_cannot_disable_busy() -> None:
    base = busy_sensitivity_settings("normal")["offset_db"]
    for bad in (float("inf"), float("-inf"), float("nan")):
        assert busy_sensitivity_settings("normal", bad)["offset_db"] == base, bad
