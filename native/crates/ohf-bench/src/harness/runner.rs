//! Deterministic virtual-time two-station QSO runner driving two real `OpenHFLinkEngine`
//! instances face-to-face across a `DuplexHfLink` on a shared `SimClock`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ohf_l2::{
    pack_file_bytes_payload, AcmMode, AutoFileReceiver, Clock, EngineCallbacks, EngineConfig,
    LinkState, OpenHFLinkEngine, SimClock, FILE_STREAM_ID,
};
use ohf_phy::{DecodeMode, HarqRxResult};
use ohf_proto::GearId;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::capacity::{
    build_scorecard, evaluate_genie_ceilings, gear_phy_bps, ohf_ppv_ceiling_bps, QsoScorecard,
    ScorecardInputs, REF_NOISE_BW_HZ,
};
use crate::channel::{BurstChannelTruth, DuplexHfLink, EmpiricalChannelTrace, LinkDirection, PathProfile, Rng64};

/// Full specification of one simulated two-station HF QSO benchmark scenario.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoScenario {
    pub name: String,
    pub description: String,
    pub a_to_b: PathProfile,
    pub b_to_a: PathProfile,
    pub narrow_only: bool,
    /// Incompressible application payload size transferred A -> B (bytes).
    pub payload_bytes: usize,
    pub dial_freq_hz: f64,
    pub ack_timeout_sec: f64,
    pub max_harq_attempts: u32,
    pub max_link_timeouts: u32,
    pub cw_id_enabled: bool,
    /// Optional § 97.119 periodic station ID interval override (seconds; defaults to 540 s).
    #[serde(default)]
    pub id_interval_sec: Option<f64>,
    /// Optional reverse-direction urgent chat messages `(offset_sec_after_connect, text)` sent B -> A.
    #[serde(default)]
    pub reverse_chat_msgs: Vec<(f64, String)>,
    pub max_sim_sec: f64,
    pub seed: u64,
    #[serde(default)]
    pub acm_mode_a: AcmMode,
    #[serde(default)]
    pub acm_mode_b: AcmMode,
    #[serde(skip)]
    pub empirical_a_to_b: Option<EmpiricalChannelTrace>,
    #[serde(skip)]
    pub empirical_b_to_a: Option<EmpiricalChannelTrace>,
}

/// Captured decoded burst metadata from `on_burst_telemetry` on one station.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecodedBurstRec {
    pub t_sec: f64,
    pub ftype: String,
    pub gear: GearId,
    pub rv: u8,
    pub harq_rvs: usize,
    pub est_snr_db: f64,
    pub evm_db: f64,
    pub delay_spread_ms: f64,
    pub doppler_coherence: f64,
    pub est_doppler_hz: f64,
}

/// Turn one `on_burst_telemetry` callback into a decoded-burst record.
///
/// The engine also fires this callback for `HDR_ONLY` bursts (header decoded, payload CRC
/// failed), so a header alone is not a decode: only bursts whose payload passed CRC count
/// towards `rx_ok_*`, the RV/gear histograms and the HARQ retry-airtime estimate.
pub(crate) fn decoded_burst_rec(
    rx: &HarqRxResult,
    spot: &serde_json::Value,
    t_sec: f64,
) -> Option<DecodedBurstRec> {
    if !rx.payload_ok {
        return None;
    }
    let hdr = rx.header.as_ref()?;
    let ftype = spot
        .get("ftype")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if ftype == "HDR_ONLY" {
        return None;
    }
    Some(DecodedBurstRec {
        t_sec,
        ftype,
        gear: hdr.gear_id,
        rv: rx.rv,
        harq_rvs: rx.harq_rv_count,
        est_snr_db: rx.est_snr_db,
        evm_db: rx.evm_db,
        delay_spread_ms: rx.delay_spread_ms,
        doppler_coherence: rx.doppler_coherence,
        est_doppler_hz: rx.est_doppler_hz,
    })
}

/// Complete output of a simulated two-station QSO run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QsoRunResult {
    pub scorecard: QsoScorecard,
    pub burst_truths: Vec<BurstChannelTruth>,
    pub rx_bursts_b: Vec<DecodedBurstRec>,
}

