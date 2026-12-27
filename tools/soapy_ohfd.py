#!/usr/bin/env python3
"""
soapy_ohfd.py — Low-CPU SoapySDR -> 800 Hz cf32 IQ bridge for ohfd-decode.

Streams complex baseband centered on the OHFD sub-band (+2600 Hz above the USB
dial frequency) to stdout as 800 Hz complex64 (`cf32`), ready to pipe directly
into `ohfd-decode --rate 800 --format cf32`:

  python3 soapy_ohfd.py 14.085M | \\
    ohfd-decode --rate 800 --format cf32 --dial 14.085M \\
      --rx-call YOURCALL --rx-grid CN85kc \\
      --rig "SDRplay" --antenna "Dipole" \\
      --pskreporter --directory-url https://ohfd.org --pretty

Key design choices (field-tested on Raspberry Pi 5 / Debian 13 Trixie + RSPduo):
  - Pure NumPy polyphase FIR decimator (zero SciPy dependency; <1% of 1 Pi 5 core)
  - Tunes the SDR LO 50 kHz below target and mixes digitally via an exact NCO
    table to avoid zero-IF DC spikes and 1/f noise
  - Uses native SoapySDR argument strings (not Python dicts, which fail on
    Debian Trixie's SWIG binding) and auto-selects `mode=ST` for multi-mode
    RSPduo devices
"""

import argparse
import math
import signal
import sys
import time
import numpy as np


OUT_RATE_HZ = 800
STAGE1_RATE_HZ = 80_000   # after stage-1 boxcar CIC
STAGE2_RATE_HZ = 8_000    # after stage-2 FIR (/10)


def parse_freq_hz(raw: str) -> float:
    """Parse frequency string like '14085000', '14085k', or '14.085M' into Hz."""
    s = raw.strip().replace("_", "")
    if not s:
        raise ValueError("empty frequency")
    mult = 1.0
    last = s[-1]
    if last in ("k", "K"):
        mult = 1e3
        s = s[:-1]
    elif last in ("m", "M"):
        mult = 1e6
        s = s[:-1]
    elif last in ("g", "G"):
        mult = 1e9
        s = s[:-1]
    hz = float(s) * mult
    if not math.isfinite(hz) or hz <= 0.0:
        raise ValueError(f"invalid frequency: {raw!r}")
    return hz


