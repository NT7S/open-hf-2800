//! Digital Twin Replayer: fits a continuous `QsoScenario` directly from a recorded on-air QSO
//! log pair and replays the same transfer size in `ohf-bench::harness` to detect unmodeled
//! real-world impairments (AGC pumping, SSB filter roll-off, soundcard drops, QRM).

use serde::{Deserialize, Serialize};

use crate::capacity::QsoScorecard;
use crate::channel::{ChannelConfig, PaPreset, PathProfile, QrnPreset, QsbProfile};
use crate::harness::{run_qso_scenario, QsoScenario};
use crate::scorecard::bundle::{
    grade_on_air_qso_with_options, GradeOptions, ParsedSessionLog, QsoMetadata,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DigitalTwinComparison {
    pub on_air: QsoScorecard,
    pub digital_twin: QsoScorecard,
    /// `on_air.actual_goodput_bps / digital_twin.actual_goodput_bps`.
    pub on_air_to_twin_ratio: f64,
    pub diagnosis: String,
}

/// Fit a Digital Twin channel from observed on-air telemetry and replay it in the virtual-time harness.
pub fn run_digital_twin(
    name: &str,
    log_a: &ParsedSessionLog,
    log_b: Option<&ParsedSessionLog>,
    meta: Option<&QsoMetadata>,
    seed: u64,
) -> Result<DigitalTwinComparison, String> {
    // Keep `max_idle_gap_sec = 0.0` so `on_air.transfer_time_sec` stays aligned with the
    // un-excised empirical `snr_pts` QSB timeline below.
    let on_air_rep = grade_on_air_qso_with_options(
        name,
        log_a,
        log_b,
        meta,
        None,
        false,
        GradeOptions {
            max_idle_gap_sec: 0.0,
            split_sessions: false,
        },
    )?;
    let on_air = on_air_rep.scorecard;
    let rx_log = log_b.unwrap_or(log_a);

    // Extract empirical SNR(t) trace relative to median observed SNR
    let mut snr_pts: Vec<(f64, f64)> = rx_log
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok)
        .map(|r| (r.ts_sec, r.snr_db - on_air.mean_rx_snr_db))
        .collect();
    if let Some(first_t) = snr_pts.first().map(|p| p.0) {
        for p in &mut snr_pts {
            p.0 = (p.0 - first_t).max(0.0);
        }
    }
    let qsb = if snr_pts.len() >= 2 {
        QsbProfile::EmpiricalTrace(snr_pts)
    } else {
        QsbProfile::Static
    };

    // Fit channel from observed telemetry: distinguish static groundwave / SSB-filtered paths
    // (where transceiver IF group delay creates ~0.2-0.5 ms tau and finite-UW coherence ~0.997
    // creates ~0.45 Hz apparent Doppler, while SNR and passband center stay rock-steady) from
    // genuinely time-varying Rayleigh skywave fading.
    let tau = on_air.mean_delay_spread_ms;
    let dop = on_air.mean_doppler_hz;
    let mut snr_vals: Vec<f64> = rx_log
        .rx_events
        .iter()
        .filter(|r| r.hdr_ok)
        .map(|r| r.snr_db)
        .collect();
    snr_vals.sort_by(|a, b| a.total_cmp(b));
    let snr_iqr_db = if snr_vals.len() >= 4 {
        let q25 = snr_vals[snr_vals.len() / 4];
        let q75 = snr_vals[(3 * snr_vals.len()) / 4];
        q75 - q25
    } else {
        99.0
    };
    let (has_h_profile, center_h_std_db) = {
        let mut center_vals: Vec<f64> = Vec::new();
        for r in rx_log.rx_events.iter().filter(|r| r.hdr_ok && r.h_profile_db.len() >= 12) {
            let mid = &r.h_profile_db[4..12];
            let mean = mid.iter().map(|&v| v as f64).sum::<f64>() / (mid.len() as f64);
            let var = mid
                .iter()
                .map(|&v| {
                    let d = (v as f64) - mean;
                    d * d
                })
                .sum::<f64>()
                / (mid.len() as f64);
            center_vals.push(var.sqrt());
        }
        if center_vals.is_empty() {
            (false, 99.0)
        } else {
            (true, center_vals.iter().sum::<f64>() / (center_vals.len() as f64))
        }
    };
    let static_ssb_groundwave = has_h_profile
        && snr_vals.len() >= 4
        && snr_iqr_db <= 2.5
        && dop <= 0.65
        && tau <= 0.55
        && center_h_std_db <= 1.2;
    let fading = !static_ssb_groundwave && (tau > 0.1 || dop > 0.05);
    let ch_cfg = if fading {
        ChannelConfig {
            name: format!("Twin Fitted ({tau:.2} ms, {dop:.2} Hz)"),
            delays_ms: vec![0.0, (2.0 * tau).clamp(0.25, 4.5)],
            doppler_spread_hz: dop.clamp(0.05, 6.0),
            path_powers: vec![0.5, 0.5],
            fading: true,
            num_sinusoids: 64,
        }
    } else {
        ChannelConfig {
            name: "Twin Fitted (Flat / Groundwave AWGN)".to_owned(),
            delays_ms: vec![0.0],
            doppler_spread_hz: 0.0,
            path_powers: vec![1.0],
            fading: false,
            num_sinusoids: 64,
        }
    };

    let pa_preset = if on_air.loss_budget.tx_evm_hardware_capped {
        PaPreset::OverdrivenAlc
    } else {
        PaPreset::Tier1ClassAb
    };

    let narrow_only = on_air.mode == "OHF500";
    // Convert observed RX average SNR back to PEP-referenced SNR (+7.0 dB Class AB OBO)
    let pep_snr_db = if narrow_only {
        (on_air.mean_rx_snr_db - 7.8) + 6.0
    } else {
        on_air.mean_rx_snr_db + 7.0
    };

    let mut fwd = PathProfile {
        snr_pep_db: pep_snr_db,
        pa: pa_preset,
        channel: ch_cfg.clone(),
        qrn: QrnPreset::Clean.config(),
        qsb: qsb.clone(),
        cfo_hz: 0.0,
        sro_ppm: 0.0,
        hum: None,
        if_filter: None,
        cw_qrm: None,
        ptt_turnaround_sec: meta.and_then(|m| m.ptt_turnaround_sec).unwrap_or(0.30),
        prop_delay_sec: 0.015,
        external_busy_windows: Vec::new(),
        occ_bw_hz: if narrow_only { 400.0 } else { 2400.0 },
    };
    let max_blanked = rx_log
        .rx_events
        .iter()
        .map(|r| r.blanked_frac)
        .fold(0.0_f64, f64::max);
    if max_blanked >= 0.005 {
        fwd.qrn = QrnPreset::Summer40m.config();
    }
    let rev = fwd.clone();

    let scenario = QsoScenario {
        name: format!("{name}_twin"),
        description: format!("Digital Twin replay of on-air QSO '{name}'"),
        a_to_b: fwd,
        b_to_a: rev,
        narrow_only,
        payload_bytes: on_air.bytes_delivered.clamp(1_000, 20_000),
        dial_freq_hz: meta.map_or(14_105_000.0, |m| m.freq_mhz * 1e6),
        ack_timeout_sec: if narrow_only { 8.0 } else { 5.0 },
        max_harq_attempts: 5,
        max_link_timeouts: 4,
        cw_id_enabled: false,
        id_interval_sec: None,
        reverse_chat_msgs: Vec::new(),
        max_sim_sec: (on_air.transfer_time_sec * 3.0).clamp(90.0, 300.0),
        seed,
        acm_mode_a: ohf_l2::AcmMode::Classic,
        acm_mode_b: ohf_l2::AcmMode::Classic,
        empirical_a_to_b: None,
        empirical_b_to_a: None,
    };

    let twin = run_qso_scenario(&scenario).scorecard;
    let ratio = if twin.actual_goodput_bps > 1e-3 {
        on_air.actual_goodput_bps / twin.actual_goodput_bps
    } else {
        0.0
    };

    let diagnosis = if (0.80..=1.25).contains(&ratio) {
        format!(
            "Excellent agreement ({:.0}% of Digital Twin): on-air behavior matches simulated HF physics.",
            ratio * 100.0
        )
    } else if ratio < 0.80 {
        format!(
            "On-air trailed Digital Twin ({:.0}%): investigate rig AGC pumping, SSB passband group delay, soundcard drops, or unlogged QRM/busy holds.",
            ratio * 100.0
        )
    } else {
        format!(
            "On-air exceeded Digital Twin ({:.0}%): likely payload compression gain or milder fading between UW bursts.",
            ratio * 100.0
        )
    };

    Ok(DigitalTwinComparison {
        on_air,
        digital_twin: twin,
        on_air_to_twin_ratio: ratio,
        diagnosis,
    })
}
