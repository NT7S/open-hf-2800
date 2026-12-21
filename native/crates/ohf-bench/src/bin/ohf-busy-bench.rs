//! Held-out 20-scenario HF Channel-Busy A/B benchmark (`classic` vs `shadow` vs `ml`).
//!
//! Uses strictly disjoint PRNG seeds (`50_000..50_019`, never seen by `ohf-busy-datagen` at
//! `200_000+`) across 8 CLEAR interference/QRN/birdie scenarios and 12 weak-to-ultraweak BUSY
//! scenarios (FT8, CW, SSB voice, RTTY, PSK31, Open-HF-2800 N1/G2 — both clean and buried in QRN).

use clap::Parser;
use ohf_bench::busy_sim::{
    add_birdies_and_hum, add_static_crashes, default_wide_carrier, gen_band_noise, gen_cw_signal,
    gen_ft8_signal, gen_ohf_burst_signal, gen_ohfd_subband_beacon, gen_psk31_signal,
    gen_rtty_signal, gen_ssb_voice, mix_segment, FS,
};
use ohf_bench::channel::Rng64;
use ohf_phy::HarqPhyModem;
use ohf_proto::GearId;
use ohf_rig::{BusyDetectorConfig, BusyMlMode, ChannelBusyDetector, ML_BUSY_MODEL_VERSION};

#[derive(Parser)]
#[command(name = "ohf-busy-bench", about = "Held-out 16-scenario Classic vs Shadow vs ML BUSY benchmark")]
struct Cli {
    /// Optional sensitivity preset ("normal" or "low").
    #[arg(long, default_value = "normal")]
    sensitivity: String,
    /// Optional JSON output path.
    #[arg(long)]
    json_out: Option<std::path::PathBuf>,
}

struct BusyScenario {
    name: &'static str,
    is_busy: bool,
    exclude_ohfd: bool,
    audio: Vec<f64>,
    eval_start_s: f64,
    eval_end_s: f64,
}

