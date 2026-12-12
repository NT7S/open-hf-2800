//! Operator coaching detectors, channel-health summarization, and in-app post-QSO
//! Gap-to-Capacity efficiency tracking (`ohf-app` / `ohf-gui` v0.5 coaching layer).
//!
//! All state machines are deterministic, UI-agnostic, and keyed on monotonic daemon counters
//! (`rx_channel_seq`, `peer_report_seq`) so polling cadence never causes false triggers.

use std::time::Instant;

use ohf_proto::capacity::{
    effective_eb_n0_db, ohf_ppv_from_h_profile_db, shannon_from_h_profile_db, REF_NOISE_BW_HZ,
};
use ohf_proto::LinkStatus;
use serde::Serialize;

/// Flat-channel EVM-vs-SNR divergence threshold (dB) that indicates TX ALC/clipping.
pub const TX_DRIVE_HOT_DIVERGENCE_DB: f32 = 3.5;
/// Clear threshold for hysteresis once TX drive is backed off.
pub const TX_DRIVE_CLEAR_DIVERGENCE_DB: f32 = 2.5;
/// Maximum RMS delay spread (ms) considered a flat/non-multipath channel for TX drive alerts.
pub const TX_DRIVE_FLAT_MAX_DELAY_MS: f32 = 0.10;
/// Minimum peer-reported SNR (dB) before diagnosing TX drive compression.
pub const TX_DRIVE_MIN_SNR_DB: f32 = 12.0;
/// Clean TX EVM mark (dB): never warn when TX EVM is already this clean or better.
pub const TX_DRIVE_CLEAN_EVM_DB: f32 = -26.0;

/// Outer-bin passband roll-off threshold (dB) that indicates a narrow rig IF filter (< 2.8 kHz).
pub const NARROW_IF_EDGE_DROP_DB: f32 = 6.0;
/// Symmetric dual-edge roll-off threshold (dB) when both passband edges droop together.
pub const NARROW_IF_BOTH_EDGES_DROP_DB: f32 = 5.0;
/// Clear threshold (dB) once the rig IF filter is widened.
pub const NARROW_IF_CLEAR_DROP_DB: f32 = 4.0;
/// Minimum RX SNR (dB) to trust `h_profile_db` for IF filter roll-off detection.
pub const NARROW_IF_MIN_SNR_DB: f32 = 8.0;
/// Maximum delay spread (ms) so severe multipath notches aren't misread as a narrow IF filter.
pub const NARROW_IF_MAX_DELAY_MS: f32 = 1.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthLevel {
    Neutral,
    Good,
    Warn,
    Alert,
}

/// Active coaching alert for overdriven TX audio / ALC compression.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TxDriveAlert {
    pub peer_snr_db: f32,
    pub peer_evm_db: f32,
    pub divergence_db: f32,
    pub delay_spread_ms: f32,
    pub gear: String,
    pub consecutive_reports: u32,
}

impl TxDriveAlert {
    pub fn pill_label(&self) -> &'static str {
        "TX DRIVE HOT"
    }

    pub fn tooltip(&self) -> String {
        format!(
            "Peer reports TX EVM {:.1} dB at {:+.1} dB SNR on {} (flat path {:.2} ms, +{:.1} dB distortion gap). \
             Back off digital TX Gain or the radio's USB MOD / audio drive until ALC reads 0.",
            self.peer_evm_db,
            self.peer_snr_db,
            self.gear,
            self.delay_spread_ms,
            self.divergence_db
        )
    }
}

/// Measured outer-edge roll-off of a 16-bin passband channel magnitude profile.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PassbandEdgeStats {
    pub center_median_db: f32,
    pub left_edge_db: f32,
    pub right_edge_db: f32,
    pub left_drop_db: f32,
    pub right_drop_db: f32,
    pub max_edge_drop_db: f32,
}

/// Active coaching alert for a narrow/misaligned rig IF filter on wide bursts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct NarrowFilterAlert {
    pub left_drop_db: f32,
    pub right_drop_db: f32,
    pub max_edge_drop_db: f32,
    pub consecutive_bursts: u32,
}

impl NarrowFilterAlert {
    pub fn pill_label(&self) -> &'static str {
        "NARROW IF FILTER"
    }

    pub fn tooltip(&self) -> String {
        format!(
            "Wideband passband edges stayed rolled off across {} bursts (low edge -{:.1} dB, high edge -{:.1} dB vs. center). \
             Check that your rig's SSB/DATA IF filter is >= 2.8 kHz wide (e.g., 3.0 kHz / FIL1) with PBT/shift centered.",
            self.consecutive_bursts,
            self.left_drop_db.max(0.0),
            self.right_drop_db.max(0.0),
        )
    }
}

