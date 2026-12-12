//! Rung 4: Structured 4-rung `QsoScorecard` and automated Gap-to-Capacity loss attribution.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::capacity::shannon::{effective_eb_n0_db, REF_NOISE_BW_HZ};

/// Itemized loss budget bridging Rung 1 (Shannon) -> Rung 2 (Genie-PHY) -> Rung 3 (Genie-L2) -> Rung 4 (Actual).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LossBudget {
    /// Gap 1: `C_shannon_rx - C_genie_phy` (bps) — discrete APSK, N=576 LDPC, UW pilot, EQ residual.
    pub phy_coding_and_uw_gap_bps: f64,
    /// Gap 2: `C_genie_phy - C_genie_l2` (bps) — preamble, header, half-duplex SACK & PTT turnaround.
    pub half_duplex_framing_gap_bps: f64,
    /// Gap 3A: estimated bps lost to transmitting at a lower gear than the instantaneous oracle gear.
    pub acm_suboptimal_gear_loss_bps: f64,
    /// Gap 3B: estimated bps lost to IR-HARQ RV1..RV3 repair bursts and failed RV0 attempts.
    pub harq_repair_and_retry_loss_bps: f64,
    /// Gap 3C: estimated bps lost to ACK timeout dead air and lost SACKs.
    pub timeout_and_lost_sack_loss_bps: f64,
    /// Gap 3D: estimated bps lost to LBT busy holds and § 97.119 CW/L2 station IDs.
    pub lbt_busy_and_id_loss_bps: f64,
    /// Unexplained residual between `C_genie_l2` and `actual_goodput + attributed L2 losses`.
    pub residual_l2_gap_bps: f64,
    /// True when measured `-evm_db` was >= 3 dB worse than channel SNR (indicates TX ALC/clipping cap).
    pub tx_evm_hardware_capped: bool,
    /// Human-readable primary bottleneck diagnosis.
    pub primary_bottleneck: String,
}

/// Complete 4-rung Gap-to-Capacity & reliability scorecard for a simulated or on-air QSO.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoScorecard {
    pub scenario_name: String,
    pub mode: String,
    pub data_direction: String,
    // --- Rung 1..4 Rates (bps) ---
    pub shannon_rx_bps: f64,
    pub shannon_pep_bps: f64,
    pub ppv_finite_block_bps: f64,
    pub genie_phy_bps: f64,
    pub genie_l2_bps: f64,
    pub actual_goodput_bps: f64,
    // --- Normalized Efficiencies ---
    /// `actual_goodput_bps / shannon_rx_bps` (0.0..1.0+)
    pub eta_shannon_rx: f64,
    /// `actual_goodput_bps / shannon_pep_bps` (0.0..1.0+)
    pub eta_shannon_pep: f64,
    /// `actual_goodput_bps / genie_l2_bps` (pure L2/ACM/HARQ control-loop efficiency)
    pub eta_genie_l2: f64,
    /// Effective L2 `Eb/N0` (dB) referenced to 2500 Hz noise BW (Shannon limit = -1.59 dB).
    pub eb_n0_rx_db: Option<f64>,
    // --- Channel Summary ---
    pub mean_rx_snr_db: f64,
    pub mean_pep_snr_db: f64,
    pub mean_evm_db: Option<f64>,
    pub mean_delay_spread_ms: f64,
    pub mean_doppler_hz: f64,
    // --- Reliability & Session Metrics ---
    pub connected: bool,
    pub completed: bool,
    pub sha256_ok: bool,
    pub bytes_target: usize,
    pub bytes_delivered: usize,
    pub connect_time_sec: Option<f64>,
    pub transfer_time_sec: f64,
    pub total_qso_time_sec: f64,
    pub tx_bursts_fwd: usize,
    pub rx_ok_fwd: usize,
    pub tx_bursts_rev: usize,
    pub rx_ok_rev: usize,
    pub harq_rv_hist: BTreeMap<u8, usize>,
    pub gear_hist: BTreeMap<String, usize>,
    pub timeout_count: usize,
    pub busy_hold_sec: f64,
    pub cw_id_sec: f64,
    pub loss_budget: LossBudget,
}

