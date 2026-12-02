#!/usr/bin/env python3
"""open-hf-2800 Phase 2 Bench RF Loopback & Async Sync WAV/IQ CLI."""

from __future__ import annotations

import argparse
from pathlib import Path
import sys
import numpy as np

BENCH_DIR = Path(__file__).resolve().parent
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
from open_hf_bench.diagnostics import render_bench_diagnostic_png
from open_hf_bench.impairments import apply_cfo_and_sro, apply_ssb_if_filter
from open_hf_bench.modem import BenchModem
from open_hf_bench.sync import acquire_preamble
from open_hf_sim.channels import apply_watterson_channel, generate_noise, pep_noise_variance_per_sample
from open_hf_sim.config import BlankerConfig, CHANNEL_PRESETS, PA_PRESETS, QRN_PRESETS, SimConfig
from open_hf_sim.filters import measure_spectrum_and_acpr
from open_hf_sim.pa import calibrate_pa_backoff, measure_papr, rapp_sspa


def cmd_tx(args: argparse.Namespace) -> int:
    modem = BenchModem()
    if args.file:
        payload = args.file.read_bytes()
    else:
        payload = args.message.encode("utf-8")

    tx = modem.encode_burst(
        payload=payload,
        gear_id=args.gear,
        callsign=args.callsign,
        seq_num=args.seq,
        carrier_hz=args.carrier_hz,
    )

    if args.wav:
        lead = np.zeros(int(round(args.lead_ms * 1e-3 * AUDIO_FS_HZ)), dtype=np.float64)
        tail = np.zeros(int(round(args.tail_ms * 1e-3 * AUDIO_FS_HZ)), dtype=np.float64)
        write_wav_mono(args.wav, np.concatenate([lead, tx.usb_audio, tail]), fs_hz=int(AUDIO_FS_HZ))
        print(f"[TX] Wrote 48 kHz USB-DATA WAV: {args.wav}")

    if args.iq:
        lead = np.zeros(int(round(args.lead_ms * 1e-3 * BASEBAND_FS_HZ)), dtype=np.complex128)
        tail = np.zeros(int(round(args.tail_ms * 1e-3 * BASEBAND_FS_HZ)), dtype=np.complex128)
        write_cf32(args.iq, np.concatenate([lead, tx.baseband_iq, tail]))
        print(f"[TX] Wrote 19.2 kHz .cf32 I/Q: {args.iq}")

    print(
        f"[TX] Gear={tx.header.gear_id} Call={tx.header.callsign} Payload={len(payload)}B "
        f"Blocks={tx.header.n_payload_blocks} Dur={tx.duration_sec:.2f}s "
        f"PAPR99.9={tx.papr_999_db:.2f}dB OBW99={tx.spectrum.obw_99_hz:.0f}Hz ACPR={tx.spectrum.acpr_worst_dbc:.1f}dBc"
    )
    return 0


def cmd_rx(args: argparse.Namespace) -> int:
    modem = BenchModem()
    if args.wav:
        audio, fs = read_wav_mono(args.wav)
        rx = modem.decode_usb_audio(audio, fs_audio=float(fs), carrier_hz=args.carrier_hz, mode=args.mode, max_cfo_hz=args.max_cfo)
    elif args.iq:
        iq = read_cf32(args.iq)
        rx = modem.decode_baseband(iq, mode=args.mode, max_cfo_hz=args.max_cfo)
    else:
        raise SystemExit("Provide either --wav or --iq")

    hum_str = f" | HumCancel={rx.hum_freq_hz:.1f}Hz (+{rx.hum_gain_db:.1f}dB)" if rx.hum_freq_hz > 0.0 else ""
    print(
        f"[RX] Detected={rx.detected} (Z={rx.sync.metric_z:.1f}) | HeaderOK={rx.header_ok} | "
        f"PayloadOK={rx.payload_ok} | CFO={rx.total_cfo_hz:+.2f} Hz | SRO={rx.sro_ppm:+.1f} ppm | "
        f"SNR={rx.est_snr_db:+.1f} dB | EVM={rx.evm_db:.1f} dB{hum_str}"
    )
    if rx.header:
        print(f"[RX] Station ID (§97.119): {rx.header.callsign} | Gear={rx.header.gear_id} | Bytes={rx.header.payload_len}")
    if rx.payload_ok:
        if args.out:
            args.out.write_bytes(rx.payload)
            print(f"[RX] Saved decoded payload to {args.out}")
        else:
            try:
                print(f"[RX] Message: {rx.payload.decode('utf-8')}")
            except UnicodeDecodeError:
                print(f"[RX] Binary payload ({len(rx.payload)} bytes)")
    if args.plot:
        render_bench_diagnostic_png(rx, args.plot)
        print(f"[RX] Rendered diagnostic plot: {args.plot}")
    return 0 if rx.payload_ok else 1


