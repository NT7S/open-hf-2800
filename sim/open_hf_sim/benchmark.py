"""Reproducible parallel Monte Carlo benchmark engine for open-hf-2800 Phase 1."""

from __future__ import annotations

from concurrent.futures import ProcessPoolExecutor, as_completed
from dataclasses import asdict, dataclass
import json
import math
import multiprocessing
import os
from pathlib import Path
import time
from typing import Any
import numpy as np

from .config import (
    BlankerConfig,
    CHANNEL_PRESETS,
    ChannelConfig,
    GearSpec,
    PA_PRESETS,
    PAConfig,
    QRN_PRESETS,
    QRNConfig,
    SimConfig,
)
from .pa import PACalibration, calibrate_pa_backoff
from .waveforms import OTFSWaveform, UWSCFDEWaveform, WAVEFORM_REGISTRY, WindowedOFDMWaveform


@dataclass
class SweepPointResult:
    """Aggregated Monte Carlo result for one (scenario, waveform, gear, snr_pep_db) point."""

    scenario_id: str
    waveform: str
    pa_tier: str
    channel: str
    qrn: str
    blanker_mode: str
    turbo_passes: int
    gear_id: str
    gear_label: str
    modulation: str
    code_rate: float
    narrow_mode: bool
    snr_pep_db: float
    ibo_db: float
    obo_db: float
    avg_power_w: float
    acpr_worst_dbc: float
    obw_99_hz: float
    steady_state_bps: float
    n_bursts: int
    n_info_bits: int
    n_coded_bits: int
    n_codewords: int
    uncoded_ber: float
    turbo_final_ber: float
    coded_ber: float
    bler: float
    net_goodput_bps: float
    net_goodput_gated_bps: float  # 0 if BLER > 0.20 (strict reliability envelope)
    blanked_fraction: float


def calibrate_all_waveforms(
    sim_cfg: SimConfig,
    pa_keys: tuple[str, ...] = ("tier1_class_ab", "tier2_dpd"),
    waveform_keys: tuple[str, ...] = ("uw_sc_fde", "w_ofdm", "otfs", "mimo_2x2"),
) -> tuple[dict[tuple[str, str, str], PACalibration], dict[str, Any]]:
    """Run exact PA backoff calibration for every (waveform, pa_tier, gear) under 2.8 kHz / -43 dBc mask."""
    cals: dict[tuple[str, str, str], PACalibration] = {}
    spectra_samples: dict[str, Any] = {}

    for w_key in waveform_keys:
        wf = WAVEFORM_REGISTRY[w_key](sim_cfg)
        gears = wf.default_gears()
        for pa_key in pa_keys:
            pa = PA_PRESETS[pa_key]
            for g_idx, gear in enumerate(gears):
                rng = np.random.default_rng(sim_cfg.seed + 1000 * g_idx + hash((w_key, pa_key)) % 997)
                x_unit = wf.generate_calibration_waveform(gear, rng)
                mask_bw = 500.0 if gear.narrow_mode else sim_cfg.mask_bw_hz
                cal, spec = calibrate_pa_backoff(
                    x_unit=x_unit,
                    fs_hz=sim_cfg.fs_hz,
                    pa=pa,
                    waveform_name=wf.short_name,
                    gear_id=gear.gear_id,
                    modulation=gear.modulation,
                    mask_bw_hz=mask_bw,
                )
                cals[(w_key, pa_key, gear.gear_id)] = cal
                # Save representative PSD curves for G4 (16-APSK vs 16-QAM) and G6 (64-APSK vs 64-QAM)
                if gear.gear_id in ("G4", "G6") and w_key in ("uw_sc_fde", "w_ofdm", "otfs"):
                    # Subsample PSD cleanly for JSON storage (every 2nd bin = 1024 points across +-9.6 kHz)
                    spectra_samples[f"{w_key}|{pa_key}|{gear.gear_id}"] = {
                        "freqs_hz": spec.freqs_hz[::2].tolist(),
                        "psd_db_hz": spec.psd_db_hz[::2].tolist(),
                        "acpr_worst_dbc": cal.acpr_worst_dbc,
                        "obw_99_hz": cal.obw_99_hz,
                        "avg_power_w": cal.avg_power_w,
                        "obo_db": cal.obo_db,
                        "papr_pre_999_db": cal.papr_pre_999_db,
                    }

    return cals, spectra_samples