/// Inputs required to build a consistent `QsoScorecard` from either simulation or on-air logs.
#[derive(Debug, Clone)]
pub struct ScorecardInputs {
    pub scenario_name: String,
    pub narrow_only: bool,
    pub data_direction: String,
    pub shannon_rx_bps: f64,
    pub shannon_pep_bps: f64,
    pub ppv_finite_block_bps: f64,
    pub genie_phy_bps: f64,
    pub genie_l2_bps: f64,
    pub mean_rx_snr_db: f64,
    pub mean_pep_snr_db: f64,
    pub mean_evm_db: Option<f64>,
    pub mean_delay_spread_ms: f64,
    pub mean_doppler_hz: f64,
    pub connected: bool,
    pub completed: bool,
    pub sha256_ok: bool,
    pub bytes_target: usize,
    pub bytes_delivered: usize,
    pub connect_time_sec: Option<f64>,
    pub transfer_time_sec: f64,
    pub total_qso_time_sec: f64,
    pub tx_bursts_fwd: usize,
    pub rx_ok_fwd: usize,
    pub tx_bursts_rev: usize,
    pub rx_ok_rev: usize,
    pub harq_rv_hist: BTreeMap<u8, usize>,
    pub gear_hist: BTreeMap<String, usize>,
    pub timeout_count: usize,
    pub ack_timeout_sec: f64,
    pub busy_hold_sec: f64,
    pub cw_id_sec: f64,
    /// Air time spent on failed RV0 bursts + RV1..RV3 repairs (seconds).
    pub harq_retry_air_sec: f64,
    /// Fraction `[0..1]` of forward data air time spent below the instantaneous oracle gear.
    pub acm_undergear_frac: f64,
}