/// Compact live channel-health readout explaining why ACM holds or climbs gears.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChannelHealthSummary {
    pub has_data: bool,
    pub doppler_hz: f32,
    pub doppler_level: HealthLevel,
    pub delay_spread_ms: f32,
    pub delay_level: HealthLevel,
    pub blanked_pct: f32,
    pub blanked_level: HealthLevel,
    pub acm_reason: String,
    pub acm_level: HealthLevel,
}

/// Lightweight in-app Gap-to-Capacity summary for a connected QSO session.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionEfficiencySummary {
    pub peer: String,
    pub narrow_mode: bool,
    pub duration_sec: f64,
    pub app_bytes_tx: u64,
    pub app_bytes_rx: u64,
    pub total_app_bytes: u64,
    pub goodput_bps: f64,
    pub mean_snr_db: f64,
    pub shannon_bps: f64,
    pub ppv_ceiling_bps: f64,
    pub pct_of_ppv: f64,
    pub eb_n0_db: Option<f64>,
    pub frames_tx: u64,
    pub frames_rx: u64,
    pub harq_repairs: u64,
    pub completed: bool,
}

impl SessionEfficiencySummary {
    /// Human-readable one-line summary for the Chat/QSO log and `ohf-report-*.zip`.
    pub fn one_line_summary(&self) -> String {
        let size_s = if self.total_app_bytes >= 1024 {
            format!("{:.1} KB", self.total_app_bytes as f64 / 1024.0)
        } else {
            format!("{} B", self.total_app_bytes)
        };
        let eb_s = self
            .eb_n0_db
            .map(|e| format!("{e:+.1} dB"))
            .unwrap_or_else(|| "--".into());
        let mode_tag = if self.narrow_mode { "500 Hz" } else { "2.8 kHz" };
        let status_prefix = if self.completed {
            "Session efficiency"
        } else {
            "Live session efficiency"
        };
        format!(
            "{status_prefix} vs {} ({mode_tag}): {size_s} in {:.0}s ({:.0} bps) · {:.0}% of PPV ceiling ({:.0} bps) · L2 Eb/N0 {eb_s} (SNR {:+.1} dB)",
            self.peer,
            self.duration_sec,
            self.goodput_bps,
            self.pct_of_ppv,
            self.ppv_ceiling_bps,
            self.mean_snr_db,
        )
    }
}

/// Snapshot of active coaching alerts & latest passband stats (for `ohf-gui` and `report.json`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CoachingSnapshot {
    pub tx_drive_alert: Option<TxDriveAlert>,
    pub narrow_filter_alert: Option<NarrowFilterAlert>,
    pub latest_h_profile_db: Vec<f32>,
    pub latest_h_profile_wide: bool,
    pub passband_edges: Option<PassbandEdgeStats>,
    pub last_session_efficiency: Option<SessionEfficiencySummary>,
    pub active_session_efficiency: Option<SessionEfficiencySummary>,
}

#[derive(Debug, Clone)]
struct ActiveSessionTrack {
    peer: String,
    session_id: u16,
    narrow_mode: bool,
    started_at: Instant,
    bytes_tx_app_start: u64,
    bytes_rx_app_start: u64,
    frames_tx_start: u64,
    frames_rx_start: u64,
    harq_tx_start: u64,
    harq_rx_start: u64,
    last_bytes_tx_app: u64,
    last_bytes_rx_app: u64,
    last_frames_tx: u64,
    last_frames_rx: u64,
    last_harq_tx: u64,
    last_harq_rx: u64,
    snr_sum_db: f64,
    snr_count: u64,
    h_profile_sum_db: [f64; 16],
    h_profile_count: u64,
}

impl ActiveSessionTrack {
    fn start(st: &LinkStatus, now: Instant) -> Self {
        let mut t = Self {
            peer: st.peer.clone().unwrap_or_else(|| "PEER".into()),
            session_id: st.session_id,
            narrow_mode: st.narrow_only || st.narrow_locked,
            started_at: now,
            bytes_tx_app_start: st.bytes_tx_app,
            bytes_rx_app_start: st.bytes_rx_app,
            frames_tx_start: st.frames_tx,
            frames_rx_start: st.frames_rx,
            harq_tx_start: st.harq_repairs_tx,
            harq_rx_start: st.harq_repairs_rx,
            last_bytes_tx_app: st.bytes_tx_app,
            last_bytes_rx_app: st.bytes_rx_app,
            last_frames_tx: st.frames_tx,
            last_frames_rx: st.frames_rx,
            last_harq_tx: st.harq_repairs_tx,
            last_harq_rx: st.harq_repairs_rx,
            snr_sum_db: 0.0,
            snr_count: 0,
            h_profile_sum_db: [0.0; 16],
            h_profile_count: 0,
        };
        if let Some(snr) = st.rx_snr_db.or(st.peer_rx_snr_db) {
            if snr.is_finite() {
                t.snr_sum_db += snr as f64;
                t.snr_count += 1;
            }
        }
        if st.rx_h_profile_db.len() == 16 && st.rx_h_profile_wide == !t.narrow_mode {
            for (dst, &v) in t.h_profile_sum_db.iter_mut().zip(&st.rx_h_profile_db) {
                if v.is_finite() {
                    *dst += v as f64;
                }
            }
            t.h_profile_count += 1;
        }
        t
    }