fn build_heldout_scenarios() -> Vec<BusyScenario> {
    let phy = HarqPhyModem::default();
    let dur_s = 45.0;
    let n = (dur_s * FS) as usize;
    let noise_rms = 10.0_f64.powf(-42.0 / 20.0);
    let eval_start_s = 22.0;
    let eval_end_s = 42.0;
    let sig_start_s = 21.0;
    let sig_dur_s = 22.0;
    let sig_len = (sig_dur_s * FS) as usize;
    let sig_idx = (sig_start_s * FS) as usize;

    let mut out = Vec::new();

    // --- 6 CLEAR scenarios (target: 0% False-BUSY) ---
    {
        let mut rng = Rng64::from_seed(50_000);
        let audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_awgn_band",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_001);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.2, 10.0, 20.0, 300.0, 2700.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_80m_night_static",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_002);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 6.0, 14.0, 26.0, 300.0, 2700.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_severe_storm_qrn",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_003);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_birdies_and_hum(&mut audio, noise_rms, &[912.0, 1840.0], 10.0, 0.14, &mut rng);
        out.push(BusyScenario {
            name: "clear_birdies_and_hum",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_004);
        let audio = gen_band_noise(n, noise_rms, 320.0, 2250.0, 2.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_narrow_if_noise_drift",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_005);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let ohfd = gen_ohfd_subband_beacon(n, 8.0, noise_rms, &mut rng);
        mix_segment(&mut audio, 0, &ohfd);
        out.push(BusyScenario {
            name: "clear_ohfd_excluded_subband",
            is_busy: false,
            exclude_ohfd: true,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    // Hard CLEAR #7: heavy early-session 80m storm QRN evaluated at 8..28s (before 60s adaptive spread)
    {
        let mut rng = Rng64::from_seed(50_016);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 7.5, 16.0, 28.0, 300.0, 2700.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_early_80m_storm_qrn",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s: 8.0,
            eval_end_s: 28.0,
        });
    }
    // Hard CLEAR #8: multi-birdie + strong 60/120 Hz hum + moderate static
    {
        let mut rng = Rng64::from_seed(50_017);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 1.5, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 3.5, 12.0, 22.0, 300.0, 2700.0, &mut rng);
        add_birdies_and_hum(&mut audio, noise_rms, &[740.0, 1480.0, 2220.0], 12.0, 0.22, &mut rng);
        out.push(BusyScenario {
            name: "clear_shack_birdies_hum_qrn",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }

    // --- 10 BUSY scenarios (target: high True-BUSY Recall, fast TTD) ---
    {
        let mut rng = Rng64::from_seed(50_006);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ft8_signal(sig_len, 1340.0, -10.0, noise_rms, 0.4, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ft8_weak_neg10db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_007);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.2, 10.0, 19.0, 300.0, 2700.0, &mut rng);
        let sig = gen_ft8_signal(sig_len, 1620.0, -6.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ft8_neg6db_in_80m_qrn",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_008);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_cw_signal(sig_len, 820.0, 18.0, -4.0, noise_rms, 0.5, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_cw_weak_neg4db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_009);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.0, 10.0, 19.0, 300.0, 2700.0, &mut rng);
        let sig = gen_cw_signal(sig_len, 1180.0, 20.0, 0.0, noise_rms, 0.4, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_cw_0db_in_qrn",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_010);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ssb_voice(sig_len, 2.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ssb_weak_plus2db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_011);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.0, 10.0, 19.0, 300.0, 2700.0, &mut rng);
        let sig = gen_ssb_voice(sig_len, 6.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ssb_plus6db_in_qrn",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_012);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_rtty_signal(sig_len, 1450.0, -5.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_rtty_weak_neg5db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_013);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_psk31_signal(sig_len, 1050.0, -8.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_psk31_weak_neg8db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_014);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ohf_burst_signal(&phy, sig_len, GearId::N1, 1700.0, -4.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ohf_narrow_n1_neg4db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    {
        let mut rng = Rng64::from_seed(50_015);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.0, 10.0, 19.0, 300.0, 2700.0, &mut rng);
        let sig = gen_ohf_burst_signal(
            &phy,
            sig_len,
            GearId::G2,
            default_wide_carrier(),
            2.0,
            noise_rms,
            0.3,
            &mut rng,
        );
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ohf_wide_g2_plus2db_in_qrn",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    // Hard BUSY #11: ultra-weak FT8 at -14 dB in 2.5 kHz
    {
        let mut rng = Rng64::from_seed(50_018);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ft8_signal(sig_len, 1210.0, -14.0, noise_rms, 0.2, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ft8_ultraweak_neg14db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }
    // Hard BUSY #12: weak SSB voice at -2 dB
    {
        let mut rng = Rng64::from_seed(50_019);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ssb_voice(sig_len, -2.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ssb_ultraweak_neg2db",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            eval_start_s,
            eval_end_s,
        });
    }

    out
}

#[derive(Debug, Clone, Copy)]
struct EvalResult {
    busy_pct: f64,
    ttd_sec: Option<f64>,
}

fn eval_scenario(sc: &BusyScenario, mode: BusyMlMode, sensitivity: &str) -> EvalResult {
    let bs = ohf_l2::busy_sensitivity_settings(sensitivity, 0.0)
        .unwrap_or_else(|| ohf_l2::busy_sensitivity_settings("normal", 0.0).unwrap());
    let mut det = ChannelBusyDetector::new(BusyDetectorConfig {
        threshold_offset_db: bs.offset_db,
        votes_needed: bs.votes_needed,
        votes_window: bs.votes_window,
        ml_mode: mode,
        ..BusyDetectorConfig::default()
    });
    if sc.exclude_ohfd {
        det.set_exclude_band_hz(Some((2480.0, 2720.0)));
    }
    let hop = det.hop;
    let mut pos = 0usize;
    let mut eval_hops = 0u64;
    let mut busy_hops = 0u64;
    let mut first_busy_s: Option<f64> = None;

    while pos + hop <= sc.audio.len() {
        let b = det.push(&sc.audio[pos..pos + hop]);
        let t_s = ((pos + hop) as f64) / FS;
        pos += hop;
        if sc.is_busy && t_s >= 21.0 && first_busy_s.is_none() && b {
            first_busy_s = Some(t_s - 21.0);
        }
        if t_s >= sc.eval_start_s && t_s <= sc.eval_end_s {
            eval_hops += 1;
            if b {
                busy_hops += 1;
            }
        }
    }
    EvalResult {
        busy_pct: 100.0 * (busy_hops as f64) / (eval_hops.max(1) as f64),
        ttd_sec: first_busy_s,
    }
}

fn main() {
    let cli = Cli::parse();
    let scenarios = build_heldout_scenarios();
    println!(
        "=== Held-Out 20-Scenario HF BUSY A/B Benchmark (model={}, sensitivity={}) ===",
        ML_BUSY_MODEL_VERSION, cli.sensitivity
    );
    println!(
        "{:<34} | {:>5} | {:>10} | {:>10} | {:>10} | {:>8}",
        "Scenario", "Truth", "Classic %", "Shadow %", "ML %", "Delta"
    );
    println!("{}", "-".repeat(92));

    let mut cl_fprs = Vec::new();
    let mut ml_fprs = Vec::new();
    let mut cl_tprs = Vec::new();
    let mut ml_tprs = Vec::new();
    let mut max_shadow_diff = 0.0_f64;
    let mut json_rows = Vec::new();

    for sc in &scenarios {
        let rc = eval_scenario(sc, BusyMlMode::Classic, &cli.sensitivity);
        let rs = eval_scenario(sc, BusyMlMode::Shadow, &cli.sensitivity);
        let rm = eval_scenario(sc, BusyMlMode::Ml, &cli.sensitivity);
        max_shadow_diff = max_shadow_diff.max((rs.busy_pct - rc.busy_pct).abs());
        let delta = rm.busy_pct - rc.busy_pct;
        println!(
            "{:<34} | {:>5} | {:>9.1}% | {:>9.1}% | {:>9.1}% | {:>+7.1}%",
            sc.name,
            if sc.is_busy { "BUSY" } else { "CLEAR" },
            rc.busy_pct,
            rs.busy_pct,
            rm.busy_pct,
            delta
        );
        if sc.is_busy {
            cl_tprs.push(rc.busy_pct);
            ml_tprs.push(rm.busy_pct);
        } else {
            cl_fprs.push(rc.busy_pct);
            ml_fprs.push(rm.busy_pct);
        }
        json_rows.push(serde_json::json!({
            "scenario": sc.name,
            "truth_busy": sc.is_busy,
            "classic_busy_pct": rc.busy_pct,
            "shadow_busy_pct": rs.busy_pct,
            "ml_busy_pct": rm.busy_pct,
            "classic_ttd_sec": rc.ttd_sec,
            "ml_ttd_sec": rm.ttd_sec,
        }));
    }

    let mean = |v: &[f64]| v.iter().sum::<f64>() / (v.len().max(1) as f64);
    let cl_fpr = mean(&cl_fprs);
    let ml_fpr = mean(&ml_fprs);
    let cl_tpr = mean(&cl_tprs);
    let ml_tpr = mean(&ml_tprs);
    let cl_bal = 0.5 * ((100.0 - cl_fpr) + cl_tpr);
    let ml_bal = 0.5 * ((100.0 - ml_fpr) + ml_tpr);
    println!("{}", "-".repeat(92));
    println!(
        "SUMMARY: Clear False-BUSY: Classic={cl_fpr:.2}% -> ML={ml_fpr:.2}% ({:+.2} pp)",
        ml_fpr - cl_fpr
    );
    println!(
        "SUMMARY: Signal Recall:    Classic={cl_tpr:.2}% -> ML={ml_tpr:.2}% ({:+.2} pp)",
        ml_tpr - cl_tpr
    );
    println!(
        "SUMMARY: Balanced Acc:     Classic={cl_bal:.2}% -> ML={ml_bal:.2}% ({:+.2} pp)",
        ml_bal - cl_bal
    );
    println!("SUMMARY: Shadow vs Classic max diff = {max_shadow_diff:.6}%");

    if let Some(p) = cli.json_out {
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "model": ML_BUSY_MODEL_VERSION,
            "sensitivity": cli.sensitivity,
            "classic_false_busy_pct": cl_fpr,
            "ml_false_busy_pct": ml_fpr,
            "classic_recall_pct": cl_tpr,
            "ml_recall_pct": ml_tpr,
            "classic_balanced_acc_pct": cl_bal,
            "ml_balanced_acc_pct": ml_bal,
            "shadow_max_diff_pct": max_shadow_diff,
            "scenarios": json_rows,
        }))
        .unwrap();
        std::fs::write(p, body).expect("write json_out");
    }
}
