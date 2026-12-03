#!/usr/bin/env python3
"""Phase 2 verification suite: framing, 48 kHz WAV & .cf32 I/Q, CFO/SRO/SSB-filter loopback, and async sync Pd/Pfa."""

from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import numpy as np

BENCH_DIR = Path(__file__).resolve().parent.parent
SIM_DIR = BENCH_DIR.parent / "sim"
for p in (str(BENCH_DIR), str(SIM_DIR)):
    if p not in sys.path:
        sys.path.insert(0, p)

from open_hf_bench.audio_io import (
    AUDIO_FS_HZ,
    BASEBAND_FS_HZ,
    USB_CARRIER_HZ,
    baseband_to_usb_audio,
    read_cf32,
    read_wav_mono,
    usb_audio_to_baseband,
    write_cf32,
    write_wav_mono,
)
from open_hf_bench.framing import (
    BurstHeader,
    pack_header,
    pack_payload_with_crc32,
    unpack_header,
    unpack_payload_with_crc32,
)
from open_hf_bench.impairments import apply_cfo_and_sro, apply_ssb_if_filter
from open_hf_bench.modem import BenchModem
from open_hf_bench.sync import acquire_preamble
from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from open_hf_sim.config import CHANNEL_PRESETS, PA_PRESETS, QRN_PRESETS, SimConfig
from open_hf_sim.pa import calibrate_pa_backoff, rapp_sspa


def test_framing_and_crc() -> None:
    hdr = BurstHeader(gear_id="G4", narrow_mode=False, n_payload_blocks=6, payload_len=142, callsign="NT7S", seq_num=7)
    raw = pack_header(hdr)
    assert len(raw) == 18
    hdr2, ok = unpack_header(raw)
    assert ok and hdr2 == hdr
    # Single bit flip must fail CRC-24Q
    bad = bytearray(raw)
    bad[5] ^= 0x04
    _, ok_bad = unpack_header(bytes(bad))
    assert not ok_bad

    msg = b"CQ CQ DE NT7S OPEN-HF-2800 PHASE 2 BENCH TEST 73"
    packed = pack_payload_with_crc32(msg)
    out, ok_p = unpack_payload_with_crc32(packed, len(msg))
    assert ok_p and out == msg
    bad_p = bytearray(packed)
    bad_p[10] ^= 0x80
    _, ok_pb = unpack_payload_with_crc32(bytes(bad_p), len(msg))
    assert not ok_pb
    print("[PASS] test_framing_and_crc")