    fn update_counters(&mut self, st: &LinkStatus, new_rx_burst: bool, new_peer_report: bool) {
        self.last_bytes_tx_app = st.bytes_tx_app;
        self.last_bytes_rx_app = st.bytes_rx_app;
        self.last_frames_tx = st.frames_tx;
        self.last_frames_rx = st.frames_rx;
        self.last_harq_tx = st.harq_repairs_tx;
        self.last_harq_rx = st.harq_repairs_rx;
        if st.narrow_only || st.narrow_locked {
            self.narrow_mode = true;
        }
        if new_rx_burst {
            if let Some(snr) = st.rx_snr_db {
                if snr.is_finite() {
                    self.snr_sum_db += snr as f64;
                    self.snr_count += 1;
                }
            }
            if st.rx_h_profile_db.len() == 16 && st.rx_h_profile_wide == !self.narrow_mode {
                for (dst, &v) in self.h_profile_sum_db.iter_mut().zip(&st.rx_h_profile_db) {
                    if v.is_finite() {
                        *dst += v as f64;
                    }
                }
                self.h_profile_count += 1;
            }
        }
        if new_peer_report {
            if let Some(snr) = st.peer_rx_snr_db {
                if snr.is_finite() {
                    self.snr_sum_db += snr as f64;
                    self.snr_count += 1;
                }
            }
        }
    }