pub fn build_scorecard(inp: ScorecardInputs) -> QsoScorecard {
    let actual_goodput_bps = if inp.transfer_time_sec > 1e-3 && inp.bytes_delivered > 0 {
        (inp.bytes_delivered as f64 * 8.0) / inp.transfer_time_sec
    } else {
        0.0
    };

    let eta_shannon_rx = if inp.shannon_rx_bps > 1e-3 {
        actual_goodput_bps / inp.shannon_rx_bps
    } else {
        0.0
    };
    let eta_shannon_pep = if inp.shannon_pep_bps > 1e-3 {
        actual_goodput_bps / inp.shannon_pep_bps
    } else {
        0.0
    };
    let eta_genie_l2 = if inp.genie_l2_bps > 1e-3 {
        actual_goodput_bps / inp.genie_l2_bps
    } else {
        0.0
    };

    let eb_n0_rx_db = effective_eb_n0_db(inp.mean_rx_snr_db, REF_NOISE_BW_HZ, actual_goodput_bps);

    // Build itemized loss attribution waterfall
    let phy_gap = (inp.shannon_rx_bps - inp.genie_phy_bps).max(0.0);
    let hd_gap = (inp.genie_phy_bps - inp.genie_l2_bps).max(0.0);
    let total_l2_gap = (inp.genie_l2_bps - actual_goodput_bps).max(0.0);

    let t_tot = inp.transfer_time_sec.max(1e-3);
    let timeout_sec = (inp.timeout_count as f64) * inp.ack_timeout_sec;
    let frac_timeout = (timeout_sec / t_tot).clamp(0.0, 1.0);
    let frac_harq = (inp.harq_retry_air_sec / t_tot).clamp(0.0, 1.0);
    let frac_busy_id = ((inp.busy_hold_sec + inp.cw_id_sec) / t_tot).clamp(0.0, 1.0);
    let frac_acm = inp.acm_undergear_frac.clamp(0.0, 1.0);

    let mut loss_timeout = inp.genie_l2_bps * frac_timeout;
    let mut loss_harq = inp.genie_l2_bps * frac_harq;
    let mut loss_busy_id = inp.genie_l2_bps * frac_busy_id;
    let mut loss_acm = total_l2_gap * frac_acm * 0.65;

    // Normalize L2 component losses if their raw sum exceeds `total_l2_gap`
    let raw_sum = loss_timeout + loss_harq + loss_busy_id + loss_acm;
    if raw_sum > total_l2_gap && raw_sum > 1e-6 {
        let scale = total_l2_gap / raw_sum;
        loss_timeout *= scale;
        loss_harq *= scale;
        loss_busy_id *= scale;
        loss_acm *= scale;
    }
    let residual = (total_l2_gap - (loss_timeout + loss_harq + loss_busy_id + loss_acm)).max(0.0);

    // Only blame TX PA/ALC hardware linearity when the channel is nearly flat/static;
    // on multipath/Doppler channels (even ITU-R Quiet 0.25 ms RMS / 0.1 Hz), post-EQ EVM < SNR
    // is expected equalizer noise enhancement across spectral notches.
    let flat_channel = inp.mean_delay_spread_ms < 0.10 && inp.mean_doppler_hz < 0.08;
    let tx_evm_capped = flat_channel
        && inp
            .mean_evm_db
            .is_some_and(|evm| evm < -1.0 && (-evm) < (inp.mean_rx_snr_db - 3.5));

    let primary_bottleneck = if !inp.connected {
        "failed to establish session (CONNECT/CONN_ACK lost)".to_owned()
    } else if !inp.completed {
        "session incomplete / watchdog timeout under fade or QRM".to_owned()
    } else if tx_evm_capped {
        format!(
            "TX PA/ALC linearity ceiling (mean EVM {:.1} dB vs {:.1} dB SNR on flat channel)",
            inp.mean_evm_db.unwrap_or(0.0),
            inp.mean_rx_snr_db
        )
    } else if eta_genie_l2 >= 0.80 {
        "near-optimal L2 control loop (dominated by fundamental PHY/half-duplex ceiling)".to_owned()
    } else {
        let mut buckets = [
            ("ACM upshift lag / conservative EVM-or-SNR gear cap", loss_acm),
            ("HARQ repair & burst retry overhead", loss_harq),
            ("ACK timeout & lost SACK dead air", loss_timeout),
            ("LBT busy holds & station ID air time", loss_busy_id),
            ("burst sizing / protocol startup overhead", residual),
        ];
        buckets.sort_by(|a, b| b.1.total_cmp(&a.1));
        buckets[0].0.to_owned()
    };

    QsoScorecard {
        scenario_name: inp.scenario_name,
        mode: if inp.narrow_only {
            "OHF500".to_owned()
        } else {
            "OHF2800".to_owned()
        },
        data_direction: inp.data_direction,
        shannon_rx_bps: inp.shannon_rx_bps,
        shannon_pep_bps: inp.shannon_pep_bps,
        ppv_finite_block_bps: inp.ppv_finite_block_bps,
        genie_phy_bps: inp.genie_phy_bps,
        genie_l2_bps: inp.genie_l2_bps,
        actual_goodput_bps,
        eta_shannon_rx,
        eta_shannon_pep,
        eta_genie_l2,
        eb_n0_rx_db,
        mean_rx_snr_db: inp.mean_rx_snr_db,
        mean_pep_snr_db: inp.mean_pep_snr_db,
        mean_evm_db: inp.mean_evm_db,
        mean_delay_spread_ms: inp.mean_delay_spread_ms,
        mean_doppler_hz: inp.mean_doppler_hz,
        connected: inp.connected,
        completed: inp.completed,
        sha256_ok: inp.sha256_ok,
        bytes_target: inp.bytes_target,
        bytes_delivered: inp.bytes_delivered,
        connect_time_sec: inp.connect_time_sec,
        transfer_time_sec: inp.transfer_time_sec,
        total_qso_time_sec: inp.total_qso_time_sec,
        tx_bursts_fwd: inp.tx_bursts_fwd,
        rx_ok_fwd: inp.rx_ok_fwd,
        tx_bursts_rev: inp.tx_bursts_rev,
        rx_ok_rev: inp.rx_ok_rev,
        harq_rv_hist: inp.harq_rv_hist,
        gear_hist: inp.gear_hist,
        timeout_count: inp.timeout_count,
        busy_hold_sec: inp.busy_hold_sec,
        cw_id_sec: inp.cw_id_sec,
        loss_budget: LossBudget {
            phy_coding_and_uw_gap_bps: phy_gap,
            half_duplex_framing_gap_bps: hd_gap,
            acm_suboptimal_gear_loss_bps: loss_acm,
            harq_repair_and_retry_loss_bps: loss_harq,
            timeout_and_lost_sack_loss_bps: loss_timeout,
            lbt_busy_and_id_loss_bps: loss_busy_id,
            residual_l2_gap_bps: residual,
            tx_evm_hardware_capped: tx_evm_capped,
            primary_bottleneck,
        },
    }
}
