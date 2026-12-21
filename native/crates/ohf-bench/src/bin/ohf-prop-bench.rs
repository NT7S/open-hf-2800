//! Held-out 3,000-path (33,000 band-path) HF Propagation Advisor A/B benchmark & CI gate.
//!
//! Uses a strictly disjoint high-bit PRNG seed domain (`0x2000_0000_0000_0000 | path_id`,
//! never overlapping `ohf-prop-datagen` at `0x1000_0000_0000_0000 | path_id`) to compare
//! `prop-gbdt-v1` (`ohf_app::advisor`) against a classic distance + day/night amateur heuristic
//! baseline across all 11 HF+6m bands, seasons, latitudes, solar flux levels, and geomagnetic
//! conditions.

use chrono::{Datelike, TimeZone, Utc};
use clap::Parser;
use ohf_app::advisor::{
    advise_bands, extract_prop_features, heuristic_band_score, resolve_target, slerp_latlon,
    BandEvidence, SolarIndices, SpotObservation, PROP_MODEL_VERSION, PROP_OPEN_MODEL,
    PROP_SNR_MODEL,
};
use ohf_bench::channel::Rng64;
use ohf_bench::prop_sim::{draw_ionosphere, random_hf_scenario, simulate_hf_path_snr_db, PROP_BANDS};
use ohf_proto::CallingMode;
use std::collections::{BTreeMap, VecDeque};

#[derive(Parser)]
#[command(name = "ohf-prop-bench", about = "Held-out 3000-path HF Propagation Advisor A/B benchmark & CI gate")]
struct Cli {
    /// Number of held-out global HF path scenarios (each evaluated across all 11 bands).
    #[arg(long, default_value_t = 3000)]
    paths: usize,
    /// High-bit PRNG domain prefix (strictly disjoint from training prefix 0x1000_0000_0000_0000).
    #[arg(long, default_value_t = 0x2000_0000_0000_0000)]
    seed_base: u64,
    /// Enforce CI regression gates (exit non-zero on failure).
    #[arg(long, default_value_t = false)]
    assert_gates: bool,
}

fn roc_auc(pairs: &mut [(f32, u8)]) -> f64 {
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut n_pos = 0u64;
    let mut n_neg = 0u64;
    for &(_, y) in pairs.iter() {
        if y == 1 {
            n_pos += 1;
        } else {
            n_neg += 1;
        }
    }
    if n_pos == 0 || n_neg == 0 {
        return 0.5;
    }
    // Mann-Whitney U with exact tie-averaged ranks
    let mut rank_sum_pos = 0.0_f64;
    let mut i = 0usize;
    while i < pairs.len() {
        let mut j = i + 1;
        while j < pairs.len() && (pairs[j].0 - pairs[i].0).abs() == 0.0 {
            j += 1;
        }
        let avg_rank = 0.5 * ((i + 1 + j) as f64);
        let pos_in_tie = pairs[i..j].iter().filter(|&&(_, y)| y == 1).count() as f64;
        rank_sum_pos += pos_in_tie * avg_rank;
        i = j;
    }
    (rank_sum_pos - (n_pos as f64) * ((n_pos + 1) as f64) * 0.5)
        / ((n_pos as f64) * (n_neg as f64))
}