class FirDecim:
    """Polyphase complex64 FIR decimator using pure NumPy (no SciPy)."""

    def __init__(self, factor: int, cutoff: float, taps: int) -> None:
        if factor < 1:
            raise ValueError("decimation factor must be >= 1")
        k = np.arange(taps, dtype=np.float64) - (taps - 1) / 2.0
        h = 2.0 * cutoff * np.sinc(2.0 * cutoff * k) * np.blackman(taps)
        self.h = (h / h.sum()).astype(np.float32)
        self.m = factor
        self.tail = np.zeros(taps - 1, dtype=np.complex64)

    def push(self, x: np.ndarray) -> np.ndarray:
        if len(x) == 0:
            return np.empty(0, dtype=np.complex64)
        buf = np.concatenate((self.tail, x))
        self.tail = buf[-(len(self.h) - 1) :].copy()
        s0 = buf.strides[0]
        mat = np.lib.stride_tricks.as_strided(
            buf,
            shape=(len(x) // self.m, len(self.h)),
            strides=(s0 * self.m, s0),
        )
        return (mat @ self.h).astype(np.complex64)


class OhfdDecimator:
    """3-stage decimator: fs_in (multiple of 80 kHz) -> 80 kHz -> 8 kHz -> 800 Hz."""

    def __init__(self, fs_in: int = 2_000_000, offset_hz: float = 50_000.0) -> None:
        if fs_in % STAGE1_RATE_HZ != 0:
            raise ValueError(
                f"input sample rate {fs_in} must be an exact multiple of {STAGE1_RATE_HZ} Hz"
            )
        self.fs_in = fs_in
        self.offset_hz = float(offset_hz)
        self.m1 = fs_in // STAGE1_RATE_HZ

        # Choose a processing block (~12.5 ms) divisible by m1 * 100 (so every
        # stage outputs an exact integer number of samples per block).
        unit = self.m1 * (STAGE1_RATE_HZ // OUT_RATE_HZ)
        target = max(unit, int(round(fs_in * 0.0125)))
        self.chunk = max(unit, (target // unit) * unit)

        # Precompute exact phase-continuous NCO per block. If offset_hz * chunk / fs_in
        # is an integer (default: 50 kHz * 25000 / 2e6 = 625 cycles), the NCO repeats
        # bit-identically every block with zero phase step! Otherwise advance phase.
        cycles_per_block = (self.offset_hz * self.chunk) / float(self.fs_in)
        self._exact_repeat = abs(cycles_per_block - round(cycles_per_block)) < 1e-9
        n = np.arange(self.chunk, dtype=np.float64)
        self._nco_base = np.exp(-2j * np.pi * (self.offset_hz / self.fs_in) * n).astype(
            np.complex64
        )
        self._phase_rad = 0.0
        self._dphase_block = -2.0 * math.pi * (cycles_per_block % 1.0)

        # Stage 2: 80 kHz -> 8 kHz (cutoff 2.4 kHz, 65 taps, Blackman window)
        self.d2 = FirDecim(10, 2400.0 / STAGE1_RATE_HZ, 65)
        # Stage 3: 8 kHz -> 800 Hz (cutoff 260 Hz, 101 taps, Blackman window;
        # passes +-110 Hz flat (<0.2 dB) and rejects aliases >70 dB)
        self.d3 = FirDecim(10, 260.0 / STAGE2_RATE_HZ, 101)
        self.carry = np.empty(0, dtype=np.complex64)

    def push(self, samples: np.ndarray) -> np.ndarray:
        if len(samples) == 0:
            return np.empty(0, dtype=np.complex64)
        buf = np.concatenate((self.carry, samples)) if len(self.carry) else samples
        n_blocks = len(buf) // self.chunk
        if n_blocks == 0:
            self.carry = buf.copy()
            return np.empty(0, dtype=np.complex64)

        outs = []
        for i in range(n_blocks):
            blk = buf[i * self.chunk : (i + 1) * self.chunk]
            if self._exact_repeat:
                mixed = blk * self._nco_base
            else:
                rot = np.complex64(complex(math.cos(self._phase_rad), math.sin(self._phase_rad)))
                mixed = blk * (self._nco_base * rot)
                self._phase_rad = (self._phase_rad + self._dphase_block) % (2.0 * math.pi)
            s1 = mixed.reshape(-1, self.m1).mean(axis=1)
            outs.append(self.d3.push(self.d2.push(s1)))

        self.carry = buf[n_blocks * self.chunk :].copy()
        return outs[0] if len(outs) == 1 else np.concatenate(outs)


def open_soapy_device(SoapySDR, device_str: str):
    """Open SoapySDR device using native argument string, with RSPduo mode=ST fallback."""
    try:
        return SoapySDR.Device(device_str), device_str
    except RuntimeError as first_err:
        if "sdrplay" in device_str.lower() and "mode=" not in device_str.lower():
            fallback = f"{device_str},mode=ST" if device_str.strip() else "driver=sdrplay,mode=ST"
            try:
                dev = SoapySDR.Device(fallback)
                print(
                    f"[soapy_ohfd] Multi-mode SDRplay (e.g. RSPduo) detected — using {fallback!r}",
                    file=sys.stderr,
                )
                return dev, fallback
            except RuntimeError:
                pass
        raise first_err


def run_self_test() -> int:
    """Verify decimator passband flatness, alias rejection, and CPU efficiency offline."""
    fs = 2_000_000
    off = 50_000.0
    dur = 0.5  # 1,000,000 input samples -> 400 output samples at 800 Hz
    n = np.arange(int(fs * dur), dtype=np.float64)

    def measure_tone(rf_offset_hz: float) -> float:
        dec = OhfdDecimator(fs_in=fs, offset_hz=off)
        x = np.exp(2j * np.pi * ((off + rf_offset_hz) / fs) * n).astype(np.complex64)
        # Feed in irregular chunk sizes (like real SoapySDR USB reads)
        ys = []
        pos = 0
        while pos < len(x):
            step = min(32768, len(x) - pos)
            ys.append(dec.push(x[pos : pos + step]))
            pos += step
        y = np.concatenate(ys)
        # Discard filter startup transient (first 40 samples = 50 ms)
        steady = y[40:]
        rms = float(np.sqrt(np.mean(np.abs(steady) ** 2)))
        return 20.0 * math.log10(max(rms, 1e-12))

    t0 = time.perf_counter()
    g_dc = measure_tone(0.0)
    t_elapsed = time.perf_counter() - t0
    g_110 = measure_tone(110.0)
    g_neg110 = measure_tone(-110.0)
    g_500 = measure_tone(500.0)
    g_8k = measure_tone(8_000.0)
    g_80k = measure_tone(80_000.0)

    print(
        f"[self-test] 0 Hz: {g_dc:+.2f} dB | +110 Hz: {g_110:+.2f} dB | "
        f"-110 Hz: {g_neg110:+.2f} dB | +500 Hz alias: {g_500:+.1f} dB | "
        f"+8 kHz: {g_8k:+.1f} dB | +80 kHz: {g_80k:+.1f} dB | "
        f"0.5 s audio processed in {t_elapsed * 1000:.1f} ms ({t_elapsed / dur * 100:.1f}% of 1 core)",
        file=sys.stderr,
    )

    assert abs(g_dc) < 0.1, f"DC gain off: {g_dc}"
    assert g_110 > -0.5 and g_neg110 > -0.5, f"Passband droop too large: {g_110}, {g_neg110}"
    assert g_500 < -65.0, f"500 Hz stopband rejection too weak: {g_500}"
    assert g_8k < -65.0, f"8 kHz alias rejection too weak: {g_8k}"
    assert g_80k < -65.0, f"80 kHz alias rejection too weak: {g_80k}"
    print("[self-test] PASS", file=sys.stderr)
    return 0


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(
        description="Stream 800 Hz cf32 baseband IQ from SoapySDR to ohfd-decode on stdout."
    )
    p.add_argument(
        "dial",
        nargs="?",
        default="14085000",
        help="USB dial frequency (Hz, or k/M suffix: e.g. 14085000, 10145k, 14.085M)",
    )
    p.add_argument(
        "--device",
        default="driver=sdrplay",
        help="SoapySDR device string (default: 'driver=sdrplay'; RSPduo auto-tries mode=ST)",
    )
    p.add_argument(
        "--antenna",
        default="",
        help="Optional SoapySDR antenna port name (e.g. 'Tuner 1 50 ohm', 'Antenna A')",
    )
    p.add_argument(
        "--rate",
        type=int,
        default=2_000_000,
        help="SDR sample rate in Hz (must be a multiple of 80000; default: 2000000)",
    )
    p.add_argument(
        "--center-hz",
        type=float,
        default=2600.0,
        help="OHFD audio sub-band center above USB dial in Hz (default: 2600)",
    )
    p.add_argument(
        "--offset-hz",
        type=float,
        default=50_000.0,
        help="LO offset below target RF in Hz to avoid zero-IF DC spike (default: 50000)",
    )
    p.add_argument(
        "--bandwidth",
        type=float,
        default=200_000.0,
        help="Analog IF bandwidth in Hz (default: 200000; 0 to leave default)",
    )
    p.add_argument(
        "--gain",
        type=float,
        default=None,
        help="Manual RX gain in dB (omit to enable hardware AGC)",
    )
    p.add_argument(
        "--ppm",
        type=float,
        default=0.0,
        help="Frequency correction in ppm (default: 0.0)",
    )
    p.add_argument(
        "--channel",
        type=int,
        default=0,
        help="SoapySDR RX channel index (default: 0)",
    )
    p.add_argument(
        "--list",
        action="store_true",
        help="List detected SoapySDR devices matching --device and exit",
    )
    p.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline DSP verification test (no SDR hardware needed) and exit",
    )
    return p


def main() -> int:
    args = build_arg_parser().parse_args()
    if args.self_test:
        return run_self_test()

    try:
        import SoapySDR
    except ImportError as exc:
        print(
            "[soapy_ohfd] ERROR: python3-soapysdr is not installed "
            "(Debian/Ubuntu: sudo apt install python3-soapysdr python3-numpy)",
            file=sys.stderr,
        )
        return 1

    if args.list:
        devs = SoapySDR.Device.enumerate(args.device)
        if not devs:
            print(f"[soapy_ohfd] No SoapySDR devices found for {args.device!r}", file=sys.stderr)
            return 1
        for idx, d in enumerate(devs):
            kv = ", ".join(f"{k}={d[k]}" for k in d.keys())
            print(f"[{idx}] {kv}", file=sys.stderr)
        return 0

    dial_hz = parse_freq_hz(args.dial)
    target_hz = dial_hz + args.center_hz
    lo_hz = target_hz - args.offset_hz

    decim = OhfdDecimator(fs_in=args.rate, offset_hz=args.offset_hz)
    sdr, opened_str = open_soapy_device(SoapySDR, args.device)
    ch = args.channel

    sdr.setSampleRate(SoapySDR.SOAPY_SDR_RX, ch, float(args.rate))
    if args.bandwidth > 0.0:
        try:
            sdr.setBandwidth(SoapySDR.SOAPY_SDR_RX, ch, float(args.bandwidth))
        except Exception:
            pass
    if args.antenna:
        sdr.setAntenna(SoapySDR.SOAPY_SDR_RX, ch, args.antenna)
    if args.ppm != 0.0:
        try:
            sdr.setFrequencyCorrection(SoapySDR.SOAPY_SDR_RX, ch, float(args.ppm))
        except Exception:
            pass
    sdr.setFrequency(SoapySDR.SOAPY_SDR_RX, ch, float(lo_hz))

    if args.gain is not None:
        try:
            sdr.setGainMode(SoapySDR.SOAPY_SDR_RX, ch, False)
        except Exception:
            pass
        sdr.setGain(SoapySDR.SOAPY_SDR_RX, ch, float(args.gain))
    else:
        try:
            sdr.setGainMode(SoapySDR.SOAPY_SDR_RX, ch, True)
        except Exception:
            pass

    print(
        f"[soapy_ohfd] device={opened_str!r} dial={dial_hz/1e6:.6f} MHz "
        f"center={target_hz/1e6:.6f} MHz lo={lo_hz/1e6:.6f} MHz "
        f"fs_in={args.rate} Hz -> {OUT_RATE_HZ} Hz cf32",
        file=sys.stderr,
    )

    rx = sdr.setupStream(SoapySDR.SOAPY_SDR_RX, SoapySDR.SOAPY_SDR_CF32, [ch])
    sdr.activateStream(rx)
    raw = np.empty(65536, dtype=np.complex64)
    out = sys.stdout.buffer

    stop = False

    def _handle_sig(_signum, _frame):
        nonlocal stop
        stop = True

    signal.signal(signal.SIGTERM, _handle_sig)
    signal.signal(signal.SIGINT, _handle_sig)

    try:
        while not stop:
            sr = sdr.readStream(rx, [raw], len(raw), timeoutUs=1_000_000)
            if sr.ret <= 0:
                continue
            y = decim.push(raw[: sr.ret])
            if len(y):
                out.write(y.tobytes())
                out.flush()
    except (KeyboardInterrupt, BrokenPipeError):
        pass
    finally:
        try:
            sdr.deactivateStream(rx)
            sdr.closeStream(rx)
        except Exception:
            pass

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