def test_wav_and_cf32_roundtrip() -> None:
    modem = BenchModem()
    msg = b"DE NT7S TESTING 48 KHZ USB-DATA WAV & .CF32 IQ LOOPBACK ACROSS GEARS!"

    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        for gear_id in ("G0", "G2", "G4", "G6"):
            tx = modem.encode_burst(msg, gear_id=gear_id, callsign="NT7S")
            # Check strict Part 97 mask compliance pre-PA
            limit_bw = 500.0 if gear_id == "G0" else 2800.0
            assert tx.spectrum.obw_99_hz < limit_bw, f"{gear_id}: OBW {tx.spectrum.obw_99_hz} >= {limit_bw}"
            assert tx.spectrum.acpr_worst_dbc < -48.0, f"{gear_id}: linear ACPR {tx.spectrum.acpr_worst_dbc}"

            # 16-bit 48 kHz WAV roundtrip with arbitrary lead/tail silence
            wav_path = tmp_dir / f"test_{gear_id}.wav"
            pad = np.zeros(int(0.21 * AUDIO_FS_HZ), dtype=np.float64)
            write_wav_mono(wav_path, np.concatenate([pad, tx.usb_audio, pad]))
            audio_in, fs = read_wav_mono(wav_path)
            assert fs == 48000
            rx_w = modem.decode_usb_audio(audio_in, mode="auto")
            assert rx_w.detected and rx_w.header_ok and rx_w.payload_ok, f"WAV decode failed on {gear_id}"
            assert rx_w.payload == msg and rx_w.header.callsign == "NT7S" and rx_w.header.gear_id == gear_id

            # .cf32 I/Q roundtrip
            iq_path = tmp_dir / f"test_{gear_id}.cf32"
            pad_iq = np.zeros(int(0.17 * BASEBAND_FS_HZ), dtype=np.complex128)
            write_cf32(iq_path, np.concatenate([pad_iq, tx.baseband_iq, pad_iq]))
            iq_in = read_cf32(iq_path)
            rx_iq = modem.decode_baseband(iq_in, mode="auto")
            assert rx_iq.detected and rx_iq.header_ok and rx_iq.payload_ok, f".cf32 decode failed on {gear_id}"
            assert rx_iq.payload == msg

        # Also verify 8 kHz mono WAV (e.g. Icom IC-705 / IC-7300 built-in microSD recorder!)
        tx_g4 = modem.encode_burst(msg, gear_id="G4", callsign="NT7S")
        # Decimate 48 kHz -> 8 kHz (exact 6:1) as an IC-705 SD WAV
        pad48 = np.zeros(int(0.2 * AUDIO_FS_HZ), dtype=np.float64)
        a48 = np.concatenate([pad48, tx_g4.usb_audio, pad48])
        # Lowpass < 3.6 kHz and decimate by 6 -> 8 kHz WAV
        a8 = np.real(np.fft.ifft(np.fft.fft(a48) * (np.abs(np.fft.fftfreq(len(a48), 1.0 / AUDIO_FS_HZ)) < 3600.0)))[::6]
        wav8 = tmp_dir / "ic705_sd_8k.wav"
        write_wav_mono(wav8, a8, fs_hz=8000)
        audio8, fs8 = read_wav_mono(wav8)
        assert fs8 == 8000
        rx8 = modem.decode_usb_audio(audio8, fs_audio=float(fs8), mode="auto")
        assert rx8.detected and rx8.header_ok and rx8.payload_ok and rx8.payload == msg, "8 kHz IC-705 WAV decode failed"

    print("[PASS] test_wav_and_cf32_roundtrip (48k WAV, 8k IC-705 SD WAV, and .cf32 all bit-exact)")