fn main() {
    let cli = Cli::parse();
    let mut h_pairs: Vec<(f32, u8)> = Vec::with_capacity(cli.paths * PROP_BANDS.len());
    let mut m_pairs: Vec<(f32, u8)> = Vec::with_capacity(cli.paths * PROP_BANDS.len());
    let mut h_brier_sum = 0.0_f64;
    let mut m_brier_sum = 0.0_f64;
    let mut h_mae_sum = 0.0_f64;
    let mut m_mae_sum = 0.0_f64;
    let mut n_eval = 0u64;

    let mut h_top1_hits = 0u64;
    let mut m_top1_hits = 0u64;
    let mut h_top3_hits = 0u64;
    let mut m_top3_hits = 0u64;
    let mut h_regret_sum = 0.0_f64;
    let mut m_regret_sum = 0.0_f64;
    let mut n_open_paths = 0u64;

    for pid in 0..cli.paths {
        let mut rng = Rng64::from_seed(cli.seed_base ^ (pid as u64));
        let (tx, rx, utc, solar, pwr_dbm) = random_hf_scenario(&mut rng);
        let mid = slerp_latlon(tx, rx, 0.5);
        let draw = draw_ionosphere(mid.0, utc.ordinal(), &solar, &mut rng);

        let mut true_snrs = [0.0_f64; PROP_BANDS.len()];
        let mut h_scores = [0.0_f32; PROP_BANDS.len()];
        let mut m_scores = [0.0_f32; PROP_BANDS.len()];

        for (bi, &(_, band_mhz)) in PROP_BANDS.iter().enumerate() {
            let feats = extract_prop_features(tx, rx, utc, band_mhz, &solar, pwr_dbm);
            let snr_true =
                simulate_hf_path_snr_db(tx, rx, utc, band_mhz, &solar, pwr_dbm, &draw, &mut rng);
            let y_open: u8 = if snr_true >= -6.0 { 1 } else { 0 };
            let (hp, hsnr) = heuristic_band_score(tx, rx, utc, band_mhz);
            let mp = PROP_OPEN_MODEL.predict_proba(&feats);
            let msnr = PROP_SNR_MODEL.predict_snr_db(&feats);

            true_snrs[bi] = snr_true;
            h_scores[bi] = 40.0 * hp + hsnr;
            m_scores[bi] = 40.0 * mp + msnr;

            let yf = y_open as f64;
            h_brier_sum += ((hp as f64) - yf).powi(2);
            m_brier_sum += ((mp as f64) - yf).powi(2);
            h_mae_sum += ((hsnr as f64) - snr_true).abs();
            m_mae_sum += ((msnr as f64) - snr_true).abs();
            h_pairs.push((hp, y_open));
            m_pairs.push((mp, y_open));
            n_eval += 1;
        }

        // Oracle best band on paths that have at least one open band (SNR >= -6 dB)
        let (best_bi, best_true_snr) = true_snrs
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap();
        if best_true_snr >= -6.0 {
            n_open_paths += 1;
            let mut h_ord: Vec<usize> = (0..PROP_BANDS.len()).collect();
            h_ord.sort_by(|&a, &b| h_scores[b].total_cmp(&h_scores[a]));
            let mut m_ord: Vec<usize> = (0..PROP_BANDS.len()).collect();
            m_ord.sort_by(|&a, &b| m_scores[b].total_cmp(&m_scores[a]));

            if h_ord[0] == best_bi || (best_true_snr - true_snrs[h_ord[0]]) <= 3.0 {
                h_top1_hits += 1;
            }
            if m_ord[0] == best_bi || (best_true_snr - true_snrs[m_ord[0]]) <= 3.0 {
                m_top1_hits += 1;
            }
            if h_ord[..3].contains(&best_bi)
                || h_ord[..3].iter().any(|&i| (best_true_snr - true_snrs[i]) <= 3.0)
            {
                h_top3_hits += 1;
            }
            if m_ord[..3].contains(&best_bi)
                || m_ord[..3].iter().any(|&i| (best_true_snr - true_snrs[i]) <= 3.0)
            {
                m_top3_hits += 1;
            }
            h_regret_sum += (best_true_snr - true_snrs[h_ord[0]]).max(0.0);
            m_regret_sum += (best_true_snr - true_snrs[m_ord[0]]).max(0.0);
        }
    }

    let h_auc = roc_auc(&mut h_pairs);
    let m_auc = roc_auc(&mut m_pairs);
    let h_brier = h_brier_sum / (n_eval.max(1) as f64);
    let m_brier = m_brier_sum / (n_eval.max(1) as f64);
    let h_mae = h_mae_sum / (n_eval.max(1) as f64);
    let m_mae = m_mae_sum / (n_eval.max(1) as f64);
    let h_top1 = 100.0 * (h_top1_hits as f64) / (n_open_paths.max(1) as f64);
    let m_top1 = 100.0 * (m_top1_hits as f64) / (n_open_paths.max(1) as f64);
    let h_top3 = 100.0 * (h_top3_hits as f64) / (n_open_paths.max(1) as f64);
    let m_top3 = 100.0 * (m_top3_hits as f64) / (n_open_paths.max(1) as f64);
    let h_regret = h_regret_sum / (n_open_paths.max(1) as f64);
    let m_regret = m_regret_sum / (n_open_paths.max(1) as f64);

    println!(
        "=== Held-Out {}-Path ({} Band-Paths) HF Propagation Advisor Benchmark (model={}) ===",
        cli.paths, n_eval, PROP_MODEL_VERSION
    );
    println!(
        "{:<34} | {:>12} | {:>12} | {:>12}",
        "Metric", "Heuristic", "ML Advisor", "Delta"
    );
    println!("{}", "-".repeat(78));
    println!(
        "{:<34} | {:>12.4} | {:>12.4} | {:>+12.4}",
        "Band-Open ROC-AUC", h_auc, m_auc, m_auc - h_auc
    );
    println!(
        "{:<34} | {:>12.4} | {:>12.4} | {:>+12.4}",
        "Band-Open Brier Score (lower=best)", h_brier, m_brier, m_brier - h_brier
    );
    println!(
        "{:<34} | {:>10.2} dB | {:>10.2} dB | {:>+10.2} dB",
        "Expected SNR MAE (lower=best)", h_mae, m_mae, m_mae - h_mae
    );
    println!(
        "{:<34} | {:>11.1}% | {:>11.1}% | {:>+10.1} pp",
        "Top-1 Best-Band Hit (<=3 dB)", h_top1, m_top1, m_top1 - h_top1
    );
    println!(
        "{:<34} | {:>11.1}% | {:>11.1}% | {:>+10.1} pp",
        "Top-3 Best-Band Hit (<=3 dB)", h_top3, m_top3, m_top3 - h_top3
    );
    println!(
        "{:<34} | {:>10.2} dB | {:>10.2} dB | {:>+10.2} dB",
        "Mean Best-Band SNR Regret (low=ok)", h_regret, m_regret, m_regret - h_regret
    );

    if cli.assert_gates {
        let mut failures = Vec::new();
        if m_auc < 0.95 || m_auc <= h_auc + 0.15 {
            failures.push(format!(
                "ML ROC-AUC {m_auc:.4} failed gate (>=0.95 and > heuristic {h_auc:.4}+0.15)"
            ));
        }
        if m_brier > 0.08 || m_brier >= h_brier - 0.10 {
            failures.push(format!(
                "ML Brier {m_brier:.4} failed gate (<=0.08 and < heuristic {h_brier:.4}-0.10)"
            ));
        }
        if m_mae > 6.5 || m_mae >= h_mae - 5.0 {
            failures.push(format!(
                "ML SNR MAE {m_mae:.2} dB failed gate (<=6.5 dB and < heuristic {h_mae:.2} dB-5.0 dB)"
            ));
        }
        if m_top1 < 71.0 || m_top1 <= h_top1 + 25.0 {
            failures.push(format!(
                "ML Top-1 {m_top1:.1}% failed gate (>=71.0% and > heuristic {h_top1:.1}%+25 pp)"
            ));
        }
        if m_top3 < 93.0 || m_top3 <= h_top3 + 15.0 {
            failures.push(format!(
                "ML Top-3 {m_top3:.1}% failed gate (>=93.0% and > heuristic {h_top3:.1}%+15 pp)"
            ));
        }
        if m_regret > 2.5 || m_regret >= h_regret - 5.0 {
            failures.push(format!(
                "ML SNR Regret {m_regret:.2} dB failed gate (<=2.5 dB and < heuristic {h_regret:.2} dB-5.0 dB)"
            ));
        }

        // End-to-end operator-path gate: bandplan filtering, narrow_locked, and live-spot fusion.
        let profile = ohf_proto::builtin_profile("us-fcc").expect("us-fcc profile");
        let utc = Utc.with_ymd_and_hms(2026, 12, 20, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let empty_heard = BTreeMap::new();
        let empty_ohfd = VecDeque::new();
        let target = resolve_target("EM12", "CN85kc", &empty_heard, &empty_ohfd)
            .expect("resolve EM12");
        let rep_locked = advise_bands(
            &profile,
            "CN85kc",
            target.clone(),
            utc,
            &solar,
            40.0,
            true,
            &[],
        );
        if rep_locked.bands.is_empty()
            || !rep_locked
                .bands
                .iter()
                .all(|b| b.calling_mode == CallingMode::Narrow)
        {
            failures.push("Operator-path gate failed: narrow_locked did not enforce Narrow across all bands".into());
        }
        let spots = vec![
            SpotObservation {
                band: "17m".into(),
                callsign: "W5LIVE".into(),
                grid: Some("EM12ab".into()),
                snr_2500_db: 16.0,
                age_min: 2.0,
                is_ohfd: false,
            },
            SpotObservation {
                band: "40m".into(),
                callsign: "K7WEAK".into(),
                grid: None,
                snr_2500_db: -18.0,
                age_min: 1.0,
                is_ohfd: false,
            },
        ];
        let rep_live = advise_bands(&profile, "CN85kc", target, utc, &solar, 40.0, false, &spots);
        if rep_live
            .bands
            .iter()
            .find(|b| b.band == "30m")
            .is_some_and(|b| b.calling_mode != CallingMode::Narrow)
        {
            failures.push("Operator-path gate failed: US 30m did not stay Narrow".into());
        }
        if !rep_live
            .bands
            .iter()
            .find(|b| b.band == "17m")
            .is_some_and(|b| matches!(b.evidence, BandEvidence::LiveTarget { .. }))
        {
            failures.push("Operator-path gate failed: 17m live grid spot did not fuse as LiveTarget".into());
        }
        if !rep_live
            .bands
            .iter()
            .find(|b| b.band == "40m")
            .is_some_and(|b| b.evidence == BandEvidence::PhysicsMl)
        {
            failures.push("Operator-path gate failed: weak -18 dB gridless spot triggered BandActive".into());
        }

        if !failures.is_empty() {
            for f in &failures {
                eprintln!("[FAIL] {f}");
            }
            std::process::exit(1);
        }
        println!("[PASS] All HF Propagation Advisor benchmark + operator-path regression gates satisfied.");
    }
}
