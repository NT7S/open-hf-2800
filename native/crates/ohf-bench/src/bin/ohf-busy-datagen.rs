//! Multi-threaded synthetic HF dataset generator for ML Channel-Busy (`ohf-rig::ml_busy`).
//!
//! Feeds randomized 48 kHz HF receiver audio (clean noise, 80m/40m static crashes, severe storm
//! QRN, persistent birdies/hum, excluded OHFD beacons, and weak-to-strong FT8/CW/SSB/RTTY/PSK31/
//! Open-HF-2800 signals with and without QRN) directly through the live `ChannelBusyDetector` so
//! train-serve feature skew is mathematically zero.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use clap::Parser;
use ohf_bench::busy_sim::{
    add_birdies_and_hum, add_static_crashes, default_wide_carrier, gen_band_noise, gen_cw_signal,
    gen_ft8_signal, gen_ohf_burst_signal, gen_ohfd_subband_beacon, gen_psk31_signal,
    gen_rtty_signal, gen_ssb_voice, mix_segment, FS,
};
use ohf_bench::channel::Rng64;
use ohf_phy::HarqPhyModem;
use ohf_proto::GearId;
use ohf_rig::{
    BusyDetectorConfig, BusyMlMode, ChannelBusyDetector, ML_BUSY_FEATURE_NAMES,
    ML_BUSY_NUM_FEATURES,
};

#[derive(Parser)]
#[command(name = "ohf-busy-datagen", about = "Generate labeled HF BUSY ML training dataset")]
struct Cli {
    /// Number of independent randomized HF recordings (half 46 s early-session, half 96 s steady-state).
    #[arg(long, default_value_t = 360)]
    recordings: usize,
    /// Number of worker threads (0 = available_parallelism).
    #[arg(long, default_value_t = 0)]
    threads: usize,
    /// Base PRNG seed (disjoint from held-out ohf-busy-bench seeds 50_000..50_099).
    #[arg(long, default_value_t = 200_000)]
    seed_base: u64,
    /// Keep every Nth hop inside labeled windows (~4 = 85 ms spacing).
    #[arg(long, default_value_t = 4)]
    hop_stride: usize,
    /// Output CSV path.
    #[arg(long, default_value = "/tmp/ohf_ml_busy_train.csv")]
    out: PathBuf,
}

fn rand_uniform(rng: &mut Rng64, lo: f64, hi: f64) -> f64 {
    lo + (hi - lo) * rng.next_f64()
}

