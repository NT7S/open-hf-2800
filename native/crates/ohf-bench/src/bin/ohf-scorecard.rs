//! `ohf-scorecard` — CLI for running virtual-time two-station HF QSO benchmarks, grading real
//! on-air QSO telemetry logs, running Digital Twin replays, and extracting empirical HF channels
//! from recorded WAV/KiwiSDR audio.

use std::fs;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use ohf_bench::channel::EmpiricalChannelTrace;
use ohf_bench::harness::{
    canonical_scenarios, extended_scenarios, fast_smoke_scenarios, run_qso_scenario,
    scenario_by_name, stress_scenarios,
};
use ohf_bench::prop::load_space_weather_json;
use ohf_bench::scorecard::{
    default_usb_carrier_hz, extract_empirical_trace_from_wav, format_markdown_report,
    format_terminal_table, grade_on_air_sessions, load_session_input, render_html_report,
    run_digital_twin, synthesize_metadata_from_hints, GradeOptions, QsoMetadata,
    DEFAULT_MAX_IDLE_GAP_SEC,
};

#[derive(Parser)]
#[command(
    name = "ohf-scorecard",
    version,
    about = "open-hf-2800 HF channel benchmark & 4-rung Gap-to-Capacity QSO scorecard"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run closed-loop two-station virtual-time HF QSO simulations and print 4-rung scorecards.
    Sim {
        /// Suite preset: "fast" (4 smoke), "core"/"full" (12 canonical), "stress" (6 hardware/QRM), or "extended" (all 27).
        #[arg(long, default_value = "core")]
        suite: String,
        /// Optional single scenario name to run (overrides --suite).
        #[arg(long)]
        scenario: Option<String>,
        /// Optional empirical channel trace JSON (from `sound`) to replay through the harness.
        #[arg(long)]
        empirical: Option<PathBuf>,
        /// Print per-burst receiver telemetry trace (gear, true SNR, est SNR, EVM, tau, coh).
        #[arg(long, default_value_t = false)]
        verbose: bool,
        /// ACM policy mode: "classic", "shadow", "ml", "ml-vs-classic", or "classic-vs-ml".
        #[arg(long, default_value = "classic")]
        acm_mode: String,
        /// Optional path to write machine-readable scorecard JSON.
        #[arg(long)]
        json_out: Option<PathBuf>,
        /// Optional path to write Markdown table report.
        #[arg(long)]
        md_out: Option<PathBuf>,
        /// Optional path to write self-contained SVG/HTML waterfall report.
        #[arg(long)]
        html_out: Option<PathBuf>,
    },
    /// Grade a real on-air QSO from `ohf_session_*.jsonl` logs or `ohf-report-*.zip` bundles.
    Score {
        /// Sender (Station A) JSONL telemetry log or `ohf-report-*.zip` diagnostics bundle.
        #[arg(long)]
        log_a: PathBuf,
        /// Optional Receiver (Station B) JSONL telemetry log or `ohf-report-*.zip` bundle.
        #[arg(long)]
        log_b: Option<PathBuf>,
        /// Optional QSO metadata TOML (grids, band, ERP, noise env).
        #[arg(long)]
        meta: Option<PathBuf>,
        /// Optional NOAA SWPC / space weather JSON snapshot.
        #[arg(long)]
        swpc: Option<PathBuf>,
        /// Enable optional external `voacapl` monthly-median cross-check (if installed on PATH).
        #[arg(long, default_value_t = false)]
        voacap: bool,
        /// Optional display name for the QSO.
        #[arg(long, default_value = "on_air_qso")]
        name: String,
        /// Disable auto-splitting multi-QSO daemon logs into individual sessions.
        #[arg(long, default_value_t = false)]
        no_split: bool,
        /// Exclude silent dead-air pauses longer than this many seconds as operator idle time (0 = include all idle time).
        #[arg(long, default_value_t = DEFAULT_MAX_IDLE_GAP_SEC)]
        max_idle_gap: f64,
        /// Optional JSON output path.
        #[arg(long)]
        json_out: Option<PathBuf>,
        /// Optional HTML output path.
        #[arg(long)]
        html_out: Option<PathBuf>,
    },
    /// Fit a Digital Twin channel from on-air JSONL logs or `ohf-report-*.zip` bundles and replay.
    Twin {
        /// Station A JSONL log or `ohf-report-*.zip` bundle.
        #[arg(long)]
        log_a: PathBuf,
        /// Optional Station B JSONL log or `ohf-report-*.zip` bundle.
        #[arg(long)]
        log_b: Option<PathBuf>,
        #[arg(long)]
        meta: Option<PathBuf>,
        #[arg(long, default_value = "on_air_qso")]
        name: String,
        #[arg(long, default_value_t = 2800)]
        seed: u64,
        #[arg(long)]
        json_out: Option<PathBuf>,
    },
    /// Passive ZC-UW channel sounder: extract replayable empirical CIR + noise trace from a WAV.
    Sound {
        #[arg(long)]
        wav: PathBuf,
        /// Mode: "wide" (2400 Bd) or "narrow" (400 Bd).
        #[arg(long, default_value = "wide")]
        mode: String,
        #[arg(long, default_value_t = default_usb_carrier_hz())]
        carrier_hz: f64,
        #[arg(long, default_value_t = 250.0)]
        max_cfo_hz: f64,
        /// Output JSON path for the replayable EmpiricalChannelTrace.
        #[arg(long)]
        out: PathBuf,
    },
}