/// Run a deterministic virtual-time two-station QSO (CONNECT -> incompressible file transfer -> SHA-256 check).
pub fn run_qso_scenario(scenario: &QsoScenario) -> QsoRunResult {
    let clock = Arc::new(SimClock::new());
    let link = DuplexHfLink::new(
        Arc::clone(&clock),
        "NT7S",
        "W7AW",
        scenario.a_to_b.clone(),
        scenario.b_to_a.clone(),
        scenario.seed,
    );
    link.set_dial_freq_hz(scenario.dial_freq_hz);
    link.set_mode_hint(if scenario.narrow_only {
        DecodeMode::Narrow
    } else {
        DecodeMode::Auto
    });
    if scenario.empirical_a_to_b.is_some() || scenario.empirical_b_to_a.is_some() {
        link.set_empirical_traces(
            scenario.empirical_a_to_b.clone(),
            scenario.empirical_b_to_a.clone(),
        );
    }

    let (rig_a, rig_b) = link.endpoints();

    let mut cfg_a = EngineConfig::new("NT7S");
    cfg_a.narrow_only = scenario.narrow_only;
    cfg_a.ack_timeout_sec = scenario.ack_timeout_sec;
    cfg_a.max_harq_attempts = scenario.max_harq_attempts;
    cfg_a.max_link_timeouts = scenario.max_link_timeouts;
    cfg_a.cw_id_enabled = scenario.cw_id_enabled;
    if let Some(id_iv) = scenario.id_interval_sec {
        cfg_a.id_interval_sec = id_iv;
    }
    cfg_a.deterministic_seed = Some(scenario.seed ^ 0x4141_4141_A1A1_0001);
    cfg_a.acm_mode = scenario.acm_mode_a;

    let mut cfg_b = EngineConfig::new("W7AW");
    cfg_b.narrow_only = scenario.narrow_only;
    cfg_b.ack_timeout_sec = scenario.ack_timeout_sec;
    cfg_b.max_harq_attempts = scenario.max_harq_attempts;
    cfg_b.max_link_timeouts = scenario.max_link_timeouts;
    cfg_b.cw_id_enabled = scenario.cw_id_enabled;
    if let Some(id_iv) = scenario.id_interval_sec {
        cfg_b.id_interval_sec = id_iv;
    }
    cfg_b.deterministic_seed = Some(scenario.seed ^ 0x4242_4242_B2B2_0002);
    cfg_b.acm_mode = scenario.acm_mode_b;

    let eng_a =
        OpenHFLinkEngine::new_with_clock(cfg_a, rig_a.clone(), None, None, Arc::clone(&clock) as _)
            .expect("create station A engine");
    let eng_b =
        OpenHFLinkEngine::new_with_clock(cfg_b, rig_b.clone(), None, None, Arc::clone(&clock) as _)
            .expect("create station B engine");

    // Generate deterministic incompressible payload bytes so zstd/zlib never distorts RF rate
    let mut pay_rng = Rng64::from_seed(scenario.seed ^ 0x5041_594C_4F41_4431);
    let mut raw_file = vec![0u8; scenario.payload_bytes];
    pay_rng.fill_bytes(&mut raw_file);
    let (packed, expected_sha) = pack_file_bytes_payload("bench_payload.bin", &raw_file);
    let _ = Sha256::digest(&raw_file);

    let tmp_dir = std::env::temp_dir().join(format!(
        "ohf_bench_{}_{}",
        std::process::id(),
        scenario.seed
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let auto_rx = Arc::new(Mutex::new(
        AutoFileReceiver::new(&tmp_dir).expect("create AutoFileReceiver"),
    ));

    let file_done = Arc::new(AtomicBool::new(false));
    let sha_ok = Arc::new(AtomicBool::new(false));
    let bytes_rx = Arc::new(AtomicUsize::new(0));
    let b_decoded: Arc<Mutex<Vec<DecodedBurstRec>>> = Arc::new(Mutex::new(Vec::new()));
    let a_decoded: Arc<Mutex<Vec<DecodedBurstRec>>> = Arc::new(Mutex::new(Vec::new()));

    {
        let arx = Arc::clone(&auto_rx);
        let fd = Arc::clone(&file_done);
        let sok = Arc::clone(&sha_ok);
        let brx = Arc::clone(&bytes_rx);
        let exp_sha = expected_sha.clone();
        let b_dec = Arc::clone(&b_decoded);
        let clk_b = Arc::clone(&clock);
        eng_b.set_callbacks(EngineCallbacks {
            on_stream_data: Some(Arc::new(move |sid, off, chunk, fin| {
                if sid != FILE_STREAM_ID {
                    return;
                }
                let (evs, done_opt) =
                    arx.lock()
                        .unwrap()
                        .feed_chunk(off as usize, &chunk, fin, None, Some("NT7S"));
                for ev in evs {
                    if let Some(rx_b) = ev.bytes_rx {
                        brx.store(rx_b as usize, Ordering::SeqCst);
                    }
                    if ev.phase == "error" {
                        fd.store(true, Ordering::SeqCst);
                    }
                }
                if let Some(done) = done_opt {
                    if let Some(sz) = done.size {
                        brx.store(sz as usize, Ordering::SeqCst);
                    }
                    let ok = done.sha_ok.unwrap_or(false)
                        && done.sha256.as_deref() == Some(exp_sha.as_str());
                    sok.store(ok, Ordering::SeqCst);
                    fd.store(true, Ordering::SeqCst);
                }
            })),
            on_burst_telemetry: Some(Arc::new(move |rx: HarqRxResult, spot| {
                if let Some(rec) = decoded_burst_rec(&rx, &spot, clk_b.elapsed_sec()) {
                    b_dec.lock().unwrap().push(rec);
                }
            })),
            ..Default::default()
        });
    }

    {
        let a_dec = Arc::clone(&a_decoded);
        let clk_a = Arc::clone(&clock);
        eng_a.set_callbacks(EngineCallbacks {
            on_burst_telemetry: Some(Arc::new(move |rx: HarqRxResult, spot| {
                if let Some(rec) = decoded_burst_rec(&rx, &spot, clk_a.elapsed_sec()) {
                    a_dec.lock().unwrap().push(rec);
                }
            })),
            ..Default::default()
        });
    }

    // Start CONNECT handshake
    eng_a
        .connect("W7AW", None, None)
        .expect("initiate CONNECT");

    let mut t_connect_sec: Option<f64> = None;
    let mut t_transfer_start: Option<f64> = None;
    let mut t_transfer_end: Option<f64> = None;
    let mut file_enqueued = false;
    let mut rev_chat_sent = vec![false; scenario.reverse_chat_msgs.len()];
    let mut timeout_count = 0usize;
    let mut busy_hold_sec = 0.0f64;

    let max_ticks = 4000usize;
    for _ in 0..max_ticks {
        if clock.elapsed_sec() > scenario.max_sim_sec {
            break;
        }
        let bursts_before = link.burst_truths().len();
        let t_before = clock.elapsed_sec();

        // Drive both engines synchronously on virtual time (no wall-clock sleeping)
        eng_a.run_tick(Duration::ZERO);
        eng_b.run_tick(Duration::ZERO);

        if t_connect_sec.is_none() && eng_a.link_state() == LinkState::Connected {
            let tc = clock.elapsed_sec();
            t_connect_sec = Some(tc);
            if !file_enqueued {
                file_enqueued = true;
                t_transfer_start = Some(tc);
                eng_a.open_stream(FILE_STREAM_ID, "bench", false, false, 0);
                eng_a
                    .send_stream_data(FILE_STREAM_ID, &packed, true, Some(false), Some(false))
                    .expect("enqueue file stream data");
                if !scenario.reverse_chat_msgs.is_empty() {
                    eng_b.open_stream(1, "chat", true, false, 0);
                }
                continue;
            }
        }

        if let Some(tc) = t_connect_sec {
            let dt_conn = clock.elapsed_sec() - tc;
            for (idx, (t_off, msg)) in scenario.reverse_chat_msgs.iter().enumerate() {
                if !rev_chat_sent[idx] && dt_conn >= *t_off {
                    rev_chat_sent[idx] = true;
                    let _ = eng_b.send_stream_data(1, msg.as_bytes(), false, Some(true), Some(false));
                }
            }
        }

        if file_done.load(Ordering::SeqCst) {
            t_transfer_end = Some(clock.elapsed_sec());
            break;
        }

        // Watchdog drop detection
        if t_connect_sec.is_some() && eng_a.link_state() == LinkState::Idle {
            break;
        }
        if t_connect_sec.is_none() && eng_a.link_state() == LinkState::Idle {
            break;
        }

        // If neither station transmitted and no RX bursts remain queued, jump SimClock straight
        // to the earliest internal timer deadline (or end of active external busy window).
        let bursts_after = link.burst_truths().len();
        if bursts_after == bursts_before && !link.has_pending_rx() {
            let now = clock.now();
            let mut next = match (eng_a.next_timer_deadline(), eng_b.next_timer_deadline()) {
                (Some(da), Some(db)) => Some(da.min(db)),
                (Some(da), None) => Some(da),
                (None, Some(db)) => Some(db),
                (None, None) => None,
            };

            // Check if Station A is currently held by an external QRM busy window
            let t_now = clock.elapsed_sec();
            let active_busy_end = scenario
                .a_to_b
                .external_busy_windows
                .iter()
                .find(|&&(lo, hi)| t_now >= lo && t_now < hi)
                .map(|&(_, hi)| hi);
            if let Some(b_end) = active_busy_end {
                let busy_target = now + Duration::from_secs_f64((b_end - t_now).max(0.01));
                next = Some(match next {
                    Some(cur) => cur.min(busy_target),
                    None => busy_target,
                });
            }

            if let Some(target) = next {
                if target > now {
                    let dt = target.saturating_duration_since(now).as_secs_f64();
                    if active_busy_end.is_some() {
                        busy_hold_sec += dt;
                    } else if dt >= scenario.ack_timeout_sec * 0.75 {
                        timeout_count += 1;
                    }
                    clock.advance_to(target + Duration::from_millis(1));
                    continue;
                }
            }
            if (clock.elapsed_sec() - t_before).abs() < 1e-9 {
                clock.advance_secs_f64(0.10);
            }
        }
    }

    let _ = std::fs::remove_dir_all(&tmp_dir);

    let total_qso_time = clock.elapsed_sec();
    let transfer_time_sec = match (t_transfer_start, t_transfer_end) {
        (Some(ts), Some(te)) => (te - ts).max(0.05),
        (Some(ts), None) => (total_qso_time - ts).max(0.05),
        _ => total_qso_time.max(0.05),
    };

    let truths = link.burst_truths();
    let b_dec = b_decoded.lock().unwrap().clone();
    let a_dec = a_decoded.lock().unwrap().clone();

    let t_win_lo = t_transfer_start.unwrap_or(0.0);
    let fwd_truths: Vec<&BurstChannelTruth> = truths
        .iter()
        .filter(|b| b.direction == LinkDirection::AToB && b.t_start_sec >= t_win_lo - 1e-3)
        .collect();
    let eval_truths: Vec<&BurstChannelTruth> = if fwd_truths.is_empty() {
        truths
            .iter()
            .filter(|b| b.direction == LinkDirection::AToB)
            .collect()
    } else {
        fwd_truths
    };

    let rev_snrs: Vec<f64> = truths
        .iter()
        .filter(|b| b.direction == LinkDirection::BToA && b.t_start_sec >= t_win_lo - 1e-3)
        .map(|b| b.post_blanker_snr_db)
        .collect();
    let mean_rev_snr_db = if !rev_snrs.is_empty() {
        rev_snrs.iter().sum::<f64>() / (rev_snrs.len() as f64)
    } else {
        scenario.b_to_a.snr_pep_db - 6.5
    };
    let rev_control_gear = if scenario.narrow_only {
        if mean_rev_snr_db + 7.8 < 6.5 {
            GearId::G0
        } else {
            GearId::N1
        }
    } else if mean_rev_snr_db >= 8.0 {
        GearId::G2
    } else {
        GearId::G1
    };

    // Air-time-weighted 4-rung ceiling integration over the actual bursts experienced
    let mut w_sum = 0.0f64;
    let mut sh_rx_sum = 0.0f64;
    let mut sh_pep_sum = 0.0f64;
    let mut ppv_sum = 0.0f64;
    let mut g_phy_sum = 0.0f64;
    let mut g_l2_sum = 0.0f64;
    let mut rx_snr_sum = 0.0f64;
    let mut pep_snr_sum = 0.0f64;
    let mut tau_sum = 0.0f64;
    let mut dop_sum = 0.0f64;
    let mut optimal_gears: Vec<(f64, GearId)> = Vec::new();

    for bt in &eval_truths {
        let w = bt.duration_sec.max(0.05);
        w_sum += w;
        sh_rx_sum += w * bt.shannon_rx_bps;
        sh_pep_sum += w * bt.shannon_pep_bps;

        let bw_shift_db = 10.0 * (REF_NOISE_BW_HZ / scenario.a_to_b.occ_bw_hz.max(1.0)).log10();
        let ppv = ohf_ppv_ceiling_bps(
            scenario.narrow_only,
            bt.rx_snr_true_db + bw_shift_db,
            &bt.h_power_bins,
        );
        ppv_sum += w * ppv;

        let pa_evm_opt = if bt.pa_evm_db > -80.0 {
            Some(bt.pa_evm_db)
        } else {
            None
        };
        // In narrow-only mode, ACM thresholds are on the 400-Bd est_snr scale (+7.8 dB above 2500-Hz SNR)
        let snr_for_genie = if scenario.narrow_only {
            bt.post_blanker_snr_db + 7.8
        } else {
            bt.post_blanker_snr_db
        };
        let ge = evaluate_genie_ceilings(
            snr_for_genie,
            pa_evm_opt,
            bt.true_delay_spread_ms,
            bt.true_doppler_hz,
            scenario.narrow_only,
            scenario.a_to_b.ptt_turnaround_sec,
            scenario.a_to_b.prop_delay_sec,
            rev_control_gear,
        );
        g_phy_sum += w * ge.genie_phy_bps;
        g_l2_sum += w * ge.genie_l2_bps;
        rx_snr_sum += w * bt.rx_snr_true_db;
        pep_snr_sum += w * bt.pep_snr_true_db;
        tau_sum += w * bt.true_delay_spread_ms;
        dop_sum += w * bt.true_doppler_hz;
        optimal_gears.push((bt.t_start_sec, ge.optimal_gear));
    }

    let inv_w = if w_sum > 1e-6 { 1.0 / w_sum } else { 0.0 };
    let (shannon_rx_bps, shannon_pep_bps, ppv_finite_block_bps, genie_phy_bps, genie_l2_bps) =
        if w_sum > 1e-6 {
            (
                sh_rx_sum * inv_w,
                sh_pep_sum * inv_w,
                ppv_sum * inv_w,
                g_phy_sum * inv_w,
                g_l2_sum * inv_w,
            )
        } else {
            (0.0, 0.0, 0.0, 0.0, 0.0)
        };

    // Build gear & RV histograms and estimate ACM under-gearing + HARQ retry overhead
    let mut harq_rv_hist: BTreeMap<u8, usize> = BTreeMap::new();
    let mut gear_hist: BTreeMap<String, usize> = BTreeMap::new();
    let mut evm_vals: Vec<f64> = Vec::new();
    let mut undergear_count = 0usize;
    let mut data_dec_count = 0usize;

    for rec in &b_dec {
        if rec.t_sec < t_win_lo - 1e-3 {
            continue;
        }
        *harq_rv_hist.entry(rec.rv).or_insert(0) += 1;
        *gear_hist.entry(rec.gear.as_str().to_owned()).or_insert(0) += 1;
        if rec.evm_db.is_finite() && rec.evm_db < 0.0 {
            evm_vals.push(rec.evm_db);
        }
        if matches!(rec.ftype.as_str(), "DATA" | "DATA_BURST") {
            data_dec_count += 1;
            if let Some((_, opt_g)) = optimal_gears
                .iter()
                .min_by(|a, b| (a.0 - rec.t_sec).abs().total_cmp(&(b.0 - rec.t_sec).abs()))
            {
                if gear_phy_bps(rec.gear) < gear_phy_bps(*opt_g) * 0.95 {
                    undergear_count += 1;
                }
            }
        }
        let _ = (rec.harq_rvs, rec.est_snr_db);
    }

    let mean_evm_db = if evm_vals.is_empty() {
        None
    } else {
        Some(evm_vals.iter().sum::<f64>() / (evm_vals.len() as f64))
    };

    let tx_bursts_fwd = eval_truths.len();
    let rx_ok_fwd = b_dec.iter().filter(|r| r.t_sec >= t_win_lo - 1e-3).count();
    let tx_bursts_rev = truths
        .iter()
        .filter(|b| b.direction == LinkDirection::BToA && b.t_start_sec >= t_win_lo - 1e-3)
        .count();
    let rx_ok_rev = a_dec.iter().filter(|r| r.t_sec >= t_win_lo - 1e-3).count();

    let rv_repair_count: usize = harq_rv_hist
        .iter()
        .filter(|(&rv, _)| rv > 0)
        .map(|(_, &c)| c)
        .sum();
    let failed_fwd = tx_bursts_fwd.saturating_sub(rx_ok_fwd);
    let avg_fwd_dur = if tx_bursts_fwd > 0 {
        w_sum / (tx_bursts_fwd as f64)
    } else {
        0.0
    };
    let harq_retry_air_sec = (failed_fwd as f64) * avg_fwd_dur + (rv_repair_count as f64) * avg_fwd_dur * 0.6;
    let acm_undergear_frac = if data_dec_count > 0 {
        (undergear_count as f64) / (data_dec_count as f64)
    } else {
        0.0
    };

    let completed = file_done.load(Ordering::SeqCst) && sha_ok.load(Ordering::SeqCst);
    let delivered = if completed {
        scenario.payload_bytes
    } else {
        bytes_rx.load(Ordering::SeqCst).min(scenario.payload_bytes)
    };

    let scorecard = build_scorecard(ScorecardInputs {
        scenario_name: scenario.name.clone(),
        narrow_only: scenario.narrow_only,
        data_direction: "NT7S -> W7AW".to_owned(),
        shannon_rx_bps,
        shannon_pep_bps,
        ppv_finite_block_bps,
        genie_phy_bps,
        genie_l2_bps,
        mean_rx_snr_db: if w_sum > 1e-6 {
            rx_snr_sum * inv_w
        } else {
            scenario.a_to_b.snr_pep_db
        },
        mean_pep_snr_db: if w_sum > 1e-6 {
            pep_snr_sum * inv_w
        } else {
            scenario.a_to_b.snr_pep_db
        },
        mean_evm_db,
        mean_delay_spread_ms: if w_sum > 1e-6 { tau_sum * inv_w } else { 0.0 },
        mean_doppler_hz: if w_sum > 1e-6 { dop_sum * inv_w } else { 0.0 },
        connected: t_connect_sec.is_some(),
        completed,
        sha256_ok: sha_ok.load(Ordering::SeqCst),
        bytes_target: scenario.payload_bytes,
        bytes_delivered: delivered,
        connect_time_sec: t_connect_sec,
        transfer_time_sec,
        total_qso_time_sec: total_qso_time,
        tx_bursts_fwd,
        rx_ok_fwd,
        tx_bursts_rev,
        rx_ok_rev,
        harq_rv_hist,
        gear_hist,
        timeout_count,
        ack_timeout_sec: scenario.ack_timeout_sec,
        busy_hold_sec,
        cw_id_sec: rig_a.cw_air_sec() + rig_b.cw_air_sec(),
        harq_retry_air_sec,
        acm_undergear_frac,
    });

    QsoRunResult {
        scorecard,
        burst_truths: truths,
        rx_bursts_b: b_dec,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_phy::HarqPhyModem;
    use serde_json::json;

    fn decoded_g2_burst() -> HarqRxResult {
        let mut m = HarqPhyModem::default();
        let tx = m
            .encode_harq_burst_default(&[0x5Au8; 200], GearId::G2, "NT7S", 7, 0)
            .unwrap();
        let mut bb = vec![num_complex::Complex64::new(0.0, 0.0); 2400];
        bb.extend_from_slice(&tx.baseband_iq);
        bb.extend(std::iter::repeat_n(num_complex::Complex64::new(0.0, 0.0), 2400));
        let rx = m.decode_harq_baseband(&bb, DecodeMode::Wide, 250.0, None, 3, 1500.0);
        assert!(rx.header_ok && rx.payload_ok, "clean G2 burst must decode");
        rx
    }

    #[test]
    fn hdr_only_bursts_are_not_counted_as_decodes() {
        let ok = decoded_g2_burst();
        let rec = decoded_burst_rec(&ok, &json!({"ftype": "DATA_BURST"}), 1.0).unwrap();
        assert_eq!(rec.gear, GearId::G2);
        assert_eq!(rec.ftype, "DATA_BURST");

        // Header decoded, payload CRC failed: the engine reports this as HDR_ONLY.
        let mut hdr_only = ok.clone();
        hdr_only.payload_ok = false;
        assert!(decoded_burst_rec(&hdr_only, &json!({"ftype": "HDR_ONLY"}), 1.0).is_none());
        assert!(decoded_burst_rec(&hdr_only, &json!({}), 1.0).is_none());

        let mut no_hdr = ok;
        no_hdr.header = None;
        assert!(decoded_burst_rec(&no_hdr, &json!({"ftype": "DATA_BURST"}), 1.0).is_none());
    }
}