def cmd_loopback(args: argparse.Namespace) -> int:
    """Full synthetic bench rig loopback: TX -> 48k USB WAV -> SSB IIR filter -> Rapp PA -> Watterson -> QRN -> CFO+SRO -> Blind RX."""
    cfg = SimConfig()
    modem = BenchModem(cfg)
    rng = np.random.default_rng(args.seed)
    payload = args.message.encode("utf-8")

    tx = modem.encode_burst(payload=payload, gear_id=args.gear, callsign=args.callsign, carrier_hz=args.carrier_hz)

    # Calibrate Rapp PA to <= -43.2 dBc ACPR
    pa = PA_PRESETS[args.pa_tier]
    gear = modem.gears[args.gear.upper()]
    cal, _ = calibrate_pa_backoff(
        modem.wf.generate_calibration_waveform(gear, rng),
        fs_hz=cfg.fs_hz,
        pa=pa,
        waveform_name="UW-SC-FDE",
        gear_id=gear.gear_id,
        modulation=gear.modulation,
        mask_bw_hz=500.0 if gear.narrow_mode else 2800.0,
    )

    # Pass through real 48 kHz USB-DATA WAV chain + optional IIR SSB filter (with group-delay ripple!)
    audio_tx = tx.usb_audio
    if args.ssb_filter:
        audio_tx = apply_ssb_if_filter(audio_tx, fs_hz=AUDIO_FS_HZ)
    bb_post_ssb = usb_audio_to_baseband(audio_tx, fs_audio=AUDIO_FS_HZ, fs_bb=BASEBAND_FS_HZ, carrier_hz=args.carrier_hz)
    # Normalize RMS before PA drive
    trim = 24 * (48 if gear.narrow_mode else 8)
    steady = bb_post_ssb[trim:-trim] if len(bb_post_ssb) > 2 * trim else bb_post_ssb
    bb_post_ssb /= max(np.sqrt(float(np.mean(steady.real ** 2 + steady.imag ** 2))), 1e-12)

    # Rapp PA at calibrated IBO
    tx_pa = rapp_sspa(bb_post_ssb, pa, cal.ibo_db)
    # Pad arbitrary lead/tail silence before channel + noise
    lead_s = int(round(args.lead_ms * 1e-3 * BASEBAND_FS_HZ))
    tail_s = int(round(args.tail_ms * 1e-3 * BASEBAND_FS_HZ))
    tx_padded = np.concatenate([np.zeros(lead_s, dtype=np.complex128), tx_pa, np.zeros(tail_s, dtype=np.complex128)])

    # Watterson multipath + CFO + SRO + fractional sub-sample offset
    ch = CHANNEL_PRESETS[args.channel]
    ch_out = apply_watterson_channel(tx_padded, fs_hz=BASEBAND_FS_HZ, channel=ch, rng=rng)
    rx_imp = apply_cfo_and_sro(
        ch_out.y,
        fs_hz=BASEBAND_FS_HZ,
        cfo_hz=args.cfo,
        sro_ppm=args.sro,
        sub_sample_delay=args.sub_delay,
    )

    # Add PEP-referenced noise + optional Middleton Class A QRN
    qrn = QRN_PRESETS[args.qrn]
    sigma2 = pep_noise_variance_per_sample(args.snr, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=cfg.ref_noise_bw_hz)
    noise, _ = generate_noise(len(rx_imp), sigma2, qrn, rng)
    rx_bb = rx_imp + noise

    # Optional RX SSB audio passband filter on the receiver side too
    if args.wav_roundtrip:
        rx_wav_audio = baseband_to_usb_audio(rx_bb, carrier_hz=args.carrier_hz)
        if args.ssb_filter:
            rx_wav_audio = apply_ssb_if_filter(rx_wav_audio, fs_hz=AUDIO_FS_HZ)
        rx = modem.decode_usb_audio(rx_wav_audio, carrier_hz=args.carrier_hz, mode="auto", max_cfo_hz=250.0)
    else:
        rx = modem.decode_baseband(rx_bb, mode="auto", max_cfo_hz=250.0)

    print(
        f"[LOOPBACK] Gear={args.gear} Ch={args.channel} PA={args.pa_tier} ({cal.avg_power_w:.1f}W) "
        f"SNR_PEP={args.snr:+.1f}dB | Injected CFO={args.cfo:+.1f}Hz SRO={args.sro:+.1f}ppm SSB_Filter={args.ssb_filter}"
    )
    print(
        f"[LOOPBACK] Detected={rx.detected} (Z={rx.sync.metric_z:.1f}) | HeaderOK={rx.header_ok} | "
        f"PayloadOK={rx.payload_ok} | Meas CFO={rx.total_cfo_hz:+.2f}Hz (err {rx.total_cfo_hz - args.cfo:+.2f}Hz) | "
        f"Meas SRO={rx.sro_ppm:+.1f}ppm (err {rx.sro_ppm - args.sro:+.1f}ppm) | EVM={rx.evm_db:.1f}dB"
    )
    if rx.payload_ok:
        print(f"[LOOPBACK] Decoded ({rx.header.callsign}): {rx.payload.decode('utf-8', errors='replace')}")

    if args.plot:
        title = (
            f"open-hf-2800 Bench Loopback: {args.gear} | {args.channel} | {args.pa_tier} | "
            f"SNR={args.snr:+.0f} dB | CFO={args.cfo:+.0f} Hz | SRO={args.sro:+.0f} ppm"
        )
        render_bench_diagnostic_png(rx, args.plot, tx=tx, title=title)
        print(f"[LOOPBACK] Saved diagnostic PNG: {args.plot}")

    return 0 if rx.payload_ok else 1


