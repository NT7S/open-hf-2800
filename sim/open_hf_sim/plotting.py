"""Publication-quality Matplotlib plots and Markdown summary tables for Phase 1 results."""

from __future__ import annotations

from collections import defaultdict
import json
import math
from pathlib import Path
from typing import Any
import numpy as np


def _compute_acm_envelope(
    rows: list[dict[str, Any]],
    scenario_id: str,
    waveform: str,
    snr_grid: list[float],
    gated: bool = False,
) -> tuple[np.ndarray, np.ndarray, list[str]]:
    """Compute ACM gearbox envelope: max net goodput (bps) across gears at each SNR_PEP."""
    by_snr: dict[float, list[dict[str, Any]]] = defaultdict(list)
    for r in rows:
        if r["scenario_id"] == scenario_id and r["waveform"] == waveform:
            by_snr[float(r["snr_pep_db"])].append(r)

    snrs: list[float] = []
    rates: list[float] = []
    best_gears: list[str] = []
    key = "net_goodput_gated_bps" if gated else "net_goodput_bps"

    for s in snr_grid:
        cands = by_snr.get(float(s), [])
        snrs.append(float(s))
        if not cands:
            rates.append(0.0)
            best_gears.append("-")
            continue
        best = max(cands, key=lambda c: float(c[key]))
        rates.append(float(best[key]))
        best_gears.append(str(best["gear_id"]) if best[key] > 0 else "-")

    return np.array(snrs, dtype=np.float64), np.array(rates, dtype=np.float64), best_gears


def _shannon_2500_bps(snr_db: np.ndarray) -> np.ndarray:
    """Reference AWGN Shannon capacity for B = 2400 Hz usable passband (referenced to 2500 Hz noise BW)."""
    snr_lin = (2500.0 / 2400.0) * (10.0 ** (snr_db / 10.0))
    return 2400.0 * np.log2(1.0 + snr_lin)


