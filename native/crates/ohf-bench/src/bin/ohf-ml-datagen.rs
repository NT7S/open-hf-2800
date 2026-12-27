//! Multi-threaded synthetic HF dataset generator for ML ACM (`ohf-l2::ml_acm`).
//!
//! Runs randomized Watterson / QSB / PA / QRN / CW-QRM / IF-filter / CFO-SRO-hum trajectories
//! completely disjoint from the 27 held-out `ohf-scorecard` scenarios, extracts the EXACT
//! 28-feature causal vector via `ohf_l2::ml_acm::extract_ml_features`, and evaluates every
//! candidate gear on the active ladder (Wide `G0..G7`, Legacy Narrow `G0..N3`, or Phase B
//! Narrow `G0..N5`) against the true next-burst future channel realization using the real
//! `HarqPhyModem` (RV0 and soft-combined RV0+RV1).

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use clap::Parser;
use num_complex::Complex64;
use ohf_bench::channel::{
    apply_path_profile_at, ChannelConfig, ChannelPreset, CwQrmConfig, IfFilterConfig, PaPreset,
    PathProfile, QrnPreset, QsbProfile, Rng64, WattersonPath,
};
use ohf_l2::acm::{GearProfile, GEAR_LADDER, NARROW_GEAR_LADDER, NARROW_GEAR_LADDER_LEGACY};
use ohf_l2::ml_acm::{
    extract_ml_features, RxChannelTracker, ML_ACM_FEATURE_NAMES, ML_ACM_NUM_FEATURES,
};
use ohf_phy::{DecodeMode, HarqPhyModem};
use ohf_proto::{GearId, USB_CARRIER_HZ};

#[derive(Parser)]
#[command(name = "ohf-ml-datagen", about = "Generate physically labeled HF ML ACM dataset")]
struct Cli {
    /// Number of randomized HF channel trajectories to simulate.
    #[arg(long, default_value_t = 640)]
    trajectories: usize,
    /// Number of causal burst steps per trajectory.
    #[arg(long, default_value_t = 8)]
    steps: usize,
    /// Number of worker threads (0 = available_parallelism).
    #[arg(long, default_value_t = 0)]
    threads: usize,
    /// Base PRNG seed (disjoint from held-out scorecard seeds 1001..3009).
    #[arg(long, default_value_t = 200_000)]
    seed_base: u64,
    /// Output CSV path.
    #[arg(long, default_value = "/tmp/ohf_ml_acm_train.csv")]
    out: PathBuf,
}

struct PreEncodedGear {
    gear: GearId,
    seq: u16,
    rv0_bb: Vec<Complex64>,
    rv1_bb: Vec<Complex64>,
    rv2_bb: Vec<Complex64>,
    dur_sec: f64,
}