    fn build_summary(&self, now: Instant, completed: bool) -> Option<SessionEfficiencySummary> {
        let elapsed = now.saturating_duration_since(self.started_at).as_secs_f64();
        let tx_b = self.last_bytes_tx_app.saturating_sub(self.bytes_tx_app_start);
        let rx_b = self.last_bytes_rx_app.saturating_sub(self.bytes_rx_app_start);
        let total_b = tx_b.saturating_add(rx_b);
        if elapsed < 1.0 || total_b < 16 || self.snr_count == 0 {
            return None;
        }
        let mean_snr = self.snr_sum_db / (self.snr_count as f64);
        let goodput_bps = (total_b as f64) * 8.0 / elapsed;
        let (occ_bw_hz, ref_bw_hz) = if self.narrow_mode {
            (400.0, 400.0)
        } else {
            (2400.0, REF_NOISE_BW_HZ)
        };
        let mean_profile: Vec<f32> = if self.h_profile_count > 0 {
            self.h_profile_sum_db
                .iter()
                .map(|&s| (s / (self.h_profile_count as f64)) as f32)
                .collect()
        } else {
            Vec::new()
        };
        let shannon_bps = shannon_from_h_profile_db(occ_bw_hz, mean_snr, ref_bw_hz, &mean_profile);
        let ppv_bps = ohf_ppv_from_h_profile_db(self.narrow_mode, mean_snr, ref_bw_hz, &mean_profile);
        let pct_of_ppv = if ppv_bps > 1e-6 {
            (goodput_bps / ppv_bps * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let eb_n0_db = effective_eb_n0_db(mean_snr, ref_bw_hz, goodput_bps);

        Some(SessionEfficiencySummary {
            peer: self.peer.clone(),
            narrow_mode: self.narrow_mode,
            duration_sec: (elapsed * 10.0).round() / 10.0,
            app_bytes_tx: tx_b,
            app_bytes_rx: rx_b,
            total_app_bytes: total_b,
            goodput_bps: (goodput_bps * 10.0).round() / 10.0,
            mean_snr_db: (mean_snr * 10.0).round() / 10.0,
            shannon_bps: shannon_bps.round(),
            ppv_ceiling_bps: ppv_bps.round(),
            pct_of_ppv: (pct_of_ppv * 10.0).round() / 10.0,
            eb_n0_db: eb_n0_db.map(|v| (v * 10.0).round() / 10.0),
            frames_tx: self.last_frames_tx.saturating_sub(self.frames_tx_start),
            frames_rx: self.last_frames_rx.saturating_sub(self.frames_rx_start),
            harq_repairs: self
                .last_harq_tx
                .saturating_sub(self.harq_tx_start)
                .saturating_add(self.last_harq_rx.saturating_sub(self.harq_rx_start)),
            completed,
        })
    }
}

/// Stateful coaching & efficiency monitor owned by `AppState`.
#[derive(Debug, Default)]
pub struct CoachingMonitor {
    last_rx_channel_seq: u64,
    last_peer_report_seq: u64,
    last_dial_freq_hz: Option<f64>,

    // Feature 1: TX ALC / audio drive too hot
    tx_hot_streak: u32,
    tx_clean_streak: u32,
    tx_drive_alert: Option<TxDriveAlert>,

    // Feature 2: Narrow rig IF filter detector
    narrow_if_streak: u32,
    flat_if_streak: u32,
    narrow_filter_alert: Option<NarrowFilterAlert>,
    latest_h_profile_db: Vec<f32>,
    latest_h_profile_wide: bool,
    passband_edges: Option<PassbandEdgeStats>,

    // Feature 4: Active + most recent completed session efficiency
    active_session: Option<ActiveSessionTrack>,
    last_session_efficiency: Option<SessionEfficiencySummary>,
}

impl CoachingMonitor {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Feed a new `LinkStatus` snapshot at wall-clock `now`.
    /// Returns `Some(SessionEfficiencySummary)` on the exact transition when a connected session
    /// finishes with enough data to report a meaningful Gap-to-Capacity summary.
    pub fn on_link_status(
        &mut self,
        st: &LinkStatus,
        now: Instant,
    ) -> Option<SessionEfficiencySummary> {
        // Reset passband filter streak if the operator QSYed by >= 500 Hz (new band/filter).
        if let (Some(prev), Some(curr)) = (self.last_dial_freq_hz, st.dial_freq_hz) {
            if (curr - prev).abs() >= 500.0 {
                self.narrow_if_streak = 0;
                self.flat_if_streak = 0;
                self.narrow_filter_alert = None;
            }
        }
        if st.dial_freq_hz.is_some() {
            self.last_dial_freq_hz = st.dial_freq_hz;
        }

        // Detect daemon restart (sequence numbers went backward)
        if st.rx_channel_seq < self.last_rx_channel_seq {
            self.last_rx_channel_seq = 0;
            self.narrow_if_streak = 0;
            self.flat_if_streak = 0;
            self.narrow_filter_alert = None;
        }
        if st.peer_report_seq < self.last_peer_report_seq {
            self.last_peer_report_seq = 0;
            self.tx_hot_streak = 0;
            self.tx_clean_streak = 0;
            self.tx_drive_alert = None;
        }

        let new_rx_burst = st.rx_channel_seq > self.last_rx_channel_seq;
        if new_rx_burst {
            self.last_rx_channel_seq = st.rx_channel_seq;
            self.eval_passband(st);
        } else if self.latest_h_profile_db.is_empty() && st.rx_h_profile_db.len() == 16 {
            // Seed sparkline immediately on initial snapshot (e.g., demo mode or reconnect).
            self.latest_h_profile_db = st.rx_h_profile_db.clone();
            self.latest_h_profile_wide = st.rx_h_profile_wide;
            self.passband_edges = compute_passband_edges(&st.rx_h_profile_db);
        }

        let new_peer_report = st.peer_report_seq > self.last_peer_report_seq;
        if new_peer_report {
            self.last_peer_report_seq = st.peer_report_seq;
        }

        // Session lifecycle tracking (Feature 4) — runs before eval_tx_drive so a new session
        // resets per-session TX drive hysteresis *before* counting its first peer report.
        let mut finished_summary = None;
        if st.state == "CONNECTED" {
            let same_session = self.active_session.as_ref().is_some_and(|a| {
                a.session_id == st.session_id
                    && Some(a.peer.as_str()) == st.peer.as_deref()
            });
            if !same_session {
                if let Some(prev) = self.active_session.take() {
                    if let Some(sum) = prev.build_summary(now, true) {
                        self.last_session_efficiency = Some(sum.clone());
                        finished_summary = Some(sum);
                    }
                }
                self.active_session = Some(ActiveSessionTrack::start(st, now));
                self.tx_hot_streak = 0;
                self.tx_clean_streak = 0;
                self.tx_drive_alert = None;
            } else if let Some(act) = self.active_session.as_mut() {
                act.update_counters(st, new_rx_burst, new_peer_report);
            }
        } else if let Some(prev) = self.active_session.take() {
            if let Some(sum) = prev.build_summary(now, true) {
                self.last_session_efficiency = Some(sum.clone());
                finished_summary = Some(sum);
            }
            self.tx_hot_streak = 0;
            self.tx_clean_streak = 0;
            self.tx_drive_alert = None;
        }

        if new_peer_report {
            self.eval_tx_drive(st);
        }

        finished_summary
    }

    fn eval_tx_drive(&mut self, st: &LinkStatus) {
        let (Some(snr), Some(evm), Some(gear)) =
            (st.peer_rx_snr_db, st.peer_rx_evm_db, st.peer_tx_gear.as_deref())
        else {
            return;
        };
        if !snr.is_finite() || !evm.is_finite() || !is_wide_gear_str(gear) {
            return;
        }
        // Only diagnose ALC distortion on flat paths with solid SNR
        if st.delay_spread_ms >= TX_DRIVE_FLAT_MAX_DELAY_MS || snr < TX_DRIVE_MIN_SNR_DB {
            return;
        }
        // `evm` is negative (e.g. -19.0 dB), `snr` is positive (e.g. +25.0 dB).
        // On a linear flat channel, |evm| ~= snr => divergence = snr + evm ~= 0 dB.
        let divergence = snr + evm;
        if divergence >= TX_DRIVE_HOT_DIVERGENCE_DB && evm > TX_DRIVE_CLEAN_EVM_DB {
            self.tx_hot_streak += 1;
            self.tx_clean_streak = 0;
            let severe_first = divergence >= 5.5 && st.tx_check.state != "confirmed";
            if self.tx_hot_streak >= 2 || severe_first {
                self.tx_drive_alert = Some(TxDriveAlert {
                    peer_snr_db: snr,
                    peer_evm_db: evm,
                    divergence_db: (divergence * 10.0).round() / 10.0,
                    delay_spread_ms: st.delay_spread_ms,
                    gear: gear.to_owned(),
                    consecutive_reports: self.tx_hot_streak,
                });
            }
        } else if divergence < TX_DRIVE_CLEAR_DIVERGENCE_DB || evm <= TX_DRIVE_CLEAN_EVM_DB {
            self.tx_clean_streak += 1;
            self.tx_hot_streak = 0;
            if self.tx_clean_streak >= 2 {
                self.tx_drive_alert = None;
            }
        }
    }

    fn eval_passband(&mut self, st: &LinkStatus) {
        if st.rx_h_profile_db.len() != 16 {
            return;
        }
        self.latest_h_profile_db = st.rx_h_profile_db.clone();
        self.latest_h_profile_wide = st.rx_h_profile_wide;
        let edges = compute_passband_edges(&st.rx_h_profile_db);
        self.passband_edges = edges;

        // Narrow rig IF filter check applies ONLY to wide bursts with reliable SNR and modest multipath
        if !st.rx_h_profile_wide {
            return;
        }
        let Some(snr) = st.rx_snr_db else {
            return;
        };
        if snr < NARROW_IF_MIN_SNR_DB || st.delay_spread_ms >= NARROW_IF_MAX_DELAY_MS {
            return;
        }
        let Some(e) = edges else {
            return;
        };
        let rolled_off = e.max_edge_drop_db >= NARROW_IF_EDGE_DROP_DB
            || (e.left_drop_db >= NARROW_IF_BOTH_EDGES_DROP_DB
                && e.right_drop_db >= NARROW_IF_BOTH_EDGES_DROP_DB);
        if rolled_off {
            self.narrow_if_streak += 1;
            self.flat_if_streak = 0;
            if self.narrow_if_streak >= 3 {
                self.narrow_filter_alert = Some(NarrowFilterAlert {
                    left_drop_db: (e.left_drop_db * 10.0).round() / 10.0,
                    right_drop_db: (e.right_drop_db * 10.0).round() / 10.0,
                    max_edge_drop_db: (e.max_edge_drop_db * 10.0).round() / 10.0,
                    consecutive_bursts: self.narrow_if_streak,
                });
            }
        } else if e.max_edge_drop_db < NARROW_IF_CLEAR_DROP_DB {
            self.flat_if_streak += 1;
            self.narrow_if_streak = 0;
            if self.flat_if_streak >= 2 {
                self.narrow_filter_alert = None;
            }
        }
    }

    pub fn snapshot(&self, now: Instant) -> CoachingSnapshot {
        let active_session_efficiency = self
            .active_session
            .as_ref()
            .and_then(|a| a.build_summary(now, false));
        CoachingSnapshot {
            tx_drive_alert: self.tx_drive_alert.clone(),
            narrow_filter_alert: self.narrow_filter_alert.clone(),
            latest_h_profile_db: self.latest_h_profile_db.clone(),
            latest_h_profile_wide: self.latest_h_profile_wide,
            passband_edges: self.passband_edges,
            last_session_efficiency: self.last_session_efficiency.clone(),
            active_session_efficiency,
        }
    }

    /// Returns the most recent completed session summary, or the active session's live summary.
    pub fn latest_efficiency(&self, now: Instant) -> Option<SessionEfficiencySummary> {
        self.active_session
            .as_ref()
            .and_then(|a| a.build_summary(now, false))
            .or_else(|| self.last_session_efficiency.clone())
    }
}

/// Compute outer-edge passband roll-off statistics for a 16-bin `h_profile_db` vector.
pub fn compute_passband_edges(h_profile_db: &[f32]) -> Option<PassbandEdgeStats> {
    if h_profile_db.len() != 16 || h_profile_db.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut center: Vec<f32> = h_profile_db[4..12].to_vec();
    center.sort_by(|a, b| a.total_cmp(b));
    let center_median_db = 0.5 * (center[3] + center[4]);
    let left_edge_db = 0.5 * (h_profile_db[0] + h_profile_db[1]);
    let right_edge_db = 0.5 * (h_profile_db[14] + h_profile_db[15]);
    let left_drop_db = center_median_db - left_edge_db;
    let right_drop_db = center_median_db - right_edge_db;
    Some(PassbandEdgeStats {
        center_median_db,
        left_edge_db,
        right_edge_db,
        left_drop_db,
        right_drop_db,
        max_edge_drop_db: left_drop_db.max(right_drop_db),
    })
}

/// Pure function building the live Channel-Health Strip readout from `LinkStatus`.
pub fn summarize_channel_health(st: &LinkStatus) -> ChannelHealthSummary {
    let has_data = st.rx_channel_seq > 0 || st.rx_snr_db.is_some();
    if !has_data {
        return ChannelHealthSummary {
            has_data: false,
            doppler_hz: 0.0,
            doppler_level: HealthLevel::Neutral,
            delay_spread_ms: 0.0,
            delay_level: HealthLevel::Neutral,
            blanked_pct: 0.0,
            blanked_level: HealthLevel::Neutral,
            acm_reason: "Waiting for RX".into(),
            acm_level: HealthLevel::Neutral,
        };
    }

    let doppler = st.rx_doppler_hz.max(0.0);
    let delay = st.delay_spread_ms.max(0.0);
    let blanked_pct = (st.rx_blanked_frac.clamp(0.0, 1.0)) * 100.0;
    let snr = st.rx_snr_db.unwrap_or(0.0);

    let doppler_level = if doppler >= 2.0 {
        HealthLevel::Alert
    } else if doppler >= 0.8 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };
    let delay_level = if delay >= 2.0 {
        HealthLevel::Alert
    } else if delay >= 0.8 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };
    let blanked_level = if blanked_pct >= 5.0 {
        HealthLevel::Alert
    } else if blanked_pct >= 1.0 {
        HealthLevel::Warn
    } else {
        HealthLevel::Good
    };