def generate_summary_markdown(payload: dict[str, Any], out_path: Path) -> str:
    """Generate clean Markdown summary tables for PA calibration, net goodput, QRN blanking, and Turbo-FDE."""
    rows = payload["sweep_results"]
    cals = payload["pa_calibrations"]
    snr_grid = [float(s) for s in payload["meta"]["snr_grid_db"]]
    lines: list[str] = []

    lines.append("# open-hf-2800 Phase 1 Quantitative Benchmark Summary")
    lines.append("")
    lines.append(
        f"- **Mode:** `{payload['meta']['mode']}` | "
        f"**Sample rate:** `{payload['meta']['sim_cfg']['fs_hz']:.0f} Hz` | "
        f"**SNR reference:** `100 W PEP in {payload['meta']['sim_cfg']['ref_noise_bw_hz']:.0f} Hz BW` | "
        f"**Mask:** `2.8 kHz / <= -43.0 dBc ACPR`"
    )
    lines.append(
        f"- **Burst count/cell:** up to `{payload['meta']['bursts_per_point']}` | "
        f"**LDPC:** `N={payload['meta']['sim_cfg']['ldpc_block_bits']}` QC-LDPC (NMS) | "
        f"**Elapsed:** `{payload['meta']['elapsed_sec']} s`"
    )
    lines.append("")

    # --- Table 1: PA Backoff Calibration ---
    lines.append("## 1. Exact Rapp PA Backoff Calibration (100 W PEP, <= −43 dBc ACPR)")
    lines.append("")
    lines.append(
        "| Waveform | PA Tier | Gear | Mod | Pre-PA PAPR (99.9%) | Cal. IBO (dB) | Cal. OBO (dB) | Clean Avg Power (W) | Worst ACPR (dBc) | 99% OBW (Hz) | PA EVM (dB) |"
    )
    lines.append("| :--- | :--- | :---: | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |")
    for c in cals:
        if c["gear_id"] in ("G0", "G2", "G4", "G6", "G7"):
            lines.append(
                f"| {c['waveform_name']} | {c['pa_key']} | {c['gear_id']} | `{c['modulation']}` "
                f"| {c['papr_pre_999_db']:.2f} dB | {c['ibo_db']:.2f} | {c['obo_db']:.2f} "
                f"| **{c['avg_power_w']:.1f} W** | {c['acpr_worst_dbc']:.1f} | {c['obw_99_hz']:.0f} | {c['pa_evm_db']:.1f} |"
            )
    lines.append("")

    # --- Table 2: ACM Net Goodput Envelope at Key PEP-Referenced SNRs ---
    key_snrs = [s for s in (-12.0, -6.0, 0.0, 6.0, 12.0, 18.0, 24.0, 30.0) if s in snr_grid]
    if not key_snrs:
        key_snrs = snr_grid

    lines.append("## 2. ACM Gearbox Net Goodput (bps) vs. PEP-Referenced SNR")
    lines.append("")
    hdr = "| Scenario | Waveform | " + " | ".join(f"{s:+.0f} dB" for s in key_snrs) + " |"
    sep = "| :--- | :--- | " + " | ".join("---:" for _ in key_snrs) + " |"
    lines.append(hdr)
    lines.append(sep)

    for sc in payload["meta"]["scenarios"]:
        sc_id = sc["scenario_id"]
        for wf in sc["waveforms"]:
            snrs_arr, rates_arr, _ = _compute_acm_envelope(rows, sc_id, wf, key_snrs, gated=False)
            vals = " | ".join(f"{r:,.0f}" for r in rates_arr)
            lines.append(f"| {sc['title']} | `{wf}` | {vals} |")
    lines.append("")

    # --- Table 3: Head-to-Head UW-SC-FDE Advantage Summary ---
    lines.append("## 3. Head-to-Head Gain: UW-SC-FDE vs. W-OFDM (Net Goodput Ratio)")
    lines.append("")
    lines.append("| Scenario | Avg Goodput Gain (0 to +24 dB) | Peak Goodput SC-FDE (bps) | Peak Goodput W-OFDM (bps) | G4 Avg TX Power (SC-FDE vs OFDM) |")
    lines.append("| :--- | :---: | :---: | :---: | :---: |")

    cal_lookup = {(c["waveform_key"], c["pa_key"], c["gear_id"]): c for c in cals}
    mid_snrs = [s for s in snr_grid if 0.0 <= s <= 24.0]
    for sc in payload["meta"]["scenarios"]:
        if "uw_sc_fde" in sc["waveforms"] and "w_ofdm" in sc["waveforms"]:
            _, r_sc_mid, _ = _compute_acm_envelope(rows, sc["scenario_id"], "uw_sc_fde", mid_snrs)
            _, r_of_mid, _ = _compute_acm_envelope(rows, sc["scenario_id"], "w_ofdm", mid_snrs)
            _, r_sc_all, _ = _compute_acm_envelope(rows, sc["scenario_id"], "uw_sc_fde", snr_grid)
            _, r_of_all, _ = _compute_acm_envelope(rows, sc["scenario_id"], "w_ofdm", snr_grid)
            gain_pct = 100.0 * (float(np.sum(r_sc_mid)) / max(float(np.sum(r_of_mid)), 1.0) - 1.0)
            p_sc = cal_lookup[("uw_sc_fde", sc["pa_tier"], "G4")]["avg_power_w"]
            p_of = cal_lookup[("w_ofdm", sc["pa_tier"], "G4")]["avg_power_w"]
            lines.append(
                f"| {sc['title']} | **{gain_pct:+.1f}%** | {float(np.max(r_sc_all)):,.0f} | "
                f"{float(np.max(r_of_all)):,.0f} | {p_sc:.1f} W vs {p_of:.1f} W |"
            )
    lines.append("")

    md_text = "\n".join(lines) + "\n"
    out_path.write_text(md_text, encoding="utf-8")
    return md_text