fn main() {
    let cli = Cli::parse();
    let t0 = Instant::now();
    let n_threads = if cli.threads == 0 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    } else {
        cli.threads
    };

    let out_file = File::create(&cli.out).expect("create output CSV");
    let writer = Arc::new(Mutex::new(BufWriter::with_capacity(1 << 20, out_file)));
    {
        let mut w = writer.lock().unwrap();
        for name in ML_BUSY_FEATURE_NAMES {
            write!(w, "{name},").unwrap();
        }
        writeln!(w, "rec_id,kind,label").unwrap();
    }

    let next_rec = Arc::new(AtomicUsize::new(0));
    let total_rows = Arc::new(AtomicUsize::new(0));
    let total_recs = cli.recordings;
    let seed_base = cli.seed_base;
    let hop_stride = cli.hop_stride.max(1);

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            let writer = Arc::clone(&writer);
            let next_rec = Arc::clone(&next_rec);
            let total_rows = Arc::clone(&total_rows);
            s.spawn(move || {
                let phy = HarqPhyModem::default();
                let mut local_buf = String::with_capacity(64 * 1024);

                loop {
                    let rid = next_rec.fetch_add(1, Ordering::Relaxed);
                    if rid >= total_recs {
                        break;
                    }
                    let mut rng = Rng64::from_seed(seed_base + (rid as u64) * 10_007);

                    // Half early-session (46 s) and half steady-state (96 s, crossing the 60 s
                    // `adapt_spread_sec` threshold so `adapt_ready == true` and `slow_stat` is
                    // fully matured on both clear and active-signal rows).
                    let steady_state = rid.is_multiple_of(2);
                    let dur_s = if steady_state { 96.0 } else { 46.0 };
                    let n_total = (dur_s * FS) as usize;
                    let noise_dbfs = rand_uniform(&mut rng, -62.0, -24.0);
                    let noise_rms = 10.0_f64.powf(noise_dbfs / 20.0);
                    let f_lo = rand_uniform(&mut rng, 250.0, 360.0);
                    let f_hi = rand_uniform(&mut rng, 2250.0, 2750.0);
                    let drift_db = if rng.next_f64() < 0.30 {
                        rand_uniform(&mut rng, 0.8, 2.5)
                    } else {
                        0.0
                    };
                    let mut audio = gen_band_noise(n_total, noise_rms, f_lo, f_hi, drift_db, &mut rng);

                    // Background QRN static crashes (present throughout 45% of recordings)
                    let has_qrn = rng.next_f64() < 0.48;
                    if has_qrn {
                        let severe = rng.next_f64() < 0.40;
                        let rate = if severe {
                            rand_uniform(&mut rng, 3.0, 8.5)
                        } else {
                            rand_uniform(&mut rng, 0.6, 3.2)
                        };
                        let lo_pk = if severe { 12.0 } else { 8.0 };
                        let hi_pk = if severe { 27.0 } else { 20.0 };
                        add_static_crashes(&mut audio, noise_rms, rate, lo_pk, hi_pk, f_lo, f_hi, &mut rng);
                    }

                    // Persistent shack birdies (1-3 harmonics) + optional 60/120 Hz hum (present from t=0)
                    let mut birdies = Vec::new();
                    if rng.next_f64() < 0.34 {
                        let nb = (rng.next_u64() % 3 + 1) as usize;
                        for _ in 0..nb {
                            birdies.push(rand_uniform(&mut rng, 500.0, 2300.0));
                        }
                    }
                    let hum = if rng.next_f64() < 0.30 {
                        rand_uniform(&mut rng, 0.05, 0.25)
                    } else {
                        0.0
                    };
                    if !birdies.is_empty() || hum > 0.0 {
                        let b_snr = rand_uniform(&mut rng, 4.0, 14.0);
                        add_birdies_and_hum(&mut audio, noise_rms, &birdies, b_snr, hum, &mut rng);
                    }

                    // Narrow-mode OHFD sub-band exclusion on 15% of recordings
                    let exclude_ohfd = rng.next_f64() < 0.15;
                    if exclude_ohfd && rng.next_f64() < 0.70 {
                        let ohfd_snr = rand_uniform(&mut rng, -2.0, 12.0);
                        let ohfd = gen_ohfd_subband_beacon(n_total, ohfd_snr, noise_rms, &mut rng);
                        mix_segment(&mut audio, 0, &ohfd);
                    }

                    // Decide whether this recording has a clear-only eval window (42%) or active
                    // signal segments (58%). Mixing clean+signal segments inside the same recording
                    // teaches fast onset/offset discrimination as well as steady-state classification.
                    let is_clear_only = rng.next_f64() < 0.42;
                    let mut busy_windows: Vec<(f64, f64, &'static str)> = Vec::new();
                    if !is_clear_only {
                        let sig_start = if steady_state {
                            rand_uniform(&mut rng, 66.0, 74.0)
                        } else {
                            rand_uniform(&mut rng, 21.5, 25.0)
                        };
                        let sig_dur = if steady_state {
                            rand_uniform(&mut rng, 12.0, 16.0)
                        } else {
                            rand_uniform(&mut rng, 10.0, 15.0)
                        };
                        let sig_len = (sig_dur * FS) as usize;
                        let start_idx = (sig_start * FS) as usize;
                        let max_f = if exclude_ohfd { 2320.0 } else { (f_hi - 220.0).max(1600.0) };
                        let fading = if rng.next_f64() < 0.55 {
                            rand_uniform(&mut rng, 0.15, 1.4)
                        } else {
                            0.0
                        };

                        let kind_pick = rng.next_u64() % 6;
                        let (sig, kind_name) = match kind_pick {
                            0 => {
                                let snr = rand_uniform(&mut rng, -13.0, 10.0);
                                let f = rand_uniform(&mut rng, 450.0, max_f - 80.0);
                                (gen_ft8_signal(sig_len, f, snr, noise_rms, fading, &mut rng), "ft8")
                            }
                            1 => {
                                let snr = rand_uniform(&mut rng, -6.0, 14.0);
                                let f = rand_uniform(&mut rng, 450.0, max_f);
                                let wpm = rand_uniform(&mut rng, 13.0, 26.0);
                                (gen_cw_signal(sig_len, f, wpm, snr, noise_rms, fading, &mut rng), "cw")
                            }
                            2 => {
                                let snr = rand_uniform(&mut rng, -1.0, 16.0);
                                (gen_ssb_voice(sig_len, snr, noise_rms, fading, &mut rng), "ssb")
                            }
                            3 => {
                                let snr = rand_uniform(&mut rng, -8.0, 12.0);
                                let f = rand_uniform(&mut rng, 550.0, max_f - 100.0);
                                (gen_rtty_signal(sig_len, f, snr, noise_rms, fading, &mut rng), "rtty")
                            }
                            4 => {
                                let snr = rand_uniform(&mut rng, -10.0, 10.0);
                                let f = rand_uniform(&mut rng, 500.0, max_f);
                                (gen_psk31_signal(sig_len, f, snr, noise_rms, fading, &mut rng), "psk31")
                            }
                            _ => {
                                let narrow_ohf = rng.next_f64() < 0.45;
                                let (gear, c_hz, snr) = if narrow_ohf {
                                    let g = if rng.next_f64() < 0.5 { GearId::N1 } else { GearId::G0 };
                                    let f = rand_uniform(&mut rng, 600.0, 2100.0);
                                    (g, f, rand_uniform(&mut rng, -8.0, 10.0))
                                } else {
                                    let g = if rng.next_f64() < 0.5 { GearId::G1 } else { GearId::G2 };
                                    (g, default_wide_carrier(), rand_uniform(&mut rng, -2.0, 14.0))
                                };
                                (
                                    gen_ohf_burst_signal(&phy, sig_len, gear, c_hz, snr, noise_rms, fading, &mut rng),
                                    "ohf",
                                )
                            }
                        };
                        mix_segment(&mut audio, start_idx, &sig);
                        busy_windows.push((sig_start, sig_start + sig_dur, kind_name));
                    }

                    // Feed through the exact live ChannelBusyDetector (capture_ml_features=true
                    // extracts the 24 features while keeping Classic decisions intact).
                    let mut det = ChannelBusyDetector::new(BusyDetectorConfig {
                        ml_mode: BusyMlMode::Classic,
                        capture_ml_features: true,
                        ..BusyDetectorConfig::default()
                    });
                    if exclude_ohfd {
                        det.set_exclude_band_hz(Some((2480.0, 2720.0)));
                    }

                    let hop = det.hop;
                    let mut pos = 0usize;
                    let mut hop_idx = 0usize;
                    while pos + hop <= audio.len() {
                        det.push(&audio[pos..pos + hop]);
                        let t_s = ((pos + hop) as f64) / FS;
                        pos += hop;
                        hop_idx += 1;

                        // Start labeling at 6 s on non-birdie clear/QRN recordings so the model
                        // learns early-session QRN behavior while the 35 s floor is still warming
                        // up; wait 20 s when birdies or wanted signals are present (15 s birdie
                        // adaptation window).
                        let warmup_s = if is_clear_only && birdies.is_empty() {
                            6.0
                        } else {
                            20.0
                        };
                        if t_s < warmup_s || !hop_idx.is_multiple_of(hop_stride) {
                            continue;
                        }
                        let Some(feats) = det.last_ml_features() else {
                            continue;
                        };

                        // Exclude +/- 0.25 s boundary transitions around signal onset/offset for clean labels
                        let mut label_opt: Option<(u8, &'static str)> = Some((
                            0,
                            if has_qrn {
                                "clear_qrn"
                            } else if !birdies.is_empty() {
                                "clear_birdie"
                            } else if exclude_ohfd {
                                "clear_ohfd_excl"
                            } else {
                                "clear_noise"
                            },
                        ));
                        for &(w0, w1, kname) in &busy_windows {
                            if t_s >= w0 + 0.25 && t_s <= w1 - 0.25 {
                                label_opt = Some((1, kname));
                                break;
                            } else if (t_s >= w0 - 0.25 && t_s < w0 + 0.25)
                                || (t_s > w1 - 0.25 && t_s <= w1 + 0.25)
                            {
                                label_opt = None;
                                break;
                            }
                        }
                        let Some((lbl, kind)) = label_opt else {
                            continue;
                        };

                        use std::fmt::Write as _;
                        for &v in &feats[..ML_BUSY_NUM_FEATURES] {
                            let _ = write!(local_buf, "{v:.5},");
                        }
                        let _ = writeln!(local_buf, "{rid},{kind},{lbl}");
                        total_rows.fetch_add(1, Ordering::Relaxed);
                    }

                    if local_buf.len() >= 48 * 1024 {
                        let mut w = writer.lock().unwrap();
                        w.write_all(local_buf.as_bytes()).unwrap();
                        local_buf.clear();
                    }

                    if (rid + 1).is_multiple_of(40) || rid + 1 == total_recs {
                        eprintln!(
                            "[ohf-busy-datagen] {}/{total_recs} recordings ({} rows, {:.1}s)",
                            rid + 1,
                            total_rows.load(Ordering::Relaxed),
                            t0.elapsed().as_secs_f64()
                        );
                    }
                }

                if !local_buf.is_empty() {
                    let mut w = writer.lock().unwrap();
                    w.write_all(local_buf.as_bytes()).unwrap();
                }
            });
        }
    });

    writer.lock().unwrap().flush().unwrap();
    println!(
        "Done: {total_recs} recordings -> {} labeled rows in {:.1}s -> {}",
        total_rows.load(Ordering::Relaxed),
        t0.elapsed().as_secs_f64(),
        cli.out.display()
    );
}