def cmd_analyze(args: argparse.Namespace) -> int:
    if args.wav:
        audio, fs = read_wav_mono(args.wav)
        bb = usb_audio_to_baseband(audio, fs_audio=float(fs), fs_bb=BASEBAND_FS_HZ, carrier_hz=args.carrier_hz)
    else:
        bb = read_cf32(args.iq)
    # Trim leading/trailing silence (> 10% of RMS)
    rms = np.sqrt(float(np.mean(bb.real ** 2 + bb.imag ** 2)))
    active = np.where(np.abs(bb) > 0.1 * rms)[0]
    if len(active) > 1024:
        bb = bb[active[0] : active[-1]]
    papr999, papr_pk = measure_papr(bb)
    spec = measure_spectrum_and_acpr(bb, fs_hz=BASEBAND_FS_HZ, mask_bw_hz=args.mask_bw)
    print(
        f"[ANALYZE] Samples={len(bb)} ({len(bb)/BASEBAND_FS_HZ:.2f}s) | PAPR99.9={papr999:.2f}dB (Peak={papr_pk:.2f}dB) | "
        f"OBW99={spec.obw_99_hz:.0f}Hz | ACPR={spec.acpr_worst_dbc:.1f}dBc (L={spec.acpr_lower_dbc:.1f}, U={spec.acpr_upper_dbc:.1f})"
    )
    return 0