    let (acm_reason, acm_level) = if (st.narrow_only || st.narrow_locked) && delay >= 2.25 {
        ("Deep multipath (G0 hold)".into(), HealthLevel::Alert)
    } else if doppler >= 2.0 {
        ("Fast Doppler (gear capped)".into(), HealthLevel::Alert)
    } else if delay >= 1.5 {
        ("Heavy multipath".into(), HealthLevel::Alert)
    } else if blanked_pct >= 5.0 {
        ("Heavy QRN blanking".into(), HealthLevel::Alert)
    } else if snr < 6.0 {
        ("Weak SNR".into(), HealthLevel::Warn)
    } else if doppler >= 0.8 || delay >= 0.8 {
        ("Moderate fading".into(), HealthLevel::Warn)
    } else if blanked_pct >= 1.0 {
        ("Light QRN blanking".into(), HealthLevel::Warn)
    } else {
        ("Flat / clean path".into(), HealthLevel::Good)
    };

    ChannelHealthSummary {
        has_data: true,
        doppler_hz: doppler,
        doppler_level,
        delay_spread_ms: delay,
        delay_level,
        blanked_pct,
        blanked_level,
        acm_reason,
        acm_level,
    }
}

fn is_wide_gear_str(g: &str) -> bool {
    matches!(g, "G1" | "G2" | "G3" | "G4" | "G5" | "G6" | "G7")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::TxCheckStatus;
    use std::collections::BTreeMap;
    use std::time::Duration;

    fn sample_status() -> LinkStatus {
        LinkStatus {
            callsign: "NT7S-1".into(),
            state: "CONNECTED".into(),
            peer: Some("W7AW".into()),
            session_id: 7,
            last_disconnect_reason: None,
            tx_gear: "G4".into(),
            tx_bps: 5400,
            narrow_only: false,
            narrow_locked: false,
            unattended: false,
            regulatory_blocks: 0,
            channel_busy: false,
            ignore_busy: false,
            session_carrier_hz: 1500.0,
            narrow_slots_hz: vec![],
            monitor_dgrams: false,
            dial_freq_hz: Some(14_115_000.0),
            cat_live: Some(true),
            cat_rig_model: None,
            cat_rig_name: None,
            tx_waiting_busy: false,
            tx_waiting_desc: None,
            tx_waiting_sec: None,
            tx_hold: false,
            tx_expire_sec: None,
            busy_sensitivity: Some("normal".into()),
            busy_threshold_offset_db: Some(0.0),
            tx_pending: vec![],
            tx_history: vec![],
            rx_snr_db: Some(22.0),
            rx_evm_db: Some(-22.5),
            tx_check: TxCheckStatus {
                state: "not_confirmed".into(),
                reports: 1,
                best_evm_db: Some(-19.0),
                best_peer: Some("W7AW".into()),
                best_gear: Some("G4".into()),
                best_utc: None,
                hint: None,
            },
            rx_cfo_hz: 0.0,
            hum_freq_hz: 0.0,
            delay_spread_ms: 0.04,
            doppler_coherence: 0.99,
            tx_queue_bytes: 0,
            pending_dgrams: 0,
            pending_beacons: 0,
            heard_count: 1,
            in_flight_seq: None,
            in_flight_rv: None,
            frames_tx: 0,
            frames_rx: 0,
            harq_repairs_tx: 0,
            harq_repairs_rx: 0,
            bytes_tx_app: 0,
            bytes_rx_app: 0,
            bytes_tx_wire: 0,
            stream_tx_acked: BTreeMap::new(),
            stream_tx_queued: BTreeMap::new(),
            stream_tx_unacked: BTreeMap::new(),
            capabilities: vec![],
            peer_capabilities: vec![],
            beacon_enabled: false,
            beacon_grid: String::new(),
            beacon_interval_sec: 0.0,
            id_count: 0,
            id_due_in_sec: 540.0,
            cw_id_enabled: true,
            cw_id_tx_count: 0,
            calibrating_tx: false,
            tx_gain: Some(0.5),
            rx_audio_drops: 0,
            rx_queue_depth: 0,
            rx_scans_shed: 0,
            rx_scans_shed_recent: 0,
            rx_channel_seq: 0,
            rx_doppler_hz: 0.15,
            rx_blanked_frac: 0.0,
            rx_h_profile_db: vec![],
            rx_h_profile_wide: false,
            peer_report_seq: 0,
            peer_rx_snr_db: None,
            peer_rx_evm_db: None,
            peer_tx_gear: None,
        }
    }

    #[test]
    fn tx_drive_hot_triggers_on_flat_path_and_clears_when_backed_off() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        // Repeated polls with same peer_report_seq=1 (moderate +4.0 dB gap) must NOT double-count.
        st.peer_report_seq = 1;
        st.peer_rx_snr_db = Some(23.0);
        st.peer_rx_evm_db = Some(-19.0); // +4.0 dB gap
        st.peer_tx_gear = Some("G4".into());
        mon.on_link_status(&st, t0);
        mon.on_link_status(&st, t0 + Duration::from_secs(1));
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());

        // Second distinct peer report latches the coaching pill.
        st.peer_report_seq = 2;
        mon.on_link_status(&st, t0 + Duration::from_secs(2));
        let alert = mon
            .snapshot(t0 + Duration::from_secs(2))
            .tx_drive_alert
            .expect("alert should latch on 2nd consecutive hot report");
        assert_eq!(alert.pill_label(), "TX DRIVE HOT");
        assert!((alert.divergence_db - 4.0).abs() < 0.05);

        // Two clean reports clear it.
        st.peer_report_seq = 3;
        st.peer_rx_evm_db = Some(-22.0); // +1.0 dB gap
        mon.on_link_status(&st, t0 + Duration::from_secs(3));
        assert!(mon.snapshot(t0 + Duration::from_secs(3)).tx_drive_alert.is_some());
        st.peer_report_seq = 4;
        mon.on_link_status(&st, t0 + Duration::from_secs(4));
        assert!(mon.snapshot(t0 + Duration::from_secs(4)).tx_drive_alert.is_none());
    }

    #[test]
    fn tx_drive_hot_ignores_multipath_and_already_clean_tx() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();

        // Multipath channel (delay_spread >= 0.10 ms) must NOT blame TX ALC.
        st.delay_spread_ms = 0.45;
        st.peer_rx_snr_db = Some(25.0);
        st.peer_rx_evm_db = Some(-18.0);
        st.peer_tx_gear = Some("G4".into());
        for seq in 1..=4 {
            st.peer_report_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());

        // Already cleaner than -26 dB TX CLEAN mark must NOT warn even at +32 dB SNR.
        st.delay_spread_ms = 0.02;
        st.peer_rx_snr_db = Some(33.0);
        st.peer_rx_evm_db = Some(-27.0);
        for seq in 5..=8 {
            st.peer_report_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).tx_drive_alert.is_none());
    }

    #[test]
    fn narrow_if_filter_latches_after_three_wide_bursts_and_resets_on_qsy() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.delay_spread_ms = 0.25;
        st.rx_h_profile_wide = true;
        st.rx_h_profile_db = vec![
            -9.5, -7.5, -2.0, -0.4, 0.0, 0.2, 0.1, 0.0,
            -0.1, 0.2, 0.1, 0.0, -0.3, -1.8, -7.2, -9.8,
        ];

        for seq in 1..=2 {
            st.rx_channel_seq = seq;
            mon.on_link_status(&st, t0);
            assert!(mon.snapshot(t0).narrow_filter_alert.is_none());
        }
        st.rx_channel_seq = 3;
        mon.on_link_status(&st, t0);
        let alert = mon
            .snapshot(t0)
            .narrow_filter_alert
            .expect("3rd rolled-off wide burst must latch NARROW IF FILTER");
        assert!(alert.left_drop_db > 8.0);
        assert!(alert.right_drop_db > 8.0);

        // QSY to a new band resets the filter warning cleanly.
        st.dial_freq_hz = Some(7_088_000.0);
        mon.on_link_status(&st, t0 + Duration::from_secs(1));
        assert!(mon.snapshot(t0 + Duration::from_secs(1)).narrow_filter_alert.is_none());
    }

    #[test]
    fn narrow_if_filter_ignores_narrow_500hz_bursts() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.rx_h_profile_wide = false;
        st.rx_h_profile_db = vec![
            -12.0, -10.0, -1.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            0.0, 0.0, 0.0, 0.0, 0.0, -1.0, -10.0, -12.0,
        ];
        for seq in 1..=5 {
            st.rx_channel_seq = seq;
            mon.on_link_status(&st, t0);
        }
        assert!(mon.snapshot(t0).narrow_filter_alert.is_none());
    }

    #[test]
    fn post_qso_session_efficiency_computes_ppv_and_eb_n0_on_disconnect() {
        let mut mon = CoachingMonitor::default();
        let t0 = Instant::now();
        let mut st = sample_status();
        st.rx_snr_db = Some(21.4);
        st.rx_channel_seq = 1;
        st.rx_h_profile_wide = true;
        st.rx_h_profile_db = vec![0.0; 16];
        st.bytes_tx_app = 1000;
        st.bytes_rx_app = 500;
        assert!(mon.on_link_status(&st, t0).is_none());

        // Transfer 14,848 bytes over 35 s
        st.rx_channel_seq = 2;
        st.bytes_tx_app = 1000 + 14_848;
        st.frames_tx = 5;
        assert!(mon.on_link_status(&st, t0 + Duration::from_secs(35)).is_none());

        // Disconnect triggers completed summary
        st.state = "IDLE".into();
        st.peer = None;
        let sum = mon
            .on_link_status(&st, t0 + Duration::from_secs(35))
            .expect("disconnect should produce SessionEfficiencySummary");
        assert_eq!(sum.peer, "W7AW");
        assert_eq!(sum.total_app_bytes, 14_848);
        assert!((sum.goodput_bps - 3393.8).abs() < 1.0);
        assert!(sum.ppv_ceiling_bps > 9000.0);
        assert!(sum.pct_of_ppv > 10.0 && sum.pct_of_ppv < 100.0);
        assert!(sum.eb_n0_db.is_some());
        let line = sum.one_line_summary();
        assert!(line.contains("W7AW") && line.contains("PPV ceiling") && line.contains("L2 Eb/N0"));
    }

    #[test]
    fn channel_health_explains_acm_hold_reasons() {
        let mut st = sample_status();
        st.rx_channel_seq = 1;
        st.rx_doppler_hz = 0.2;
        st.delay_spread_ms = 0.3;
        st.rx_blanked_frac = 0.0;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Flat / clean path");

        st.rx_doppler_hz = 2.6;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Fast Doppler (gear capped)");

        st.rx_doppler_hz = 0.4;
        st.narrow_only = true;
        st.delay_spread_ms = 2.5;
        assert_eq!(summarize_channel_health(&st).acm_reason, "Deep multipath (G0 hold)");
    }
}
