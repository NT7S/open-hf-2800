//! Synthetic HF ionospheric propagation dataset generator for `ohf-app::advisor` (`prop-gbdt-v1`).
//!
//! Uses a strictly disjoint high-bit seed domain (`0x1000_0000_0000_0000 | path_id`, never
//! overlapping `ohf-prop-bench` at `0x2000_0000_0000_0000 | path_id`) and extracts features
//! directly via `ohf_app::advisor::extract_prop_features` (zero train-serve skew).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Instant;

use clap::Parser;
use ohf_app::advisor::{extract_prop_features, slerp_latlon, PROP_FEATURE_NAMES, PROP_NUM_FEATURES};
use ohf_bench::channel::Rng64;
use ohf_bench::prop_sim::{draw_ionosphere, random_hf_scenario, simulate_hf_path_snr_db, PROP_BANDS};
use chrono::Datelike;

#[derive(Parser)]
#[command(name = "ohf-prop-datagen", about = "Generate labeled HF propagation training dataset")]
struct Cli {
    /// Number of independent global HF path scenarios (each evaluated across all 11 bands).
    #[arg(long, default_value_t = 8000)]
    paths: usize,
    /// High-bit domain prefix (disjoint from held-out ohf-prop-bench prefix 0x2000_0000_0000_0000).
    #[arg(long, default_value_t = 0x1000_0000_0000_0000)]
    seed_base: u64,
    /// Output CSV path.
    #[arg(long, default_value = "/tmp/ohf_ml_prop_train.csv")]
    out: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    let t0 = Instant::now();
    let f = File::create(&cli.out).expect("create output CSV");
    let mut w = BufWriter::with_capacity(1 << 20, f);
    for name in PROP_FEATURE_NAMES {
        write!(w, "{name},").unwrap();
    }
    writeln!(w, "path_id,band,snr_db,is_open").unwrap();

    let mut rows = 0usize;
    for pid in 0..cli.paths {
        let mut rng = Rng64::from_seed(cli.seed_base ^ (pid as u64));
        let (tx, rx, utc, solar, pwr_dbm) = random_hf_scenario(&mut rng);
        let mid = slerp_latlon(tx, rx, 0.5);
        let draw = draw_ionosphere(mid.0, utc.ordinal(), &solar, &mut rng);

        for &(bname, band_mhz) in &PROP_BANDS {
            let feats = extract_prop_features(tx, rx, utc, band_mhz, &solar, pwr_dbm);
            let snr_db = simulate_hf_path_snr_db(tx, rx, utc, band_mhz, &solar, pwr_dbm, &draw, &mut rng);
            let is_open = if snr_db >= -6.0 { 1u8 } else { 0u8 };
            for &v in &feats[..PROP_NUM_FEATURES] {
                write!(w, "{v:.5},").unwrap();
            }
            writeln!(w, "{pid},{bname},{snr_db:.3},{is_open}").unwrap();
            rows += 1;
        }
    }
    w.flush().unwrap();
    println!(
        "Done: {} paths x {} bands = {} rows in {:.2}s -> {}",
        cli.paths,
        PROP_BANDS.len(),
        rows,
        t0.elapsed().as_secs_f64(),
        cli.out.display()
    );
}