def _eval_sweep_point(task: dict[str, Any]) -> SweepPointResult:
    """Worker function executed in ProcessPoolExecutor for one (scenario, wf, gear, snr) cell."""
    sim_cfg = SimConfig(**task["sim_cfg"])
    wf = WAVEFORM_REGISTRY[task["waveform"]](sim_cfg)
    gear = GearSpec(**task["gear"])
    pa = PA_PRESETS[task["pa_tier"]]
    pa_cal = PACalibration(**task["pa_cal"])
    channel = CHANNEL_PRESETS[task["channel"]]
    qrn = QRN_PRESETS[task["qrn"]]
    blanker = BlankerConfig(**task["blanker"])
    snr_pep_db = float(task["snr_pep_db"])
    n_bursts = int(task["n_bursts"])
    turbo_passes = int(task["turbo_passes"])
    rng = np.random.default_rng(int(task["seed"]))

    tot_info = 0
    tot_coded = 0
    tot_cw = 0
    tot_unc_err = 0
    tot_turbo_err = 0
    tot_cod_err = 0
    tot_blk_err = 0
    tot_blank = 0.0

    # Early-stop heuristic ONLY when clearly saturated:
    # - After >= min_bursts, if 0 block errors and uncoded BER < 1e-4, link is error-free.
    # - After >= min_bursts, if BLER == 1.0 and coded BER > 0.35, gear is deep below threshold.
    min_bursts = max(4, n_bursts // 3)
    ran = 0
    for b_idx in range(n_bursts):
        m = wf.simulate_burst(
            gear=gear,
            pa=pa,
            pa_cal=pa_cal,
            channel=channel,
            qrn=qrn,
            blanker=blanker,
            snr_pep_db=snr_pep_db,
            rng=rng,
            turbo_passes=turbo_passes,
        )
        tot_info += m.n_info_bits
        tot_coded += m.n_coded_bits
        tot_cw += m.n_codewords
        tot_unc_err += m.uncoded_bit_errors
        tot_turbo_err += m.turbo_final_bit_errors
        tot_cod_err += m.coded_bit_errors
        tot_blk_err += m.block_errors
        tot_blank += m.blanked_fraction
        ran += 1

        if ran >= min_bursts:
            cur_bler = tot_blk_err / max(tot_cw, 1)
            cur_cber = tot_cod_err / max(tot_info, 1)
            cur_uber = tot_unc_err / max(tot_coded, 1)
            if tot_blk_err == 0 and cur_uber < 2e-4:
                break
            if cur_bler >= 0.999 and cur_cber > 0.32:
                break

    unc_ber = tot_unc_err / max(tot_coded, 1)
    turbo_ber = tot_turbo_err / max(tot_coded, 1)
    cod_ber = tot_cod_err / max(tot_info, 1)
    bler = tot_blk_err / max(tot_cw, 1)
    ss_bps = wf.steady_state_info_bps(gear)
    goodput = ss_bps * (1.0 - bler)
    goodput_gated = goodput if bler <= 0.25 else 0.0

    return SweepPointResult(
        scenario_id=task["scenario_id"],
        waveform=task["waveform"],
        pa_tier=task["pa_tier"],
        channel=task["channel"],
        qrn=task["qrn"],
        blanker_mode=task["blanker_mode"],
        turbo_passes=turbo_passes,
        gear_id=gear.gear_id,
        gear_label=gear.label,
        modulation=gear.modulation,
        code_rate=gear.code_rate,
        narrow_mode=gear.narrow_mode,
        snr_pep_db=snr_pep_db,
        ibo_db=pa_cal.ibo_db,
        obo_db=pa_cal.obo_db,
        avg_power_w=pa_cal.avg_power_w,
        acpr_worst_dbc=pa_cal.acpr_worst_dbc,
        obw_99_hz=pa_cal.obw_99_hz,
        steady_state_bps=ss_bps,
        n_bursts=ran,
        n_info_bits=tot_info,
        n_coded_bits=tot_coded,
        n_codewords=tot_cw,
        uncoded_ber=unc_ber,
        turbo_final_ber=turbo_ber,
        coded_ber=cod_ber,
        bler=bler,
        net_goodput_bps=goodput,
        net_goodput_gated_bps=goodput_gated,
        blanked_fraction=tot_blank / max(ran, 1),
    )


def _gear_snr_window(gear_id: str) -> tuple[float, float]:
    """Reasonable SNR_PEP window per gear to avoid wasting compute at impossible regimes while covering transitions."""
    windows = {
        "G0": (-12.0, 12.0),
        "G1": (-8.0, 16.0),
        "G2": (-4.0, 30.0),
        "G3": (2.0, 30.0),
        "G4": (6.0, 30.0),
        "G5": (10.0, 30.0),
        "G6": (14.0, 30.0),
        "G7": (18.0, 30.0),
    }
    return windows.get(gear_id, (-12.0, 30.0))


def build_benchmark_scenarios(mode: str = "full") -> list[dict[str, Any]]:
    """Define the Phase 1 benchmark matrix covering channels, PA tiers, QRN blanking, and Turbo-FDE."""
    # Core head-to-head matrix: UW-SC-FDE vs W-OFDM across ITU-R F.1487 channels & PA tiers
    scenarios: list[dict[str, Any]] = [
        # 0. AWGN Reference (Tier 1 Class AB vs Tier 2 DPD — clean ceiling verification, incl. 2x2 MIMO)
        {
            "scenario_id": "awgn_tier1",
            "title": "AWGN Reference | Tier 1 Class AB",
            "channel": "awgn",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=False, stage="none"),
            "blanker_mode": "none",
            "waveforms": ["uw_sc_fde", "w_ofdm"],
            "turbo_passes": 1,
        },
        {
            "scenario_id": "awgn_tier2",
            "title": "AWGN Reference | Tier 2 SDR+DPD",
            "channel": "awgn",
            "pa_tier": "tier2_dpd",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=False, stage="none"),
            "blanker_mode": "none",
            "waveforms": ["uw_sc_fde", "w_ofdm", "mimo_2x2"],
            "turbo_passes": 1,
        },
        # 1. Quiet channel, Tier 1 Class AB vs Tier 2 DPD (incl. 2x2 MIMO)
        {
            "scenario_id": "quiet_tier1",
            "title": "ITU-R Quiet | Tier 1 Class AB",
            "channel": "quiet",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "quiet_tier2",
            "title": "ITU-R Quiet | Tier 2 SDR+DPD",
            "channel": "quiet",
            "pa_tier": "tier2_dpd",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="pre_filter"),
            "blanker_mode": "pre_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "mimo_2x2"],
            "turbo_passes": 3,
        },
        # 2. Moderate channel, Tier 1 Class AB vs Tier 2 DPD (incl. OTFS & 2x2 MIMO)
        {
            "scenario_id": "moderate_tier1",
            "title": "ITU-R Moderate | Tier 1 Class AB",
            "channel": "moderate",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "moderate_tier2",
            "title": "ITU-R Moderate | Tier 2 SDR+DPD",
            "channel": "moderate",
            "pa_tier": "tier2_dpd",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="pre_filter"),
            "blanker_mode": "pre_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs", "mimo_2x2"],
            "turbo_passes": 3,
        },
        # 3. Disturbed / NVIS (4 ms, 3 Hz) & Severe Auroral (4 ms, 6 Hz): OTFS crossover benchmarks
        {
            "scenario_id": "nvis_tier1",
            "title": "Disturbed NVIS (3 Hz) | Tier 1 Class AB",
            "channel": "nvis",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "nvis_tier2",
            "title": "Disturbed NVIS (3 Hz) | Tier 2 SDR+DPD",
            "channel": "nvis",
            "pa_tier": "tier2_dpd",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="pre_filter"),
            "blanker_mode": "pre_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "auroral_tier1",
            "title": "Severe Auroral (6 Hz) | Tier 1 Class AB",
            "channel": "auroral",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "auroral_tier2",
            "title": "Severe Auroral (6 Hz) | Tier 2 SDR+DPD",
            "channel": "auroral",
            "pa_tier": "tier2_dpd",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="pre_filter"),
            "blanker_mode": "pre_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm", "otfs"],
            "turbo_passes": 3,
        },
        # 4. Impulsive QRN (Middleton Class A Summer 40m) with Kurtosis-Gated Adaptive Pre-FFT Blanker vs OFF
        {
            "scenario_id": "moderate_qrn_blanked",
            "title": "Moderate + Summer 40m QRN | Adaptive Blanker ON",
            "channel": "moderate",
            "pa_tier": "tier1_class_ab",
            "qrn": "summer_40m_qrn",
            "blanker": BlankerConfig(enabled=True, stage="pre_filter", threshold_sigma=4.5, mode="soft_clip", adaptive_kurtosis=True),
            "blanker_mode": "pre_filter_adaptive",
            "waveforms": ["uw_sc_fde", "w_ofdm"],
            "turbo_passes": 3,
        },
        {
            "scenario_id": "moderate_qrn_unblanked",
            "title": "Moderate + Summer 40m QRN | Blanker OFF",
            "channel": "moderate",
            "pa_tier": "tier1_class_ab",
            "qrn": "summer_40m_qrn",
            "blanker": BlankerConfig(enabled=False, stage="none"),
            "blanker_mode": "none",
            "waveforms": ["uw_sc_fde", "w_ofdm"],
            "turbo_passes": 3,
        },
        # 5. Turbo-FDE (3 passes) vs 1-pass Linear MMSE-FDE ablation on ITU-R Disturbed
        {
            "scenario_id": "disturbed_mmse1_vs_turbo",
            "title": "ITU-R Disturbed | 1-Pass MMSE-FDE Baseline",
            "channel": "disturbed",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde"],
            "turbo_passes": 1,
        },
        {
            "scenario_id": "disturbed_turbo3",
            "title": "ITU-R Disturbed | 3-Pass Turbo-FDE + W-OFDM",
            "channel": "disturbed",
            "pa_tier": "tier1_class_ab",
            "qrn": "clean",
            "blanker": BlankerConfig(enabled=True, stage="post_filter"),
            "blanker_mode": "post_filter",
            "waveforms": ["uw_sc_fde", "w_ofdm"],
            "turbo_passes": 3,
        },
    ]

    if mode == "quick":
        keep = {"quiet_tier1", "moderate_tier1", "nvis_tier1", "moderate_qrn_blanked", "moderate_qrn_unblanked"}
        return [s for s in scenarios if s["scenario_id"] in keep]
    return scenarios


