#!/usr/bin/env python3
"""CLI runner for the open-hf-2800 Phase 1 quantitative RF/DSP benchmark suite."""

from __future__ import annotations

import os

# Prevent OpenBLAS / OMP thread oversubscription across multiprocessing workers
os.environ.setdefault("OMP_NUM_THREADS", "1")
os.environ.setdefault("OPENBLAS_NUM_THREADS", "1")
os.environ.setdefault("MKL_NUM_THREADS", "1")
os.environ.setdefault("NUMEXPR_NUM_THREADS", "1")

import argparse
import json
from pathlib import Path
import sys

# Ensure local package import works when invoked directly from repo root or sim/
SIM_DIR = Path(__file__).resolve().parent
if str(SIM_DIR) not in sys.path:
    sys.path.insert(0, str(SIM_DIR))

from open_hf_sim.benchmark import calibrate_all_waveforms, run_benchmark_suite
from open_hf_sim.config import SimConfig
from open_hf_sim.plotting import generate_plots, generate_summary_markdown


def main() -> int:
    parser = argparse.ArgumentParser(
        description="open-hf-2800 Phase 1 Simulation Suite (UW-SC-FDE vs W-OFDM + OTFS hook)"
    )
    parser.add_argument(
        "--mode",
        choices=("quick", "full"),
        default="full",
        help="Sweep density: 'quick' (~30s smoke check) or 'full' (15 SNR points, 10 scenarios).",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=SIM_DIR / "results",
        help="Output directory for benchmark_results.json, summary.md, and PNG figures.",
    )
    parser.add_argument("--workers", type=int, default=None, help="Number of worker processes.")
    parser.add_argument("--bursts", type=int, default=None, help="Override max bursts per sweep cell.")
    parser.add_argument("--calibrate-only", action="store_true", help="Run PA backoff calibration only and print table.")
    parser.add_argument("--plot-only", action="store_true", help="Regenerate summary & PNG plots from existing JSON.")
    parser.add_argument("--no-plots", action="store_true", help="Skip Matplotlib plotting (e.g. headless compute host).")
    args = parser.parse_args()

    if args.calibrate_only:
        cfg = SimConfig()
        cals, _ = calibrate_all_waveforms(cfg)
        print(f"{'Waveform':<12} {'PA Tier':<15} {'Gear':<4} {'Mod':<9} {'PAPR99.9':>8} {'IBO':>6} {'OBO':>6} {'Avg W':>7} {'ACPR':>7} {'OBW99':>7}")
        print("-" * 92)
        for (w_k, pa_k, g_id), c in sorted(cals.items()):
            print(
                f"{w_k:<12} {pa_k:<15} {g_id:<4} {c.modulation:<9} "
                f"{c.papr_pre_999_db:7.2f}d {c.ibo_db:6.2f} {c.obo_db:6.2f} "
                f"{c.avg_power_w:6.1f}W {c.acpr_worst_dbc:6.1f}d {c.obw_99_hz:6.0f}Hz"
            )
        return 0

    if args.plot_only:
        json_path = args.out / "benchmark_results.json"
        payload = json.loads(json_path.read_text(encoding="utf-8"))
    else:
        payload = run_benchmark_suite(
            output_dir=args.out,
            mode=args.mode,
            workers=args.workers,
            n_bursts=args.bursts,
        )

    md_path = args.out / "summary.md"
    generate_summary_markdown(payload, md_path)
    print(f"[open-hf-2800] Wrote Markdown summary to {md_path}", flush=True)

    if not args.no_plots:
        figs = generate_plots(payload, args.out)
        for fp in figs:
            print(f"[open-hf-2800] Rendered {fp}", flush=True)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