fn preencode_gear(phy: &HarqPhyModem, gp: GearProfile, seq: u16) -> PreEncodedGear {
    // Match live full `DATA_BURST` framing (`max_chunk_bytes * max_subframes`) for the specific
    // ladder profile so wide, legacy narrow, and Phase B narrow (`N0..N5`) all have exact sizes.
    let payload_len = gp.max_chunk_bytes * gp.max_subframes;
    let mut rng = Rng64::from_seed(0xC0DE_0000 ^ (gp.gear_id as u64) ^ ((seq as u64) << 16));
    let mut payload = vec![0u8; payload_len];
    rng.fill_bytes(&mut payload);
    let rv0 = phy
        .encode_harq_burst(&payload, gp.gear_id, "NT7S", seq, 0, USB_CARRIER_HZ as f64, -1.5)
        .expect("encode rv0");
    let rv1 = phy
        .encode_harq_burst(&payload, gp.gear_id, "NT7S", seq, 1, USB_CARRIER_HZ as f64, -1.5)
        .expect("encode rv1");
    let rv2 = phy
        .encode_harq_burst(&payload, gp.gear_id, "NT7S", seq, 2, USB_CARRIER_HZ as f64, -1.5)
        .expect("encode rv2");
    PreEncodedGear {
        gear: gp.gear_id,
        seq,
        rv0_bb: rv0.baseband_iq,
        rv1_bb: rv1.baseband_iq,
        rv2_bb: rv2.baseband_iq,
        dur_sec: rv0.duration_sec,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LadderKind {
    Wide,
    NarrowLegacy,
    NarrowV2,
}

fn rand_uniform(rng: &mut Rng64, lo: f64, hi: f64) -> f64 {
    lo + (hi - lo) * rng.next_f64()
}

fn rand_log_uniform(rng: &mut Rng64, lo: f64, hi: f64) -> f64 {
    (lo.ln() + (hi.ln() - lo.ln()) * rng.next_f64()).exp()
}

fn sample_random_profile(rng: &mut Rng64) -> (PathProfile, LadderKind) {
    // 66% Wide (G0..G7), 22% Phase B Narrow (G0..N5), 12% Legacy Narrow (G0..N3)
    let mode_r = rng.next_f64();
    let kind = if mode_r < 0.66 {
        LadderKind::Wide
    } else if mode_r < 0.88 {
        LadderKind::NarrowV2
    } else {
        LadderKind::NarrowLegacy
    };
    let narrow_only = kind != LadderKind::Wide;
    let snr_pep_db = if narrow_only {
        rand_uniform(rng, -4.0, 28.0)
    } else {
        rand_uniform(rng, -4.0, 36.0)
    };

    let pa_r = rng.next_f64();
    let pa = if pa_r < 0.45 {
        PaPreset::Tier1ClassAb
    } else if pa_r < 0.65 {
        PaPreset::Tier2Dpd
    } else if pa_r < 0.85 {
        PaPreset::OverdrivenAlc
    } else {
        PaPreset::LinearBypass
    };

    let ch_r = rng.next_f64();
    let channel = if ch_r < 0.20 {
        ChannelPreset::Awgn.config()
    } else if ch_r < 0.28 {
        // Long-path echo across v0.6.2 wide equalizer horizon (2.5..5.8 ms)
        let d = rand_uniform(rng, 2.5, 5.8);
        let fd = rand_log_uniform(rng, 0.2, 2.0);
        let p0 = rand_uniform(rng, 0.45, 0.65);
        ChannelConfig {
            name: "RandLongPath".into(),
            delays_ms: vec![0.0, d],
            doppler_spread_hz: fd,
            path_powers: vec![p0, 1.0 - p0],
            fading: true,
            num_sinusoids: 48,
        }
    } else {
        let n_paths = if rng.next_f64() < 0.72 { 2 } else { 3 };
        let max_d = rand_log_uniform(rng, 0.2, 4.2);
        let fd = rand_log_uniform(rng, 0.05, 6.5);
        let (delays_ms, path_powers) = if n_paths == 2 {
            let p0 = rand_uniform(rng, 0.45, 0.75);
            (vec![0.0, max_d], vec![p0, 1.0 - p0])
        } else {
            let d1 = max_d * rand_uniform(rng, 0.3, 0.7);
            let p0 = rand_uniform(rng, 0.40, 0.60);
            let p1 = rand_uniform(rng, 0.20, 0.40);
            let p2 = (1.0 - p0 - p1).max(0.10);
            let s = p0 + p1 + p2;
            (vec![0.0, d1, max_d], vec![p0 / s, p1 / s, p2 / s])
        };
        ChannelConfig {
            name: "RandWatterson".into(),
            delays_ms,
            doppler_spread_hz: fd,
            path_powers,
            fading: true,
            num_sinusoids: 48,
        }
    };

    let mut prof = PathProfile::new(snr_pep_db, ChannelPreset::Awgn, pa).with_channel(channel);
    if narrow_only {
        prof = prof.with_occ_bw(400.0);
    }

    let qsb_r = rng.next_f64();
    if qsb_r < 0.38 {
        prof.qsb = QsbProfile::Sinusoidal {
            depth_db: rand_uniform(rng, 4.0, 18.0),
            period_sec: rand_uniform(rng, 10.0, 45.0),
            phase_rad: rand_uniform(rng, 0.0, std::f64::consts::TAU),
        };
    } else if qsb_r < 0.62 {
        prof.qsb = QsbProfile::StepFade {
            start_sec: rand_uniform(rng, 3.0, 16.0),
            duration_sec: rand_uniform(rng, 6.0, 22.0),
            drop_db: rand_uniform(rng, 6.0, 18.0),
        };
    }

    let qrn_r = rng.next_f64();
    if qrn_r < 0.20 {
        prof = prof.with_qrn(QrnPreset::Summer40m);
    } else if qrn_r < 0.35 {
        prof = prof.with_qrn(QrnPreset::SevereStorm);
    }

    if !narrow_only && rng.next_f64() < 0.18 {
        let mut off = rand_uniform(rng, -900.0, 900.0);
        if off.abs() < 120.0 {
            off = if off >= 0.0 { 220.0 } else { -220.0 };
        }
        prof.cw_qrm = Some(CwQrmConfig {
            offset_hz: off,
            sir_pep_db: rand_uniform(rng, 4.0, 18.0),
            wpm: rand_uniform(rng, 14.0, 25.0),
        });
    }

    if !narrow_only && rng.next_f64() < 0.18 {
        // Cover both pinched 1.9..2.3 kHz roofing filters and typical 2.4..2.7 kHz SSB DSP filters.
        prof.if_filter = Some(IfFilterConfig {
            passband_bw_hz: rand_uniform(rng, 1900.0, 2700.0),
            center_offset_hz: rand_uniform(rng, -130.0, 130.0),
        });
    }

    if rng.next_f64() < 0.25 {
        prof.cfo_hz = rand_uniform(rng, -185.0, 185.0);
        prof.sro_ppm = rand_uniform(rng, -125.0, 125.0);
    }
    if rng.next_f64() < 0.12 {
        let freq = if rng.next_f64() < 0.5 { 60.0 } else { 50.0 };
        prof.hum = Some((freq, rand_uniform(rng, 0.04, 0.14)));
    }

    (prof, kind)
}

fn find_preencoded(bank: &[PreEncodedGear], gear: GearId) -> &PreEncodedGear {
    bank.iter().find(|g| g.gear == gear).expect("gear in bank")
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

    let init_phy = HarqPhyModem::default();
    let bank_wide: Arc<Vec<PreEncodedGear>> = Arc::new(
        GEAR_LADDER
            .iter()
            .enumerate()
            .map(|(i, &gp)| preencode_gear(&init_phy, gp, (i as u16) + 1))
            .collect(),
    );
    let bank_narrow_legacy: Arc<Vec<PreEncodedGear>> = Arc::new(
        NARROW_GEAR_LADDER_LEGACY
            .iter()
            .enumerate()
            .map(|(i, &gp)| preencode_gear(&init_phy, gp, (i as u16) + 21))
            .collect(),
    );
    let bank_narrow_v2: Arc<Vec<PreEncodedGear>> = Arc::new(
        NARROW_GEAR_LADDER
            .iter()
            .enumerate()
            .map(|(i, &gp)| preencode_gear(&init_phy, gp, (i as u16) + 41))
            .collect(),
    );

    let out_file = File::create(&cli.out).expect("create output CSV");
    let writer = Arc::new(Mutex::new(BufWriter::with_capacity(1 << 20, out_file)));
    {
        let mut w = writer.lock().unwrap();
        for name in ML_ACM_FEATURE_NAMES {
            write!(w, "{name},").unwrap();
        }
        writeln!(w, "traj_id,step_id,cand_gear,rv0_ok,rv01_ok").unwrap();
    }

    let next_traj = Arc::new(AtomicUsize::new(0));
    let total_rows = Arc::new(AtomicUsize::new(0));
    let total_trajs = cli.trajectories;
    let steps = cli.steps;
    let seed_base = cli.seed_base;

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            let bank_wide = Arc::clone(&bank_wide);
            let bank_narrow_legacy = Arc::clone(&bank_narrow_legacy);
            let bank_narrow_v2 = Arc::clone(&bank_narrow_v2);
            let writer = Arc::clone(&writer);
            let next_traj = Arc::clone(&next_traj);
            let total_rows = Arc::clone(&total_rows);
            s.spawn(move || {
                let mut local_buf = String::with_capacity(64 * 1024);

                loop {
                    let tid = next_traj.fetch_add(1, Ordering::Relaxed);
                    if tid >= total_trajs {
                        break;
                    }
                    let mut rng = Rng64::from_seed(seed_base + (tid as u64) * 7919);
                    let (prof, kind) = sample_random_profile(&mut rng);
                    let narrow_only = kind != LadderKind::Wide;
                    let extended_narrow = kind == LadderKind::NarrowV2;
                    let watterson = WattersonPath::new(prof.channel.clone(), &mut rng);
                    let (ladder, bank): (&[GearProfile], &[PreEncodedGear]) = match kind {
                        LadderKind::Wide => (&GEAR_LADDER[..], &bank_wide[..]),
                        LadderKind::NarrowLegacy => {
                            (&NARROW_GEAR_LADDER_LEGACY[..], &bank_narrow_legacy[..])
                        }
                        LadderKind::NarrowV2 => (&NARROW_GEAR_LADDER[..], &bank_narrow_v2[..]),
                    };

                    let mut tracker = RxChannelTracker::new();
                    let mut t_cur = rand_uniform(&mut rng, 0.2, 4.0);
                    let mut cur_probe_idx = if narrow_only {
                        ladder.iter().position(|p| p.gear_id == GearId::N1).unwrap_or(1)
                    } else {
                        ladder.iter().position(|p| p.gear_id == GearId::G2).unwrap_or(3)
                    }; // N1 or G2
                    // Fresh decoder per RV0 burst (retained ONLY across RV0 -> RV1 -> RV2 of the
                    // same burst so stale soft LLRs can never leak across steps or trajectories).
                    let mut probe_phy = HarqPhyModem::default();
                    let mut pending_rv: Option<u8> = None;

                    for step in 0..steps {
                        let probe_gear = ladder[cur_probe_idx].gear_id;
                        let probe_enc = find_preencoded(bank, probe_gear);
                        let cur_rv = pending_rv.unwrap_or(0);
                        if cur_rv == 0 {
                            probe_phy = HarqPhyModem::default();
                            probe_phy.clear_harq_entry("NT7S", probe_enc.seq);
                        }
                        let probe_bb = match cur_rv {
                            0 => &probe_enc.rv0_bb,
                            1 => &probe_enc.rv1_bb,
                            _ => &probe_enc.rv2_bb,
                        };
                        let rx_bb = apply_path_profile_at(
                            &prof,
                            &watterson,
                            probe_bb,
                            t_cur,
                            &mut rng,
                        );
                        let decode_mode = if probe_gear.is_narrow() {
                            DecodeMode::Narrow
                        } else {
                            DecodeMode::Wide
                        };
                        let rx_probe = probe_phy.decode_harq_baseband(
                            &rx_bb,
                            decode_mode,
                            250.0,
                            None,
                            3,
                            USB_CARRIER_HZ as f64,
                        );

                        if !rx_probe.detected || !rx_probe.header_ok {
                            // Step probe gear down on missed header, clear any HARQ chain, and
                            // advance virtual time by a realistic burst + timeout/turnaround interval.
                            cur_probe_idx = cur_probe_idx.saturating_sub(1);
                            pending_rv = None;
                            probe_phy = HarqPhyModem::default();
                            t_cur += probe_enc.dur_sec + rand_uniform(&mut rng, 1.8, 3.2);
                            continue;
                        }

                        let hist = tracker.observe(t_cur, &rx_probe, narrow_only);
                        // Full burst duration + realistic v0.6.2 SACK air + RX/TX turnaround.
                        let sack_turn = match kind {
                            LadderKind::Wide => rand_uniform(&mut rng, 0.9, 2.2),
                            LadderKind::NarrowV2 => rand_uniform(&mut rng, 1.8, 3.0),
                            LadderKind::NarrowLegacy => rand_uniform(&mut rng, 4.5, 6.2),
                        };
                        let t_next = t_cur + probe_enc.dur_sec + sack_turn;

                        // Evaluate EVERY candidate gear on the active ladder against the true future
                        // channel state at `t_next`.
                        let mut best_ok_idx = 0usize;
                        for (c_idx, gp) in ladder.iter().enumerate() {
                            let cand_enc = find_preencoded(bank, gp.gear_id);
                            let c_mode = if gp.gear_id.is_narrow() {
                                DecodeMode::Narrow
                            } else {
                                DecodeMode::Wide
                            };
                            // Fresh decoder instance for exact isolated RV0 + RV1 test
                            let mut c_phy = HarqPhyModem::default();
                            let mut cand_rng = Rng64::from_seed(
                                seed_base
                                    ^ ((tid as u64) << 24)
                                    ^ ((step as u64) << 12)
                                    ^ (c_idx as u64)
                                    ^ 0x9E37_79B9,
                            );
                            let bb0 = apply_path_profile_at(
                                &prof,
                                &watterson,
                                &cand_enc.rv0_bb,
                                t_next,
                                &mut cand_rng,
                            );
                            let res0 = c_phy.decode_harq_baseband(
                                &bb0,
                                c_mode,
                                250.0,
                                None,
                                3,
                                USB_CARRIER_HZ as f64,
                            );
                            let rv0_ok = res0.detected && res0.header_ok && res0.payload_ok;
                            let rv1_gap = match kind {
                                LadderKind::Wide => 1.3,
                                LadderKind::NarrowV2 => 2.4,
                                LadderKind::NarrowLegacy => 5.2,
                            };
                            let rv01_ok = if rv0_ok {
                                true
                            } else if res0.detected && res0.header_ok {
                                let t_rv1 = t_next + cand_enc.dur_sec + rv1_gap;
                                let bb1 = apply_path_profile_at(
                                    &prof,
                                    &watterson,
                                    &cand_enc.rv1_bb,
                                    t_rv1,
                                    &mut cand_rng,
                                );
                                let res1 = c_phy.decode_harq_baseband(
                                    &bb1,
                                    c_mode,
                                    250.0,
                                    None,
                                    3,
                                    USB_CARRIER_HZ as f64,
                                );
                                res1.detected && res1.header_ok && res1.payload_ok
                            } else {
                                false
                            };
                            if rv0_ok {
                                best_ok_idx = c_idx;
                            }

                            let feats = extract_ml_features(
                                &rx_probe,
                                &hist,
                                narrow_only,
                                extended_narrow,
                                c_idx,
                                gp,
                            );
                            use std::fmt::Write as _;
                            for &v in &feats[..ML_ACM_NUM_FEATURES] {
                                let _ = write!(local_buf, "{v:.5},");
                            }
                            let _ = writeln!(
                                local_buf,
                                "{tid},{step},{},{},{}",
                                gp.gear_id.as_str(),
                                u8::from(rv0_ok),
                                u8::from(rv01_ok)
                            );
                            total_rows.fetch_add(1, Ordering::Relaxed);
                        }

                        // Follow realistic HARQ repair chains (RV0 fail -> RV1 -> RV2) so the
                        // tracker observes real non-zero `rx_rv` and decoupled RV0/fail rates;
                        // otherwise advance to a realistic neighborhood of `best_ok_idx`.
                        if !rx_probe.payload_ok && cur_rv < 2 && rng.next_f64() < 0.70 {
                            pending_rv = Some(cur_rv + 1);
                        } else {
                            pending_rv = None;
                            let jitter = if rng.next_f64() < 0.25 {
                                if rng.next_f64() < 0.5 { 1isize } else { -1isize }
                            } else {
                                0
                            };
                            cur_probe_idx = ((best_ok_idx as isize) + jitter)
                                .clamp(0, (ladder.len() - 1) as isize)
                                as usize;
                        }
                        t_cur = t_next;

                        if local_buf.len() >= 48 * 1024 {
                            let mut w = writer.lock().unwrap();
                            w.write_all(local_buf.as_bytes()).unwrap();
                            local_buf.clear();
                        }
                    }

                    if (tid + 1).is_multiple_of(50) || tid + 1 == total_trajs {
                        eprintln!(
                            "[ohf-ml-datagen] {}/{total_trajs} trajectories ({} rows, {:.1}s)",
                            tid + 1,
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
        "Done: {} trajectories -> {} labeled rows in {:.1}s -> {}",
        total_trajs,
        total_rows.load(Ordering::Relaxed),
        t0.elapsed().as_secs_f64(),
        cli.out.display()
    );
}