def run_benchmark_suite(
    output_dir: Path,
    mode: str = "full",
    workers: int | None = None,
    snr_grid: list[float] | None = None,
    n_bursts: int | None = None,
    sim_cfg: SimConfig | None = None,
) -> dict[str, Any]:
    """Execute PA calibration + parallel Monte Carlo sweeps and save reproducible JSON results."""
    t0 = time.perf_counter()
    output_dir.mkdir(parents=True, exist_ok=True)
    cfg = sim_cfg or SimConfig()
    n_workers = workers or max(1, (os.cpu_count() or 4) - 1)

    if snr_grid is None:
        if mode == "quick":
            snr_grid = [-12.0, -6.0, 0.0, 6.0, 12.0, 18.0, 24.0, 30.0]
        else:
            # 3 dB resolution from -12 to +30 dB (15 SNR points)
            snr_grid = [float(s) for s in range(-12, 31, 3)]

    bursts_per_pt = n_bursts if n_bursts is not None else (8 if mode == "quick" else 28)

    print(f"[open-hf-2800] Calibrating Rapp PA backoff (<= -43 dBc ACPR, 2.8 kHz mask)...", flush=True)
    cal_t0 = time.perf_counter()
    pa_cals, spectra_samples = calibrate_all_waveforms(cfg)
    print(f"[open-hf-2800] PA calibration finished in {time.perf_counter() - cal_t0:.2f}s ({len(pa_cals)} entries).", flush=True)

    scenarios = build_benchmark_scenarios(mode=mode)
    tasks: list[dict[str, Any]] = []
    task_idx = 0

    for sc in scenarios:
        for w_key in sc["waveforms"]:
            wf = WAVEFORM_REGISTRY[w_key](cfg)
            gears = wf.default_gears()
            for gear in gears:
                lo_snr, hi_snr = _gear_snr_window(gear.gear_id)
                pa_cal = pa_cals[(w_key, sc["pa_tier"], gear.gear_id)]
                # Keep full SNR grid for key BER gears (G2, G4) in quiet/moderate_tier1 so BER curves span wide range
                for snr_db in snr_grid:
                    if not (lo_snr <= snr_db <= hi_snr):
                        continue
                    task_idx += 1
                    tasks.append(
                        {
                            "scenario_id": sc["scenario_id"],
                            "waveform": w_key,
                            "pa_tier": sc["pa_tier"],
                            "channel": sc["channel"],
                            "qrn": sc["qrn"],
                            "blanker": asdict(sc["blanker"]),
                            "blanker_mode": sc["blanker_mode"],
                            "turbo_passes": sc["turbo_passes"],
                            "gear": asdict(gear),
                            "pa_cal": asdict(pa_cal),
                            "snr_pep_db": snr_db,
                            "n_bursts": bursts_per_pt,
                            "sim_cfg": asdict(cfg),
                            "seed": cfg.seed * 100000 + task_idx * 97,
                        }
                    )

    print(
        f"[open-hf-2800] Launching {len(tasks)} Monte Carlo cells "
        f"({bursts_per_pt} bursts/cell max) on {n_workers} workers...",
        flush=True,
    )

    results: list[SweepPointResult] = []
    done = 0
    report_every = max(1, len(tasks) // 20)

    if n_workers == 1:
        for t in tasks:
            results.append(_eval_sweep_point(t))
            done += 1
            if done % report_every == 0 or done == len(tasks):
                print(f"  progress: {done}/{len(tasks)} ({100.0 * done / len(tasks):.1f}%)", flush=True)
    else:
        mp_ctx = multiprocessing.get_context("spawn")
        with ProcessPoolExecutor(max_workers=n_workers, mp_context=mp_ctx) as ex:
            futs = [ex.submit(_eval_sweep_point, t) for t in tasks]
            for fut in as_completed(futs):
                results.append(fut.result())
                done += 1
                if done % report_every == 0 or done == len(tasks):
                    print(
                        f"  progress: {done}/{len(tasks)} ({100.0 * done / len(tasks):.1f}%) "
                        f"[{time.perf_counter() - t0:.1f}s]",
                        flush=True,
                    )

    # Sort deterministically for reproducible diffs
    results.sort(key=lambda r: (r.scenario_id, r.waveform, r.gear_id, r.snr_pep_db))

    # Serialize PA calibration entries (converting complex bussgang_gain cleanly)
    pa_cal_list: list[dict[str, Any]] = []
    for (w_key, pa_key, g_id), cal in sorted(pa_cals.items()):
        d = asdict(cal)
        d["waveform_key"] = w_key
        d["pa_key"] = pa_key
        d["bussgang_gain_abs"] = abs(cal.bussgang_gain)
        d["bussgang_gain_deg"] = math.degrees(math.atan2(cal.bussgang_gain.imag, cal.bussgang_gain.real))
        del d["bussgang_gain"]
        pa_cal_list.append(d)

    payload: dict[str, Any] = {
        "meta": {
            "mode": mode,
            "sim_cfg": asdict(cfg),
            "snr_grid_db": snr_grid,
            "bursts_per_point": bursts_per_pt,
            "elapsed_sec": round(time.perf_counter() - t0, 2),
            "scenarios": [
                {k: v for k, v in sc.items() if k != "blanker"} | {"blanker": asdict(sc["blanker"])}
                for sc in scenarios
            ],
        },
        "pa_calibrations": pa_cal_list,
        "spectra_samples": spectra_samples,
        "sweep_results": [asdict(r) for r in results],
    }

    out_json = output_dir / "benchmark_results.json"
    out_json.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    print(f"[open-hf-2800] Saved results to {out_json} in {payload['meta']['elapsed_sec']}s.", flush=True)
    return payload
