//! Held-out 28-scenario HF Channel-Busy A/B benchmark (`classic` vs `shadow` vs `ml`).
//!
//! Uses strictly disjoint PRNG seeds (`50_000..50_027`, never seen by `ohf-busy-datagen` at
//! `200_000+`) across 12 CLEAR interference/QRN/birdie/first-second scenarios and 16 weak-to-
//! ultraweak BUSY scenarios (including unexcluded wide-mode OHFD beacons) — covering first-second
//! startup (`0.1..6 s`), early-session (45 s), and steady-state (96 s, `adapt_ready == true` on
//! non-birdie noise/QRN clips with mature `slow_stat`) operating regimes.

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
#[command(name = "ohf-busy-bench", about = "Held-out 28-scenario Classic vs Shadow vs ML BUSY benchmark & CI gate")]
struct Cli {
    /// Optional sensitivity preset ("normal" or "low").
    #[arg(long, default_value = "normal")]
    sensitivity: String,
    /// Optional JSON output path.
    #[arg(long)]
    json_out: Option<std::path::PathBuf>,
    /// Enforce CI regression gates (exit non-zero on any failure).
    #[arg(long, default_value_t = false)]
    assert_gates: bool,
}

struct BusyScenario {
    name: &'static str,
    is_busy: bool,
    exclude_ohfd: bool,
    audio: Vec<f64>,
    sig_start_s: f64,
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