def generate_plots(payload: dict[str, Any], out_dir: Path) -> list[Path]:
    """Render reproducible publication-quality PNG figures from benchmark_results.json."""
    import os
    os.environ.setdefault("MPLCONFIGDIR", "/tmp/matplotlib-open-hf")
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    out_dir.mkdir(parents=True, exist_ok=True)
    rows = payload["sweep_results"]
    cals = payload["pa_calibrations"]
    spectra = payload["spectra_samples"]
    snr_grid = [float(s) for s in payload["meta"]["snr_grid_db"]]
    sc_ids = {sc["scenario_id"] for sc in payload["meta"]["scenarios"]}
    created: list[Path] = []

    plt.rcParams.update(
        {
            "figure.dpi": 150,
            "axes.grid": True,
            "grid.alpha": 0.25,
            "font.size": 9.5,
            "axes.titlesize": 10.5,
            "legend.fontsize": 8.5,
        }
    )

    # --- Figure 1: PA Backoff / Clean Average Power & Post-PA Spectral Mask Compliance ---
    fig, (ax1, ax2) = plt.subplots(1, 2, figsize=(12.2, 4.6))

    # Left: Post-PA Welch PSD at calibrated -43 dBc ACPR (Tier 1 Class AB, G4: 16-APSK vs 16-QAM vs OTFS)
    plot_specs = [
        ("uw_sc_fde|tier1_class_ab|G4", "UW-SC-FDE (16-APSK)", "#2563eb", "-"),
        ("w_ofdm|tier1_class_ab|G4", "W-OFDM (16-QAM)", "#d97706", "--"),
        ("otfs|tier1_class_ab|G4", "OTFS Hook (16-QAM)", "#7c3aed", ":"),
    ]
    for key, lbl, col, ls in plot_specs:
        if key in spectra:
            sp = spectra[key]
            f_khz = np.array(sp["freqs_hz"]) / 1000.0
            ax1.plot(
                f_khz,
                sp["psd_db_hz"],
                label=f"{lbl} ({sp['avg_power_w']:.1f} W avg, ACPR {sp['acpr_worst_dbc']:.1f} dBc)",
                color=col,
                linestyle=ls,
                linewidth=1.6,
            )
    ax1.axvline(-1.4, color="#dc2626", linestyle="--", linewidth=1.0, alpha=0.8)
    ax1.axvline(1.4, color="#dc2626", linestyle="--", linewidth=1.0, alpha=0.8, label="Part 97 2.8 kHz Mask")
    ax1.axhline(-43.0, color="#6b7280", linestyle="-.", linewidth=1.0, alpha=0.8, label="−43 dBc Spurious Ref")
    ax1.set_xlim(-5.0, 5.0)
    ax1.set_ylim(-75, 5)
    ax1.set_xlabel("Baseband Offset Frequency (kHz)")
    ax1.set_ylabel("Relative PSD (dB)")
    ax1.set_title("Tier 1 Class AB Post-PA Spectrum (G4, Calibrated <= −43 dBc)")
    ax1.legend(loc="lower center", framealpha=0.92)

    # Right: Clean Average TX Power (W out of 100 W PEP) across gears for Tier 1 vs Tier 2
    gears_bar = ["G0", "G2", "G4", "G6", "G7"]
    x_pos = np.arange(len(gears_bar))
    width = 0.2
    cal_map = {(c["waveform_key"], c["pa_key"], c["gear_id"]): c["avg_power_w"] for c in cals}
    bars_spec = [
        ("uw_sc_fde", "tier1_class_ab", "UW-SC-FDE (Tier 1 AB)", "#2563eb", -1.5 * width),
        ("w_ofdm", "tier1_class_ab", "W-OFDM (Tier 1 AB)", "#d97706", -0.5 * width),
        ("uw_sc_fde", "tier2_dpd", "UW-SC-FDE (Tier 2 DPD)", "#60a5fa", +0.5 * width),
        ("w_ofdm", "tier2_dpd", "W-OFDM (Tier 2 DPD)", "#fbbf24", +1.5 * width),
    ]
    for w_k, pa_k, lbl, col, dx in bars_spec:
        vals = [cal_map.get((w_k, pa_k, g), 0.0) for g in gears_bar]
        ax2.bar(x_pos + dx, vals, width=width, label=lbl, color=col, edgecolor="#1f2937", linewidth=0.5)
    ax2.set_xticks(x_pos)
    ax2.set_xticklabels(["G0\n(Narrow)", "G2\n(QPSK)", "G4\n(16-ary)", "G6\n(64-ary)", "G7\n(128-ary)"])
    ax2.set_ylabel("Clean Average TX Power (W / 100 W PEP)")
    ax2.set_ylim(0, 95)
    ax2.set_title("Clean Radiated Average Power Meeting −43 dBc ACPR Mask")
    ax2.legend(loc="upper right", framealpha=0.92)

    fig.tight_layout()
    p1 = out_dir / "fig1_pa_calibration_and_spectrum.png"
    fig.savefig(p1)
    plt.close(fig)
    created.append(p1)

    # --- Figure 2: Net Goodput vs PEP-Referenced SNR across AWGN & ITU-R F.1487 Channels (Tier 1 vs Tier 2) ---
    panel_defs = [
        ("awgn_tier1", "awgn_tier2", "AWGN Reference (Clean Ceiling)"),
        ("quiet_tier1", "quiet_tier2", "ITU-R F.1487 Quiet (0.5 ms, 0.1 Hz)"),
        ("moderate_tier1", "moderate_tier2", "ITU-R F.1487 Moderate (1.0 ms, 0.5 Hz)"),
        ("nvis_tier1", "nvis_tier2", "Disturbed NVIS / High-Lat (4.0 ms, 3.0 Hz)"),
    ]
    fig, axes_2d = plt.subplots(2, 2, figsize=(13.2, 8.8), sharex=True, sharey=True)
    axes = axes_2d.ravel()
    snr_dense = np.linspace(min(snr_grid), max(snr_grid), 200)

    for idx, (ax, (s1, s2, title)) in enumerate(zip(axes, panel_defs)):
        ax.plot(snr_dense, _shannon_2500_bps(snr_dense) / 1000.0, color="#9ca3af", linestyle=":", linewidth=1.2, label="AWGN Shannon (2.4 kHz)")
        if s1 in sc_ids:
            xs, ys_sc, _ = _compute_acm_envelope(rows, s1, "uw_sc_fde", snr_grid)
            _, ys_of, _ = _compute_acm_envelope(rows, s1, "w_ofdm", snr_grid)
            ax.plot(xs, ys_sc / 1000.0, "o-", color="#2563eb", linewidth=2.0, markersize=4.5, label="UW-SC-FDE (Tier 1 AB)")
            ax.plot(xs, ys_of / 1000.0, "s--", color="#d97706", linewidth=1.8, markersize=4.5, label="W-OFDM (Tier 1 AB)")
        if s2 in sc_ids:
            xs, ys_sc2, _ = _compute_acm_envelope(rows, s2, "uw_sc_fde", snr_grid)
            _, ys_of2, _ = _compute_acm_envelope(rows, s2, "w_ofdm", snr_grid)
            ax.plot(xs, ys_sc2 / 1000.0, "^-", color="#059669", linewidth=1.8, markersize=4.5, label="UW-SC-FDE (Tier 2 DPD)")
            ax.plot(xs, ys_of2 / 1000.0, "v--", color="#7c3aed", linewidth=1.5, markersize=4.0, label="W-OFDM (Tier 2 DPD)")
        ax.set_title(title)
        if idx >= 2:
            ax.set_xlabel("PEP-Referenced SNR in 2.5 kHz (dB)")
        if idx % 2 == 0:
            ax.set_ylabel("Net Coded Goodput (kbps)")
        ax.set_xlim(min(snr_grid) - 1, max(snr_grid) + 1)
        ax.set_ylim(0, 12.0)
        ax.legend(loc="upper left", framealpha=0.92)

    fig.suptitle("open-hf-2800 Phase 1: ACM Gearbox Net Goodput vs. PEP-Referenced SNR (100 W PEP, <= −43 dBc ACPR)", y=0.995)
    fig.tight_layout()
    p2 = out_dir / "fig2_net_goodput_channels.png"
    fig.savefig(p2, bbox_inches="tight")
    plt.close(fig)
    created.append(p2)

    # --- Figure 3: Uncoded vs Coded BER Curves (Representative Gears on Moderate Tier 1) ---
    ber_sc = "moderate_tier1" if "moderate_tier1" in sc_ids else next(iter(sc_ids))
    fig, (ax_u, ax_c) = plt.subplots(1, 2, figsize=(12.2, 4.6), sharey=True)
    rep_gears = [("G2", "QPSK R1/2", "#2563eb"), ("G4", "16-APSK / 16-QAM R3/4", "#059669"), ("G6", "64-APSK / 64-QAM R5/6", "#dc2626")]
    for g_id, g_lbl, col in rep_gears:
        for wf, ls, mk, wf_lbl in [("uw_sc_fde", "-", "o", "SC-FDE"), ("w_ofdm", "--", "s", "W-OFDM")]:
            pts = sorted(
                [r for r in rows if r["scenario_id"] == ber_sc and r["waveform"] == wf and r["gear_id"] == g_id],
                key=lambda r: r["snr_pep_db"],
            )
            if not pts:
                continue
            xs = [p["snr_pep_db"] for p in pts]
            u_ber = [max(p["uncoded_ber"], 1e-5) for p in pts]
            c_ber = [max(p["coded_ber"], 1e-5) for p in pts]
            ax_u.semilogy(xs, u_ber, linestyle=ls, marker=mk, color=col, markersize=4, linewidth=1.6, label=f"{wf_lbl} {g_id} ({g_lbl})")
            ax_c.semilogy(xs, c_ber, linestyle=ls, marker=mk, color=col, markersize=4, linewidth=1.6, label=f"{wf_lbl} {g_id} ({g_lbl})")

    ax_u.set_title(f"Uncoded BER ({ber_sc})")
    ax_c.set_title(f"QC-LDPC Coded BER ({ber_sc})")
    for ax in (ax_u, ax_c):
        ax.set_xlabel("PEP-Referenced SNR in 2.5 kHz (dB)")
        ax.set_ylim(1e-5, 0.6)
        ax.legend(loc="lower left", fontsize=7.8, framealpha=0.9)
    ax_u.set_ylabel("Bit Error Rate (BER)")
    fig.tight_layout()
    p3 = out_dir / "fig3_ber_uncoded_vs_coded.png"
    fig.savefig(p3)
    plt.close(fig)
    created.append(p3)

    # --- Figure 4: Pre-FFT QRN Blanking & Iterative Turbo-FDE Ablations ---
    fig, (ax_q, ax_t) = plt.subplots(1, 2, figsize=(12.2, 4.6))

    # Left: Middleton Class A QRN Blanker ON vs OFF
    if "moderate_qrn_blanked" in sc_ids and "moderate_qrn_unblanked" in sc_ids:
        for sc_id, lbl_sfx, ls in [
            ("moderate_qrn_blanked", "Pre-FFT Blanker ON", "-"),
            ("moderate_qrn_unblanked", "Blanker OFF", "--"),
        ]:
            for wf, col, mk, w_lbl in [("uw_sc_fde", "#2563eb", "o", "UW-SC-FDE"), ("w_ofdm", "#d97706", "s", "W-OFDM")]:
                xs, ys, _ = _compute_acm_envelope(rows, sc_id, wf, snr_grid)
                ax_q.plot(xs, ys / 1000.0, linestyle=ls, marker=mk, color=col, linewidth=1.8, markersize=4, label=f"{w_lbl} ({lbl_sfx})")
        ax_q.set_title("Middleton Class A Summer 40m QRN (A=0.01, G=0.01)")
        ax_q.set_xlabel("PEP-Referenced SNR in 2.5 kHz (dB)")
        ax_q.set_ylabel("Net Coded Goodput (kbps)")
        ax_q.legend(loc="upper left", framealpha=0.9)

    # Right: Turbo-FDE (3 passes) vs 1-Pass MMSE-FDE on ITU-R Disturbed
    if "disturbed_turbo3" in sc_ids and "disturbed_mmse1_vs_turbo" in sc_ids:
        xs, y_t3, _ = _compute_acm_envelope(rows, "disturbed_turbo3", "uw_sc_fde", snr_grid)
        _, y_m1, _ = _compute_acm_envelope(rows, "disturbed_mmse1_vs_turbo", "uw_sc_fde", snr_grid)
        _, y_of, _ = _compute_acm_envelope(rows, "disturbed_turbo3", "w_ofdm", snr_grid)
        ax_t.plot(xs, y_t3 / 1000.0, "o-", color="#2563eb", linewidth=2.0, markersize=4.5, label="UW-SC-FDE (3-Pass Turbo-FDE)")
        ax_t.plot(xs, y_m1 / 1000.0, "^--", color="#059669", linewidth=1.8, markersize=4.5, label="UW-SC-FDE (1-Pass Linear MMSE)")
        ax_t.plot(xs, y_of / 1000.0, "s:", color="#d97706", linewidth=1.8, markersize=4.5, label="W-OFDM (1-Tap MMSE)")
        ax_t.set_title("ITU-R Disturbed (2 ms, 1 Hz): Turbo-FDE vs 1-Pass MMSE")
        ax_t.set_xlabel("PEP-Referenced SNR in 2.5 kHz (dB)")
        ax_t.set_ylabel("Net Coded Goodput (kbps)")
        ax_t.legend(loc="upper left", framealpha=0.9)
    else:
        ax_t.text(0.5, 0.5, "Run --full for Disturbed Turbo-FDE ablation", ha="center", va="center", transform=ax_t.transAxes)
        ax_t.set_title("ITU-R Disturbed: Turbo-FDE Ablation")

    fig.tight_layout()
    p4 = out_dir / "fig4_qrn_blanking_and_turbo_fde.png"
    fig.savefig(p4)
    plt.close(fig)
    created.append(p4)

    # --- Figure 5: Phase 1B OTFS High-Doppler Crossover (Moderate 0.5 Hz -> NVIS 3 Hz -> Auroral 6 Hz) ---
    otfs_panels = [
        ("moderate_tier2", "ITU-R Moderate (1 ms, 0.5 Hz) — Tier 2 DPD"),
        ("nvis_tier2", "Disturbed NVIS (4 ms, 3.0 Hz) — Tier 2 DPD"),
        ("auroral_tier2", "Severe Auroral (4 ms, 6.0 Hz) — Tier 2 DPD"),
    ]
    if any(sc_id in sc_ids for sc_id, _ in otfs_panels):
        fig, axes = plt.subplots(1, 3, figsize=(15.0, 4.7), sharey=True)
        for ax, (sc_id, title) in zip(axes, otfs_panels):
            if sc_id not in sc_ids:
                continue
            xs, y_sc, _ = _compute_acm_envelope(rows, sc_id, "uw_sc_fde", snr_grid)
            _, y_ot, _ = _compute_acm_envelope(rows, sc_id, "otfs", snr_grid)
            _, y_of, _ = _compute_acm_envelope(rows, sc_id, "w_ofdm", snr_grid)
            ax.plot(xs, y_sc / 1000.0, "o-", color="#2563eb", linewidth=2.0, markersize=4.5, label="UW-SC-FDE (APSK + Turbo-FDE)")
            ax.plot(xs, y_ot / 1000.0, "D-", color="#7c3aed", linewidth=2.0, markersize=4.5, label="Zak-OTFS (Delay-Doppler LMMSE)")
            ax.plot(xs, y_of / 1000.0, "s--", color="#d97706", linewidth=1.6, markersize=4.0, label="W-OFDM (QAM + 1-Tap MMSE)")
            ax.set_title(title)
            ax.set_xlabel("PEP-Referenced SNR in 2.5 kHz (dB)")
            ax.set_xlim(min(snr_grid) - 1, max(snr_grid) + 1)
            ax.set_ylim(0, 7.5)
            ax.legend(loc="upper left", framealpha=0.92)
        axes[0].set_ylabel("Net Coded Goodput (kbps)")
        fig.suptitle("Phase 1B High-Doppler Crossover: UW-SC-FDE vs. Zak-OTFS vs. W-OFDM (100 W PEP, <= −43 dBc ACPR)", y=1.01)
        fig.tight_layout()
        p5 = out_dir / "fig5_otfs_doppler_crossover.png"
        fig.savefig(p5, bbox_inches="tight")
        plt.close(fig)
        created.append(p5)

    # --- Figure 6: Phase 1B Tier 2 SDR 2x2 Dual-Pol HF MIMO vs 1x1 (Same 100 W Total PEP & 2.8 kHz Mask) ---
    mimo_panels = [
        ("awgn_tier2", "AWGN Dual-Pol (Clean Ceiling)"),
        ("quiet_tier2", "ITU-R Quiet (0.5 ms, 0.1 Hz, rho=0.25)"),
        ("moderate_tier2", "ITU-R Moderate (1.0 ms, 0.5 Hz, rho=0.25)"),
    ]
    if any(sc_id in sc_ids for sc_id, _ in mimo_panels):
        fig, axes = plt.subplots(1, 3, figsize=(15.0, 4.7), sharey=True)
        for ax, (sc_id, title) in zip(axes, mimo_panels):
            if sc_id not in sc_ids:
                continue
            xs, y_mimo, _ = _compute_acm_envelope(rows, sc_id, "mimo_2x2", snr_grid)
            _, y_sc, _ = _compute_acm_envelope(rows, sc_id, "uw_sc_fde", snr_grid)
            _, y_of, _ = _compute_acm_envelope(rows, sc_id, "w_ofdm", snr_grid)
            ax.plot(xs, y_mimo / 1000.0, "^-", color="#059669", linewidth=2.2, markersize=5.0, label="2x2 Dual-Pol MIMO UW-SC-FDE (50W+50W)")
            ax.plot(xs, y_sc / 1000.0, "o-", color="#2563eb", linewidth=1.8, markersize=4.2, label="1x1 UW-SC-FDE (100W PEP)")
            ax.plot(xs, y_of / 1000.0, "s--", color="#d97706", linewidth=1.5, markersize=3.8, label="1x1 W-OFDM (100W PEP)")
            ax.set_title(title)
            ax.set_xlabel("Total Station PEP-Referenced SNR in 2.5 kHz (dB)")
            ax.set_xlim(min(snr_grid) - 1, max(snr_grid) + 1)
            ax.set_ylim(0, 19.5)
            ax.legend(loc="upper left", framealpha=0.92)
        axes[0].set_ylabel("Net Coded Goodput (kbps)")
        fig.suptitle("Phase 1B Tier 2 SDR Extension: 2x2 Dual-Pol HF MIMO inside 2.8 kHz (100 W Total PEP, <= −43 dBc ACPR)", y=1.01)
        fig.tight_layout()
        p6 = out_dir / "fig6_mimo_2x2_dual_pol.png"
        fig.savefig(p6, bbox_inches="tight")
        plt.close(fig)
        created.append(p6)

    return created