fn load_meta(path: &PathBuf) -> Result<QsoMetadata, String> {
    let txt = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    toml::from_str(&txt).map_err(|e| format!("parse {}: {e}", path.display()))
}

fn main() {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Sim {
            suite,
            scenario,
            empirical,
            verbose,
            acm_mode,
            json_out,
            md_out,
            html_out,
        } => {
            let (mode_a, mode_b) = match acm_mode.trim().to_ascii_lowercase().as_str() {
                "classic" => (ohf_l2::AcmMode::Classic, ohf_l2::AcmMode::Classic),
                "shadow" => (ohf_l2::AcmMode::Shadow, ohf_l2::AcmMode::Shadow),
                "ml" => (ohf_l2::AcmMode::Ml, ohf_l2::AcmMode::Ml),
                "ml-vs-classic" => (ohf_l2::AcmMode::Ml, ohf_l2::AcmMode::Classic),
                "classic-vs-ml" => (ohf_l2::AcmMode::Classic, ohf_l2::AcmMode::Ml),
                other => {
                    eprintln!("Unknown --acm-mode: {other} (expected classic|shadow|ml|ml-vs-classic|classic-vs-ml)");
                    std::process::exit(2);
                }
            };
            let mut scenarios = if let Some(name) = scenario {
                match scenario_by_name(&name) {
                    Some(s) => vec![s],
                    None => {
                        eprintln!("Unknown scenario: {name}");
                        std::process::exit(2);
                    }
                }
            } else if suite.eq_ignore_ascii_case("fast") {
                fast_smoke_scenarios()
            } else if suite.eq_ignore_ascii_case("stress") {
                stress_scenarios()
            } else if suite.eq_ignore_ascii_case("extended") {
                extended_scenarios()
            } else {
                canonical_scenarios()
            };

            if let Some(emp_path) = empirical {
                let txt = fs::read_to_string(&emp_path).unwrap_or_else(|e| {
                    eprintln!("Failed to read {}: {e}", emp_path.display());
                    std::process::exit(2);
                });
                let trace: EmpiricalChannelTrace =
                    serde_json::from_str(&txt).unwrap_or_else(|e| {
                        eprintln!("Invalid empirical trace JSON: {e}");
                        std::process::exit(2);
                    });
                for sc in &mut scenarios {
                    sc.empirical_a_to_b = Some(trace.clone());
                    sc.empirical_b_to_a = Some(trace.clone());
                }
            }

            for sc in &mut scenarios {
                sc.acm_mode_a = mode_a;
                sc.acm_mode_b = mode_b;
            }
            let mut cards = Vec::with_capacity(scenarios.len());
            for sc in &scenarios {
                let res = run_qso_scenario(sc);
                if verbose {
                    println!("=== Burst Trace: {} ===", sc.name);
                    for r in &res.rx_bursts_b {
                        println!(
                            "  t={:6.2}s {:<10} gear={} rv={} harq={} estSNR={:+5.1}dB EVM={:+5.1}dB tau={:.2}ms coh={:.3} fd={:.2}Hz",
                            r.t_sec, r.ftype, r.gear.as_str(), r.rv, r.harq_rvs,
                            r.est_snr_db, r.evm_db, r.delay_spread_ms, r.doppler_coherence, r.est_doppler_hz
                        );
                    }
                }
                cards.push(res.scorecard);
            }

            println!("{}", format_terminal_table(&cards));

            if let Some(p) = json_out {
                let txt = serde_json::to_string_pretty(&cards).unwrap();
                fs::write(&p, txt).expect("write json_out");
            }
            if let Some(p) = md_out {
                let md = format_markdown_report("open-hf-2800 Gap-to-Capacity Scorecard", &cards);
                fs::write(&p, md).expect("write md_out");
            }
            if let Some(p) = html_out {
                let html = render_html_report("open-hf-2800 Gap-to-Capacity Scorecard", &cards);
                fs::write(&p, html).expect("write html_out");
            }
        }
        Cmd::Score {
            log_a,
            log_b,
            meta,
            swpc,
            voacap,
            name,
            no_split,
            max_idle_gap,
            json_out,
            html_out,
        } => {
            let (la, ha) = load_session_input(&log_a).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(2);
            });
            if let Some(h) = &ha {
                eprintln!("Loaded {} from {}", h.source_entry, log_a.display());
            }
            let (lb, hb) = match log_b.as_ref() {
                Some(p) => {
                    let (l, h) = load_session_input(p).unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(2);
                    });
                    if let Some(hh) = &h {
                        eprintln!("Loaded {} from {}", hh.source_entry, p.display());
                    }
                    (Some(l), h)
                }
                None => (None, None),
            };
            let m = match meta.as_ref() {
                Some(p) => Some(load_meta(p).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(2);
                })),
                None => synthesize_metadata_from_hints(&la, ha.as_ref(), lb.as_ref(), hb.as_ref()),
            };
            let sw = swpc.as_ref().map(|p| {
                load_space_weather_json(p).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(2);
                })
            });

            if !max_idle_gap.is_finite() || max_idle_gap < 0.0 {
                eprintln!("Invalid --max-idle-gap: {max_idle_gap} (must be a finite number >= 0; use 0 to disable)");
                std::process::exit(2);
            }
            let opts = GradeOptions {
                max_idle_gap_sec: max_idle_gap,
                split_sessions: !no_split,
            };
            let reports = grade_on_air_sessions(
                &name,
                &la,
                lb.as_ref(),
                m.as_ref(),
                sw.as_ref(),
                voacap,
                opts,
            )
            .unwrap_or_else(|e| {
                eprintln!("Cannot grade QSO: {e}");
                std::process::exit(2);
            });
            let cards: Vec<_> = reports.iter().map(|r| r.scorecard.clone()).collect();
            println!("{}", format_terminal_table(&cards));
            for rep in &reports {
                let sc = &rep.scorecard;
                let idle_note = if rep.idle_pause_sec > 0.0 {
                    format!(", excluded {:.1}s silent idle", rep.idle_pause_sec)
                } else {
                    String::new()
                };
                let sack_note = if sc.data_direction.contains("(SACK)") {
                    " [SACK-est: flat-channel bound]"
                } else {
                    ""
                };
                println!(
                    "  [{}] {} | {} | {} B in {:.1}s active{idle_note}{sack_note}",
                    sc.scenario_name,
                    sc.mode,
                    sc.data_direction,
                    sc.bytes_delivered,
                    sc.transfer_time_sec,
                );
                if let Some(prop) = &rep.propagation {
                    println!(
                        "  Propagation envelope ({}): dist={:.0} km, geomag_lat={:+.1} deg, regime={:?}, predicted SNR 10/50/90 = {:+.1} / {:+.1} / {:+.1} dB (obs delta vs median: {:+.1} dB)",
                        prop.model_name,
                        prop.distance_km,
                        prop.midpoint_geomag_lat_deg,
                        prop.expected_regime,
                        prop.snr_10_db,
                        prop.snr_50_db,
                        prop.snr_90_db,
                        rep.snr_vs_prop_median_db.unwrap_or(0.0),
                    );
                }
                if let Some(v) = &rep.voacap {
                    println!(
                        "  VOACAP cross-check: median SNR {:+.1} dB, REL {:.0}% ({})",
                        v.median_snr_db, v.reliability_pct, v.note
                    );
                }
            }
            if let Some(p) = json_out {
                // Always emit a JSON array (consistent with `ohf-scorecard sim --json-out`).
                let txt = serde_json::to_string_pretty(&reports).unwrap();
                fs::write(&p, txt).expect("write json_out");
            }
            if let Some(p) = html_out {
                let html = render_html_report(
                    &format!("On-Air QSO Scorecard: {name}"),
                    &cards,
                );
                fs::write(&p, html).expect("write html_out");
            }
        }
        Cmd::Twin {
            log_a,
            log_b,
            meta,
            name,
            seed,
            json_out,
        } => {
            let (la, ha) = load_session_input(&log_a).unwrap_or_else(|e| {
                eprintln!("{e}");
                std::process::exit(2);
            });
            let (lb, hb) = match log_b.as_ref() {
                Some(p) => {
                    let (l, h) = load_session_input(p).unwrap_or_else(|e| {
                        eprintln!("{e}");
                        std::process::exit(2);
                    });
                    (Some(l), h)
                }
                None => (None, None),
            };
            let m = match meta.as_ref() {
                Some(p) => Some(load_meta(p).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(2);
                })),
                None => synthesize_metadata_from_hints(&la, ha.as_ref(), lb.as_ref(), hb.as_ref()),
            };
            let cmp = run_digital_twin(&name, &la, lb.as_ref(), m.as_ref(), seed).unwrap_or_else(|e| {
                eprintln!("Cannot fit Digital Twin: {e}");
                std::process::exit(2);
            });
            let cards = [cmp.on_air.clone(), cmp.digital_twin.clone()];
            println!("{}", format_terminal_table(&cards));
            println!("Digital Twin Diagnosis: {}", cmp.diagnosis);
            if let Some(p) = json_out {
                fs::write(&p, serde_json::to_string_pretty(&cmp).unwrap())
                    .expect("write json_out");
            }
        }
        Cmd::Sound {
            wav,
            mode,
            carrier_hz,
            max_cfo_hz,
            out,
        } => {
            let narrow = mode.trim().eq_ignore_ascii_case("narrow");
            let trace = extract_empirical_trace_from_wav(&wav, narrow, carrier_hz, max_cfo_hz)
                .unwrap_or_else(|e| {
                    eprintln!("Channel sounder failed: {e}");
                    std::process::exit(2);
                });
            println!(
                "Extracted {} CIR snapshots ({:.2} s) from {}: median SNR {:+.1} dB, tau={:.2} ms, fd={:.2} Hz, noise_pool={} samples (excess kurtosis={:+.2})",
                trace.snapshots.len(),
                trace.duration_sec,
                trace.source_name,
                trace.median_snr_db,
                trace.median_delay_spread_ms,
                trace.median_doppler_hz,
                trace.noise_pool.len(),
                trace.noise_excess_kurtosis,
            );
            fs::write(&out, serde_json::to_string_pretty(&trace).unwrap())
                .expect("write trace JSON");
        }
    }
}