def cmd_verify_sync(args: argparse.Namespace) -> int:
    """Measure async preamble Pd & Pfa from -12 to 0 dB SNR with random +-200 Hz CFO."""
    cfg = SimConfig()
    modem = BenchModem(cfg)
    rng = np.random.default_rng(args.seed)

    # False alarm check on pure noise trials
    fa = 0
    for _ in range(args.noise_trials):
        n_samp = int(round(1.5 * BASEBAND_FS_HZ))
        w = (rng.standard_normal(n_samp) + 1j * rng.standard_normal(n_samp)) / np.sqrt(2.0)
        res = acquire_preamble(w, fs_hz=BASEBAND_FS_HZ, narrow_mode=args.narrow, max_cfo_hz=200.0, threshold_z=args.threshold)
        if res.detected:
            fa += 1
    print(f"[SYNC] Noise-only Pfa ({'Narrow' if args.narrow else 'Wide'}): {fa}/{args.noise_trials} = {fa/args.noise_trials:.4f} (threshold Z={args.threshold})")

    gear_id = "G0" if args.narrow else "G1"
    tx = modem.encode_burst(b"CQ CQ DE NT7S OPEN-HF-2800 SYNC TEST", gear_id=gear_id, callsign="NT7S")
    ch = CHANNEL_PRESETS[args.channel]
    print(f"{'SNR_2.5k':>9} | {'Pd':>7} | {'Mean Z':>8} | {'CFO RMSE (Hz)':>14} | {'Time RMSE (sym)':>15}")
    print("-" * 64)
    baud = 400.0 if args.narrow else 2400.0
    sps = int(round(BASEBAND_FS_HZ / baud))

    for snr_db in (-12.0, -10.0, -8.0, -6.0, -3.0, 0.0):
        det = 0
        zs = []
        cfo_errs = []
        t_errs = []
        for _ in range(args.trials):
            lead = int(rng.integers(1500, 6000))
            tail = 2000
            sig_pad = np.concatenate([np.zeros(lead, dtype=np.complex128), tx.baseband_iq, np.zeros(tail, dtype=np.complex128)])
            ch_out = apply_watterson_channel(sig_pad, fs_hz=BASEBAND_FS_HZ, channel=ch, rng=rng)
            cfo_true = float(rng.uniform(-200.0, 200.0))
            sig_cfo = apply_cfo_and_sro(ch_out.y, fs_hz=BASEBAND_FS_HZ, cfo_hz=cfo_true)
            # Note: tx.baseband_iq is unit RMS (reference SNR_2.5k = E[|x|^2] / (N0 * 2500))
            sigma2 = pep_noise_variance_per_sample(snr_db, fs_hz=BASEBAND_FS_HZ, ref_noise_bw_hz=2500.0)
            w = np.sqrt(sigma2 / 2.0) * (rng.standard_normal(len(sig_cfo)) + 1j * rng.standard_normal(len(sig_cfo)))
            res = acquire_preamble(sig_cfo + w, fs_hz=BASEBAND_FS_HZ, narrow_mode=args.narrow, max_cfo_hz=220.0, threshold_z=args.threshold)
            zs.append(res.metric_z)
            if res.detected:
                det += 1
                cfo_errs.append(res.cfo_hz - cfo_true)
                # True preamble[0] sample inside tx.baseband_iq sits at RRC filter half-delay = 12 * sps
                true_start = lead + 12 * sps
                t_errs.append((res.start_sample_bb - true_start) / float(sps))
        cfo_rmse = float(np.sqrt(np.mean(np.square(cfo_errs)))) if cfo_errs else float("nan")
        t_rmse = float(np.sqrt(np.mean(np.square(t_errs)))) if t_errs else float("nan")
        print(f"{snr_db:+7.1f}dB | {100*det/args.trials:6.1f}% | {np.mean(zs):8.1f} | {cfo_rmse:14.2f} | {t_rmse:15.2f}")
    return 0


