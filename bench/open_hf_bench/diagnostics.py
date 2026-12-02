"""4-panel publication-grade Bench RF Loopback Diagnostic Report plotter."""

from __future__ import annotations

import os
from pathlib import Path
import numpy as np

from .modem import RxResult, TxResult


def render_bench_diagnostic_png(
    rx: RxResult,
    out_path: Path,
    tx: TxResult | None = None,
    title: str = "open-hf-2800 Phase 2 Bench RF Loopback Report",
) -> Path:
    """Render a 4-panel bench diagnostic PNG (Spectrum/Mask, Sync Peak, |H(f)|+Group Delay, Constellation)."""
    os.environ.setdefault("MPLCONFIGDIR", "/tmp/matplotlib-open-hf")
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    out_path.parent.mkdir(parents=True, exist_ok=True)
    plt.rcParams.update({"figure.dpi": 150, "axes.grid": True, "grid.alpha": 0.25, "font.size": 9.0})
    fig, axes = plt.subplots(2, 2, figsize=(12.6, 8.6))
    ax_spec, ax_sync, ax_ch, ax_con = axes.ravel()

    # --- Panel 1: RF Spectrum vs Part 97 2.8 kHz / -43 dBc Mask ---
    spec_rx = rx.rx_spectrum
    ax_spec.plot(spec_rx.freqs_hz / 1000.0, spec_rx.psd_db_hz, color="#2563eb", linewidth=1.4, label=f"RX Capture (OBW99 {spec_rx.obw_99_hz:.0f} Hz)")
    if tx is not None:
        ax_spec.plot(
            tx.spectrum.freqs_hz / 1000.0,
            tx.spectrum.psd_db_hz,
            color="#059669",
            linestyle="--",
            linewidth=1.3,
            alpha=0.85,
            label=f"TX Pre-PA (OBW99 {tx.spectrum.obw_99_hz:.0f} Hz, ACPR {tx.spectrum.acpr_worst_dbc:.1f} dBc)",
        )
    bw_half = 0.25 if (rx.header and rx.header.narrow_mode) else 1.4
    ax_spec.axvline(-bw_half, color="#dc2626", linestyle="--", linewidth=1.0)
    ax_spec.axvline(+bw_half, color="#dc2626", linestyle="--", linewidth=1.0, label=f"Part 97 Mask ({2*bw_half:.1f} kHz)")
    ax_spec.axhline(-43.0, color="#6b7280", linestyle="-.", linewidth=1.0, label="−43 dBc Spurious Ref")
    ax_spec.set_xlim(-4.8, 4.8)
    ax_spec.set_ylim(-75, 5)
    ax_spec.set_xlabel("Baseband Offset Frequency (kHz)")
    ax_spec.set_ylabel("Relative PSD (dB)")
    ax_spec.set_title("1. Baseband RF Spectrum & Part 97 Mask")
    ax_spec.legend(loc="lower center", fontsize=8.0, framealpha=0.9)

    # --- Panel 2: Async Preamble Matched-Filter Sync Peak ---
    if len(rx.sync.corr_profile) > 1:
        ax_sync.plot(rx.sync.corr_time_ms, rx.sync.corr_profile, color="#7c3aed", linewidth=1.6, label="CFAR Sync Statistic Z")
        ax_sync.axhline(rx.sync.threshold_z, color="#dc2626", linestyle="--", linewidth=1.1, label=f"Threshold Z = {rx.sync.threshold_z:.1f}")
        ax_sync.set_xlabel("Timing Offset Relative to Peak (ms)")
        ax_sync.set_ylabel("Normalized Correlation Z")
        ax_sync.set_title(
            f"2. Async ZC Preamble Acquisition (Z={rx.sync.metric_z:.1f}, Coarse CFO={rx.sync.cfo_hz:+.2f} Hz)"
        )
        ax_sync.legend(loc="upper right", fontsize=8.0)
    else:
        ax_sync.text(0.5, 0.5, "No Preamble Detected", ha="center", va="center", transform=ax_sync.transAxes)
        ax_sync.set_title("2. Async Preamble Acquisition")

    # --- Panel 3: Estimated Channel |H(f)| & Group Delay (SSB Filter + Multipath) ---
    if len(rx.ch_freqs_hz) > 4:
        f_khz = rx.ch_freqs_hz / 1000.0
        H = rx.ch_H_mean
        mag_db = 20.0 * np.log10(np.maximum(np.abs(H), 1e-6))
        mag_db -= float(np.median(mag_db))
        ax_ch.plot(f_khz, mag_db, color="#2563eb", linewidth=1.7, label="|H(f)| Magnitude (dB)")
        ax_ch.set_xlabel("Baseband Frequency (kHz)")
        ax_ch.set_ylabel("Normalized |H(f)| (dB)", color="#2563eb")
        ax_ch.set_ylim(-24, 8)

        # Group delay = -d(unwrap(angle(H))) / (2*pi*df) in ms
        df_hz = float(rx.ch_freqs_hz[1] - rx.ch_freqs_hz[0])
        phase = np.unwrap(np.angle(H))
        gd_ms = -np.gradient(phase, df_hz) / (2.0 * np.pi) * 1000.0
        gd_ms -= float(np.median(gd_ms))
        ax_gd = ax_ch.twinx()
        ax_gd.plot(f_khz, gd_ms, color="#d97706", linestyle="--", linewidth=1.4, label="Relative Group Delay (ms)")
        ax_gd.set_ylabel("Relative Group Delay (ms)", color="#d97706")
        ax_gd.set_ylim(-6.0, 6.0)
        ax_ch.set_title("3. Blind UW-Estimated Channel |H(f)| & Group Delay")
        # Combined legend
        h1, l1 = ax_ch.get_legend_handles_labels()
        h2, l2 = ax_gd.get_legend_handles_labels()
        ax_ch.legend(h1 + h2, l1 + l2, loc="lower center", fontsize=8.0, framealpha=0.9)
    else:
        ax_ch.text(0.5, 0.5, "No Channel Estimate", ha="center", va="center", transform=ax_ch.transAxes)
        ax_ch.set_title("3. Estimated Channel Response")

    # --- Panel 4: Equalized Constellation & Link Telemetry Summary ---
    if len(rx.eq_symbols) > 0:
        ax_con.scatter(rx.eq_symbols.real, rx.eq_symbols.imag, s=9, alpha=0.55, color="#2563eb", edgecolors="none")
        lim = max(1.6, float(np.quantile(np.abs(rx.eq_symbols), 0.995)) * 1.15)
        ax_con.set_xlim(-lim, lim)
        ax_con.set_ylim(-lim, lim)
        ax_con.set_aspect("equal", adjustable="box")
        ax_con.axhline(0, color="#9ca3af", linewidth=0.7)
        ax_con.axvline(0, color="#9ca3af", linewidth=0.7)
    status = "CRC-32 PASS" if rx.payload_ok else ("HDR OK / CRC FAIL" if rx.header_ok else "SYNC FAIL")
    badge_col = "#16a34a" if rx.payload_ok else "#dc2626"
    gear_txt = f"{rx.header.gear_id} ({rx.header.callsign})" if rx.header else "N/A"
    hum_line = f"\nHum Cancel: {rx.hum_freq_hz:.1f} Hz (+{rx.hum_gain_db:.1f} dB)" if rx.hum_freq_hz > 0.0 else ""
    info_box = (
        f"Status: {status}\n"
        f"Gear / ID: {gear_txt}\n"
        f"Total CFO: {rx.total_cfo_hz:+.2f} Hz\n"
        f"Est. SRO:  {rx.sro_ppm:+.1f} ppm\n"
        f"Est. SNR:  {rx.est_snr_db:+.1f} dB\n"
        f"Post-EQ EVM: {rx.evm_db:.1f} dB{hum_line}"
    )
    ax_con.text(
        0.03,
        0.97,
        info_box,
        transform=ax_con.transAxes,
        va="top",
        ha="left",
        fontsize=8.2,
        family="monospace",
        bbox={"boxstyle": "round,pad=0.35", "facecolor": "white", "edgecolor": badge_col, "alpha": 0.92, "linewidth": 1.4},
    )
    ax_con.set_xlabel("In-Phase (I)")
    ax_con.set_ylabel("Quadrature (Q)")
    ax_con.set_title("4. Equalized Payload Constellation (Post Turbo-FDE)")

    fig.suptitle(title, y=0.995, fontsize=11.5)
    fig.tight_layout()
    fig.savefig(out_path, bbox_inches="tight")
    plt.close(fig)
    return out_path