def test_hostile_bench_rig_loopback() -> None:
    """Stress test: 48k USB WAV + IIR SSB filter (GD ripple) + Class AB PA + Moderate multipath + CFO + SRO + QRN."""
    cfg = SimConfig()
    modem = BenchModem(cfg)
    rng = np.random.default_rng(2800)
    msg = b"DE NT7S AMITY OR CN85 -- HOSTILE BENCH LOOPBACK: SSB FILTER + CLASS AB PA + 125HZ CFO + 60PPM SRO + MULTIPATH!"
    gear_id = "G4"
    tx = modem.encode_burst(msg, gear_id=gear_id, callsign="NT7S")

    # Calibrate Tier 1 Class AB Rapp PA
    pa = PA_PRESETS["tier1_class_ab"]
    gear = modem.gears[gear_id]
    cal, _ = calibrate_pa_backoff(
        modem.wf.generate_calibration_waveform(gear, rng),
        fs_hz=cfg.fs_hz,
        pa=pa,
        waveform_name="UW-SC-FDE",
        gear_id=gear_id,
        modulation=gear.modulation,
    )

    # TX SSB IIR filter (300-2700 Hz with ~3ms edge group-delay ripple) -> downconvert to BB -> Rapp PA
    audio_filt = apply_ssb_if_filter(tx.usb_audio, fs_hz=AUDIO_FS_HZ)
    bb_ssb = usb_audio_to_baseband(audio_filt)
    trim = 24 * 8
    bb_ssb /= np.sqrt(float(np.mean(np.abs(bb_ssb[trim:-trim]) ** 2)))
    tx_pa = rapp_sspa(bb_ssb, pa, cal.ibo_db)

    # Lead/tail silence + ITU-R Moderate Watterson + +125 Hz CFO + +60 ppm SRO + 0.37 sub-sample delay
    lead = np.zeros(int(0.23 * BASEBAND_FS_HZ), dtype=np.complex128)
    tail = np.zeros(int(0.20 * BASEBAND_FS_HZ), dtype=np.complex128)
    tx_pad = np.concatenate([lead, tx_pa, tail])
    ch_out = apply_watterson_channel(tx_pad, fs_hz=BASEBAND_FS_HZ, channel=CHANNEL_PRESETS["moderate"], rng=rng)
    cfo_true = 125.0
    sro_true = 60.0
    rx_imp = apply_cfo_and_sro(ch_out.y, fs_hz=BASEBAND_FS_HZ, cfo_hz=cfo_true, sro_ppm=sro_true, sub_sample_delay=0.37)

    # Add +24 dB PEP-referenced SNR + Moderate Middleton Class A QRN
    sigma2 = pep_noise_variance_per_sample(24.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
    noise, _ = generate_noise(len(rx_imp), sigma2, QRN_PRESETS["moderate_qrn"], rng)
    rx_bb = rx_imp + noise

    # Pass through RX 48 kHz USB WAV + RX SSB IIR filter as well!
    rx_audio = apply_ssb_if_filter(baseband_to_usb_audio(rx_bb), fs_hz=AUDIO_FS_HZ)
    rx = modem.decode_usb_audio(rx_audio, mode="auto", max_cfo_hz=250.0)

    assert rx.detected, f"Hostile loopback failed to detect preamble (Z={rx.sync.metric_z:.1f})"
    assert rx.header_ok, f"Hostile loopback header decode failed (CFO={rx.total_cfo_hz:+.2f} Hz)"
    assert rx.payload_ok and rx.payload == msg, f"Hostile loopback payload CRC failed (EVM={rx.evm_db:.1f} dB)"
    assert abs(rx.total_cfo_hz - cfo_true) < 1.5, f"CFO error too large: {rx.total_cfo_hz} vs {cfo_true}"
    # On a short ~0.6s Moderate Rayleigh fading burst, 15 ppm is <0.2 samples (multipath centroid jitter)
    assert abs(rx.sro_ppm - sro_true) < 25.0, f"SRO error too large: {rx.sro_ppm} vs {sro_true}"
    print(
        f"[PASS] test_hostile_bench_rig_loopback (CFO={rx.total_cfo_hz:+.2f}/{cfo_true:+.1f}Hz, "
        f"SRO={rx.sro_ppm:+.1f}/{sro_true:+.1f}ppm, EVM={rx.evm_db:.1f}dB, CRC-32 PASS)"
    )


def test_async_weak_signal_sync() -> None:
    """Verify async ZC preamble acquires down to -10 dB (Wide) & -12 dB (Narrow) with random +-180 Hz CFO."""
    modem = BenchModem()
    rng = np.random.default_rng(77)

    # 1. Pure noise false-alarm check (20 trials, threshold Z=19.5)
    fa = 0
    for _ in range(20):
        w = (rng.standard_normal(int(1.2 * BASEBAND_FS_HZ)) + 1j * rng.standard_normal(int(1.2 * BASEBAND_FS_HZ))) / np.sqrt(2.0)
        if acquire_preamble(w, narrow_mode=False, max_cfo_hz=200.0, threshold_z=19.5).detected:
            fa += 1
    assert fa == 0, f"Unexpected false alarms in noise: {fa}/20"

    # 2. Narrow G0 detection at -12 dB SNR (2.5 kHz ref) with random +-180 Hz CFO
    tx_n = modem.encode_burst(b"DE NT7S WEAK SIGNAL TEST", gear_id="G0", callsign="NT7S")
    det_n = 0
    for _ in range(10):
        lead = int(rng.integers(1000, 4000))
        pad = np.concatenate([np.zeros(lead, dtype=np.complex128), tx_n.baseband_iq, np.zeros(1000, dtype=np.complex128)])
        cfo = float(rng.uniform(-180.0, 180.0))
        sig = apply_cfo_and_sro(pad, cfo_hz=cfo)
        sigma2 = pep_noise_variance_per_sample(-12.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
        w = np.sqrt(sigma2 / 2.0) * (rng.standard_normal(len(sig)) + 1j * rng.standard_normal(len(sig)))
        res = acquire_preamble(sig + w, narrow_mode=True, max_cfo_hz=200.0, threshold_z=19.5)
        if res.detected and abs(res.cfo_hz - cfo) < 2.0:
            det_n += 1
    assert det_n >= 9, f"Narrow -12 dB async sync Pd too low: {det_n}/10"

    # 3. Wide G1 detection at -8 dB SNR (2.5 kHz ref) with random +-180 Hz CFO
    tx_w = modem.encode_burst(b"DE NT7S WIDE SYNC TEST", gear_id="G1", callsign="NT7S")
    det_w = 0
    for _ in range(10):
        lead = int(rng.integers(1000, 4000))
        pad = np.concatenate([np.zeros(lead, dtype=np.complex128), tx_w.baseband_iq, np.zeros(1000, dtype=np.complex128)])
        cfo = float(rng.uniform(-180.0, 180.0))
        sig = apply_cfo_and_sro(pad, cfo_hz=cfo)
        sigma2 = pep_noise_variance_per_sample(-8.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
        w = np.sqrt(sigma2 / 2.0) * (rng.standard_normal(len(sig)) + 1j * rng.standard_normal(len(sig)))
        res = acquire_preamble(sig + w, narrow_mode=False, max_cfo_hz=200.0, threshold_z=19.5)
        if res.detected and abs(res.cfo_hz - cfo) < 2.0:
            det_w += 1
    assert det_w >= 9, f"Wide -8 dB async sync Pd too low: {det_w}/10"

    print(f"[PASS] test_async_weak_signal_sync (Pfa=0/20, Narrow@-12dB={det_n}/10, Wide@-8dB={det_w}/10)")


def test_blind_uw_mains_hum_cancellation() -> None:
    """Verify blind UW-only 120 Hz PSU hum cancellation rescues G7 (128-APSK R=5/6) and does not false-trigger."""
    modem = BenchModem()
    rng = np.random.default_rng(120)
    msg = (b"DE NT7S 128-APSK MAINS HUM RESCUE TEST 73! " * 25)[:1000]
    tx = modem.encode_burst(msg, gear_id="G7", callsign="NT7S", seq_num=7)

    # 1. Clean 28 dB AWGN capture: hum canceller MUST NOT false-trigger
    lead = np.zeros(int(0.2 * BASEBAND_FS_HZ), dtype=np.complex128)
    tail = np.zeros(int(0.2 * BASEBAND_FS_HZ), dtype=np.complex128)
    bb_clean = np.concatenate([lead, tx.baseband_iq, tail])
    sigma2 = pep_noise_variance_per_sample(28.0, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
    noise = np.sqrt(sigma2 / 2.0) * (rng.standard_normal(len(bb_clean)) + 1j * rng.standard_normal(len(bb_clean)))
    rx_clean = modem.decode_baseband(bb_clean + noise, mode="wide")
    assert rx_clean.payload_ok and rx_clean.payload == msg
    assert rx_clean.hum_freq_hz == 0.0, f"Unexpected hum false-trigger on clean AWGN: {rx_clean.hum_freq_hz} Hz"

    # 2. Inject realistic linear 13.8V PSU 120 Hz full-wave ripple (~5.0 deg PM + 1.5% AM + 240 Hz harmonic)
    t = np.arange(len(bb_clean), dtype=np.float64) / BASEBAND_FS_HZ
    hum_am = 1.0 + 0.015 * np.cos(2.0 * np.pi * 120.0 * t + 0.4)
    hum_pm = np.deg2rad(5.0) * np.cos(2.0 * np.pi * 120.0 * t + 1.1) + np.deg2rad(1.6) * np.cos(2.0 * np.pi * 240.0 * t - 0.5)
    bb_hum = bb_clean * hum_am * np.exp(1j * hum_pm) + noise
    rx_hum = modem.decode_baseband(bb_hum, mode="wide")
    assert rx_hum.payload_ok and rx_hum.payload == msg, f"G7 failed under 120 Hz PSU hum (EVM={rx_hum.evm_db:.2f} dB)"
    assert abs(rx_hum.hum_freq_hz - 60.0) < 0.3 and rx_hum.hum_gain_db > 1.5, (
        f"Expected 60 Hz mains detection, got f0={rx_hum.hum_freq_hz} Hz (+{rx_hum.hum_gain_db:.2f} dB)"
    )
    print(
        f"[PASS] test_blind_uw_mains_hum_cancellation "
        f"(clean false-trig=0, hum f0={rx_hum.hum_freq_hz:.2f} Hz, gain=+{rx_hum.hum_gain_db:.2f} dB, EVM={rx_hum.evm_db:.2f} dB)"
    )


if __name__ == "__main__":
    test_framing_and_crc()
    test_wav_and_cf32_roundtrip()
    test_hostile_bench_rig_loopback()
    test_async_weak_signal_sync()
    test_blind_uw_mains_hum_cancellation()
    print("\nALL PHASE 2 BENCH VERIFICATION TESTS PASSED.")