def main() -> int:
    p = argparse.ArgumentParser(description="open-hf-2800 Phase 2 Bench RF Loopback & Async Sync Modem CLI")
    sub = p.add_subparsers(dest="cmd", required=True)

    pt = sub.add_parser("tx", help="Generate a 48 kHz USB-DATA WAV and/or 19.2 kHz .cf32 I/Q burst")
    pt.add_argument("--gear", default="G4", help="Gear ID (G0..G7)")
    pt.add_argument("--callsign", default="NT7S", help="Station callsign for mandatory §97.119 ID")
    pt.add_argument("--message", default="CQ CQ DE NT7S OPEN-HF-2800 BENCH TEST", help="UTF-8 text payload")
    pt.add_argument("--file", type=Path, default=None, help="Read binary payload from file instead of --message")
    pt.add_argument("--seq", type=int, default=1)
    pt.add_argument("--carrier-hz", type=float, default=USB_CARRIER_HZ)
    pt.add_argument("--lead-ms", type=float, default=200.0)
    pt.add_argument("--tail-ms", type=float, default=200.0)
    pt.add_argument("--wav", type=Path, default=None, help="Output 48 kHz mono WAV path")
    pt.add_argument("--iq", type=Path, default=None, help="Output 19.2 kHz .cf32 complex I/Q path")

    pr = sub.add_parser("rx", help="Blindly acquire and decode a recorded WAV or .cf32 I/Q burst")
    pr.add_argument("--wav", type=Path, default=None)
    pr.add_argument("--iq", type=Path, default=None)
    pr.add_argument("--carrier-hz", type=float, default=USB_CARRIER_HZ)
    pr.add_argument("--mode", choices=("auto", "wide", "narrow"), default="auto")
    pr.add_argument("--max-cfo", type=float, default=250.0)
    pr.add_argument("--out", type=Path, default=None, help="Write decoded payload bytes to file")
    pr.add_argument("--plot", type=Path, default=None, help="Render 4-panel bench diagnostic PNG")

    pl = sub.add_parser("loopback", help="Synthetic end-to-end bench rig loopback (SSB filter + PA + CFO + SRO + channel)")
    pl.add_argument("--gear", default="G4")
    pl.add_argument("--callsign", default="NT7S")
    pl.add_argument("--message", default="DE NT7S OPEN-HF-2800 PHASE 2 BENCH RF LOOPBACK VERIFICATION — 73!")
    pl.add_argument("--channel", default="moderate", choices=tuple(CHANNEL_PRESETS.keys()))
    pl.add_argument("--pa-tier", default="tier1_class_ab", choices=tuple(PA_PRESETS.keys()))
    pl.add_argument("--qrn", default="clean", choices=tuple(QRN_PRESETS.keys()))
    pl.add_argument("--snr", type=float, default=20.0, help="PEP-referenced SNR in 2.5 kHz (dB)")
    pl.add_argument("--cfo", type=float, default=115.0, help="Injected VFO CFO (Hz)")
    pl.add_argument("--sro", type=float, default=55.0, help="Injected soundcard SRO (ppm)")
    pl.add_argument("--sub-delay", type=float, default=0.37, help="Fractional sample delay")
    pl.add_argument("--lead-ms", type=float, default=240.0)
    pl.add_argument("--tail-ms", type=float, default=200.0)
    pl.add_argument("--carrier-hz", type=float, default=USB_CARRIER_HZ)
    pl.add_argument("--ssb-filter", action="store_true", default=True)
    pl.add_argument("--no-ssb-filter", dest="ssb_filter", action="store_false")
    pl.add_argument("--wav-roundtrip", action="store_true", default=True)
    pl.add_argument("--plot", type=Path, default=None)
    pl.add_argument("--seed", type=int, default=2800)

    pa_cmd = sub.add_parser("analyze", help="Measure PAPR, 99%% OBW, and ACPR on a captured WAV or .cf32")
    pa_cmd.add_argument("--wav", type=Path, default=None)
    pa_cmd.add_argument("--iq", type=Path, default=None)
    pa_cmd.add_argument("--carrier-hz", type=float, default=USB_CARRIER_HZ)
    pa_cmd.add_argument("--mask-bw", type=float, default=2800.0)

    ps = sub.add_parser("verify-sync", help="Verify async preamble Pd / Pfa down to -12 dB SNR with random +-200 Hz CFO")
    ps.add_argument("--narrow", action="store_true", help="Test 400 baud narrow preamble instead of 2400 baud wide")
    ps.add_argument("--channel", default="awgn", choices=tuple(CHANNEL_PRESETS.keys()))
    ps.add_argument("--trials", type=int, default=25)
    ps.add_argument("--noise-trials", type=int, default=40)
    ps.add_argument("--threshold", type=float, default=19.5)
    ps.add_argument("--seed", type=int, default=2800)

    args = p.parse_args()
    if args.cmd == "tx":
        return cmd_tx(args)
    if args.cmd == "rx":
        return cmd_rx(args)
    if args.cmd == "loopback":
        return cmd_loopback(args)
    if args.cmd == "analyze":
        return cmd_analyze(args)
    if args.cmd == "verify-sync":
        return cmd_verify_sync(args)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