    // --- 8 early-session CLEAR scenarios (target: 0% False-BUSY) ---
    {
        let mut rng = Rng64::from_seed(50_000);
        let audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_awgn_band",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s: 0.0,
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
            sig_start_s,
            eval_start_s,
            eval_end_s,
        });
    }

    // --- 12 early-session BUSY scenarios (target: high True-BUSY Recall, fast TTD) ---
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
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
            sig_start_s,
            eval_start_s,
            eval_end_s,
        });
    }

    // --- 6 steady-state (96 s) scenarios evaluated at t = 70..92 s (mature `slow_stat`;
    // `adapt_ready == true` on the 5 non-birdie scenarios, while persistent multi-birdies
    // intentionally hold `adapt_ready` off on `steady_clear_birdies_hum_qrn_96s`) ---
    let ss_dur_s = 96.0;
    let ss_n = (ss_dur_s * FS) as usize;
    let ss_sig_start_s = 69.0;
    let ss_eval_start_s = 70.0;
    let ss_eval_end_s = 92.0;
    let ss_sig_dur_s = 23.0;
    let ss_sig_len = (ss_sig_dur_s * FS) as usize;
    let ss_sig_idx = (ss_sig_start_s * FS) as usize;

    // Steady-state CLEAR #1: AWGN band noise after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_020);
        let audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        out.push(BusyScenario {
            name: "steady_clear_awgn_96s",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // Steady-state CLEAR #2: heavy 80m storm QRN after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_021);
        let mut audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 5.5, 13.0, 25.0, 300.0, 2700.0, &mut rng);
        out.push(BusyScenario {
            name: "steady_clear_80m_storm_qrn_96s",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // Steady-state CLEAR #3: shack birdies + hum + moderate QRN after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_022);
        let mut audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 1.5, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 3.0, 11.0, 21.0, 300.0, 2700.0, &mut rng);
        add_birdies_and_hum(&mut audio, noise_rms, &[820.0, 1640.0], 11.0, 0.18, &mut rng);
        out.push(BusyScenario {
            name: "steady_clear_birdies_hum_qrn_96s",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // Steady-state BUSY #1: weak FT8 -10 dB arriving after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_023);
        let mut audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ft8_signal(ss_sig_len, 1410.0, -10.0, noise_rms, 0.35, &mut rng);
        mix_segment(&mut audio, ss_sig_idx, &sig);
        out.push(BusyScenario {
            name: "steady_busy_ft8_neg10db_96s",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // Steady-state BUSY #2: weak CW -4 dB in 80m QRN arriving after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_024);
        let mut audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 2.2, 10.0, 19.0, 300.0, 2700.0, &mut rng);
        let sig = gen_cw_signal(ss_sig_len, 940.0, 18.0, -4.0, noise_rms, 0.4, &mut rng);
        mix_segment(&mut audio, ss_sig_idx, &sig);
        out.push(BusyScenario {
            name: "steady_busy_cw_neg4db_in_qrn_96s",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // Steady-state BUSY #3: weak SSB voice +2 dB arriving after >70 s adaptation
    {
        let mut rng = Rng64::from_seed(50_025);
        let mut audio = gen_band_noise(ss_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ssb_voice(ss_sig_len, 2.0, noise_rms, 0.3, &mut rng);
        mix_segment(&mut audio, ss_sig_idx, &sig);
        out.push(BusyScenario {
            name: "steady_busy_ssb_plus2db_96s",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            sig_start_s: ss_sig_start_s,
            eval_start_s: ss_eval_start_s,
            eval_end_s: ss_eval_end_s,
        });
    }
    // First-second CLEAR: AWGN + light QRN evaluated right after floor init (0.1..6.0 s)
    {
        let mut rng = Rng64::from_seed(50_026);
        let fs_n = (8.0 * FS) as usize;
        let mut audio = gen_band_noise(fs_n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        add_static_crashes(&mut audio, noise_rms, 1.5, 9.0, 17.0, 300.0, 2700.0, &mut rng);
        out.push(BusyScenario {
            name: "clear_first_second_0p1_to_6s",
            is_busy: false,
            exclude_ohfd: false,
            audio,
            sig_start_s: 0.0,
            eval_start_s: 0.1,
            eval_end_s: 6.0,
        });
    }
    // Wide-mode unexcluded OHFD beacon at 2600 Hz (+4 dB): must be detected as BUSY
    {
        let mut rng = Rng64::from_seed(50_027);
        let mut audio = gen_band_noise(n, noise_rms, 300.0, 2700.0, 0.0, &mut rng);
        let sig = gen_ohfd_subband_beacon(sig_len, 4.0, noise_rms, &mut rng);
        mix_segment(&mut audio, sig_idx, &sig);
        out.push(BusyScenario {
            name: "busy_ohfd_unexcluded_wide",
            is_busy: true,
            exclude_ohfd: false,
            audio,
            sig_start_s,
            eval_start_s,
            eval_end_s,
        });
    }

    out
}

#[derive(Debug, Clone)]
struct EvalResult {
    busy_pct: f64,
    ttd_sec: Option<f64>,
    adapt_ready_at_eval: bool,
    hop_busy_from_onset: Vec<bool>,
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
    let mut pre_sig_busy = false;
    let mut adapt_ready_at_eval = false;
    let mut hop_busy_from_onset = Vec::new();

    while pos + hop <= sc.audio.len() {
        let b = det.push(&sc.audio[pos..pos + hop]);
        let t_s = ((pos + hop) as f64) / FS;
        pos += hop;
        if sc.is_busy && t_s < sc.sig_start_s {
            pre_sig_busy = b;
        } else if sc.is_busy && t_s >= sc.sig_start_s && t_s <= sc.eval_end_s {
            hop_busy_from_onset.push(b);
            if first_busy_s.is_none() {
                if !b {
                    // Once BUSY drops after a pre-signal false alarm, allow normal TTD measurement.
                    pre_sig_busy = false;
                } else if !pre_sig_busy {
                    first_busy_s = Some(t_s - sc.sig_start_s);
                }
            }
        }
        if t_s >= sc.eval_start_s && t_s <= sc.eval_end_s {
            if eval_hops == 0 {
                adapt_ready_at_eval = det
                    .adaptive_levels()
                    .get("adapt_ready")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            }
            eval_hops += 1;
            if b {
                busy_hops += 1;
            }
        }
    }
    EvalResult {
        busy_pct: 100.0 * (busy_hops as f64) / (eval_hops.max(1) as f64),
        ttd_sec: first_busy_s,
        adapt_ready_at_eval,
        hop_busy_from_onset,
    }
}

fn main() {
    let cli = Cli::parse();
    let scenarios = build_heldout_scenarios();
    println!(
        "=== Held-Out {}-Scenario HF BUSY A/B Benchmark (model={}, sensitivity={}) ===",
        scenarios.len(),
        ML_BUSY_MODEL_VERSION,
        cli.sensitivity
    );
    println!(
        "{:<34} | {:>5} | {:>5} | {:>10} | {:>10} | {:>10} | {:>8}",
        "Scenario", "Truth", "Adapt", "Classic %", "Shadow %", "ML %", "Delta"
    );
    println!("{}", "-".repeat(100));

    let mut cl_fprs = Vec::new();
    let mut ml_fprs = Vec::new();
    let mut cl_tprs = Vec::new();
    let mut ml_tprs = Vec::new();
    let mut max_shadow_diff = 0.0_f64;
    let mut total_classic_busy_ml_clear_hops = 0u64;
    let mut json_rows = Vec::new();

    for sc in &scenarios {
        let rc = eval_scenario(sc, BusyMlMode::Classic, &cli.sensitivity);
        let rs = eval_scenario(sc, BusyMlMode::Shadow, &cli.sensitivity);
        let rm = eval_scenario(sc, BusyMlMode::Ml, &cli.sensitivity);
        max_shadow_diff = max_shadow_diff.max((rs.busy_pct - rc.busy_pct).abs());
        let classic_busy_ml_clear: u64 = rc
            .hop_busy_from_onset
            .iter()
            .zip(rm.hop_busy_from_onset.iter())
            .filter(|(&c, &m)| c && !m)
            .count() as u64;
        total_classic_busy_ml_clear_hops += classic_busy_ml_clear;
        let delta = rm.busy_pct - rc.busy_pct;
        println!(
            "{:<34} | {:>5} | {:>5} | {:>9.1}% | {:>9.1}% | {:>9.1}% | {:>+7.1}%",
            sc.name,
            if sc.is_busy { "BUSY" } else { "CLEAR" },
            if rm.adapt_ready_at_eval { "yes" } else { "no" },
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
            "adapt_ready_at_eval": rm.adapt_ready_at_eval,
            "classic_busy_pct": rc.busy_pct,
            "shadow_busy_pct": rs.busy_pct,
            "ml_busy_pct": rm.busy_pct,
            "classic_busy_ml_clear_hops": classic_busy_ml_clear,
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
    println!("{}", "-".repeat(100));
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
    println!(
        "SUMMARY: Classic-busy / ML-clear onset+eval hops = {total_classic_busy_ml_clear_hops}"
    );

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
            "classic_busy_ml_clear_hops": total_classic_busy_ml_clear_hops,
            "scenarios": json_rows,
        }))
        .unwrap();
        std::fs::write(p, body).expect("write json_out");
    }

    if cli.assert_gates {
        let mut failures = Vec::new();
        if max_shadow_diff > 0.0 {
            failures.push(format!(
                "Shadow mode diverged from Classic: max diff {max_shadow_diff:.6}%"
            ));
        }
        if total_classic_busy_ml_clear_hops > 0 {
            failures.push(format!(
                "ML Active cleared BUSY on {total_classic_busy_ml_clear_hops} hop(s) while Classic was BUSY"
            ));
        }
        if ml_fpr > 1.0 {
            failures.push(format!("ML Clear False-BUSY {ml_fpr:.2}% > 1.00% gate"));
        }
        if ml_tpr < cl_tpr + 5.0 {
            failures.push(format!(
                "ML Signal Recall {ml_tpr:.2}% did not exceed Classic {cl_tpr:.2}% by >= 5.0 pp"
            ));
        }
        if !failures.is_empty() {
            for f in &failures {
                eprintln!("[FAIL] {f}");
            }
            std::process::exit(1);
        }
        println!("[PASS] All ML BUSY benchmark regression gates satisfied.");
    }
}
