//! Attended repeating OHFD TX sequencer (`OhfdRepeatConfig` / `OhfdRepeatStatus`).
//!
//! Runs inside `ohf-app` (`AppController`) so it is shared identically by `ohf-gui` and
//! `ohf-tui`, requires no new daemon wire protocol commands, and automatically stops when
//! the operator closes the client (enforcing attended operation).
//!
//! Thermal & regulatory safety invariants:
//! - Pause `gap_sec` is measured **end-of-TX to start-of-next-TX** with a hard 15 s floor
//!   so constant-envelope OHFD bursts (27.5–110 s) always have a PA cool-down window.
//! - Random timing jitter is strictly **additive** (`+0..=jitter_max_sec`), never reducing
//!   the cool-down gap below `gap_sec`.
//! - Optional power-stepping only steps **downward** (more audio attenuation, clamped to
//!   `OHFD_MAX_TX_BACKOFF_DB`) from the operator's `OHFD Drive` setting — never louder.
//! - Every transmission still traverses `ohf-modemd`'s full TX gate (unattended check,
//!   busy-channel check, idle link check, TX Hold, PTT watchdog, and backoff check).

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ohf_proto::{
    format_ohfd_drive_db, quantize_ohfd_power_dbm, OHFD_DEFAULT_TX_BACKOFF_DB,
    OHFD_MAX_TX_BACKOFF_DB,
};

use crate::config::OhfdTxPowerMode;

/// Minimum cool-down gap (seconds) between the end of one OHFD TX and the start of the next.
pub const OHFD_REPEAT_MIN_GAP_SEC: u32 = 15;
/// Maximum cool-down gap (seconds).
pub const OHFD_REPEAT_MAX_GAP_SEC: u32 = 3600;
/// Maximum additive random timing jitter (seconds).
pub const OHFD_REPEAT_MAX_JITTER_SEC: u32 = 300;
/// Retry delay (seconds) when a scheduled repeat is deferred by a busy channel.
pub const OHFD_REPEAT_BUSY_RETRY_SEC: u32 = 15;
/// Maximum seconds to wait in `Launching` for the daemon to confirm `ohfd_tx_active` or increment `ohfd_tx_count`.
pub const OHFD_REPEAT_LAUNCH_TIMEOUT_SEC: f64 = 10.0;

/// Nominal on-air duration (seconds) of each OHFD tier.
pub fn ohfd_tier_duration_sec(tier: &str) -> f64 {
    match tier.trim().to_ascii_uppercase().as_str() {
        "OHFD60" => 55.0,
        "OHFD120" => 110.0,
        _ => 27.5,
    }
}

/// Maximum valid tone-0 offset (Hz from OHFD sub-band center) for a given tier.
/// Matches `ohf-modemd` / `deep_snr_tab.rs` (`-90..=+max_off` inside the ±100 Hz sub-band).
pub fn ohfd_tier_max_offset_hz(tier: &str) -> f32 {
    match tier.trim().to_ascii_uppercase().as_str() {
        "OHFD60" => 65.0,
        "OHFD120" => 77.5,
        _ => 40.0,
    }
}

/// Which OHFD tier(s) to transmit across successive repeats.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OhfdTierPlan {
    /// Repeat a single tier (`"OHFD30"`, `"OHFD60"`, or `"OHFD120"`).
    Single(String),
    /// Cycle through all three tiers: `OHFD30 -> OHFD60 -> OHFD120 -> ...`
    CycleAll,
    /// Cycle through deep DX tiers: `OHFD60 -> OHFD120 -> ...`
    Cycle60_120,
    /// Cycle through faster tiers: `OHFD30 -> OHFD60 -> ...`
    Cycle30_60,
}

impl Default for OhfdTierPlan {
    fn default() -> Self {
        Self::Single("OHFD30".to_owned())
    }
}

impl OhfdTierPlan {
    /// Normalize a single-tier plan to one of the canonical tier names.
    pub fn normalized(self) -> Self {
        match self {
            Self::Single(t) => {
                let canon = match t.trim().to_ascii_uppercase().as_str() {
                    "OHFD60" | "D60" | "60" => "OHFD60",
                    "OHFD120" | "D120" | "120" => "OHFD120",
                    _ => "OHFD30",
                };
                Self::Single(canon.to_owned())
            }
            other => other,
        }
    }

    /// Tier name for 0-based transmission step `step_idx`.
    pub fn tier_for_step(&self, step_idx: u32) -> &'static str {
        match self {
            Self::Single(t) => match t.as_str() {
                "OHFD60" => "OHFD60",
                "OHFD120" => "OHFD120",
                _ => "OHFD30",
            },
            Self::CycleAll => match step_idx % 3 {
                0 => "OHFD30",
                1 => "OHFD60",
                _ => "OHFD120",
            },
            Self::Cycle60_120 => match step_idx % 2 {
                0 => "OHFD60",
                _ => "OHFD120",
            },
            Self::Cycle30_60 => match step_idx % 2 {
                0 => "OHFD30",
                _ => "OHFD60",
            },
        }
    }

    /// Most restrictive upper offset bound (Hz) across all tiers in this plan.
    pub fn max_offset_hz(&self) -> f32 {
        match self {
            Self::Single(t) => ohfd_tier_max_offset_hz(t),
            Self::CycleAll | Self::Cycle30_60 => ohfd_tier_max_offset_hz("OHFD30"),
            Self::Cycle60_120 => ohfd_tier_max_offset_hz("OHFD60"),
        }
    }

    /// Average on-air burst duration (seconds) across one full cycle of this plan.
    pub fn avg_tx_duration_sec(&self) -> f64 {
        match self {
            Self::Single(t) => ohfd_tier_duration_sec(t),
            Self::CycleAll => (27.5 + 55.0 + 110.0) / 3.0,
            Self::Cycle60_120 => (55.0 + 110.0) / 2.0,
            Self::Cycle30_60 => (27.5 + 55.0) / 2.0,
        }
    }

    /// Estimated average TX duty cycle (%) for a given cool-down gap and max jitter.
    pub fn estimated_duty_cycle_pct(&self, gap_sec: u32, jitter_max_sec: u32) -> f32 {
        let on = self.avg_tx_duration_sec();
        let off = (gap_sec.max(OHFD_REPEAT_MIN_GAP_SEC) as f64)
            + 0.5 * (jitter_max_sec.min(OHFD_REPEAT_MAX_JITTER_SEC) as f64);
        ((on / (on + off)) * 100.0).clamp(0.0, 100.0) as f32
    }

    /// Short human-readable label for status lines and UI selectors.
    pub fn label(&self) -> String {
        match self {
            Self::Single(t) => t.clone(),
            Self::CycleAll => "Cycle 30→60→120".to_owned(),
            Self::Cycle60_120 => "Cycle 60→120".to_owned(),
            Self::Cycle30_60 => "Cycle 30→60".to_owned(),
        }
    }
}

/// How the tone-0 audio offset inside the 200 Hz OHFD sub-band is chosen per repeat.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum OhfdOffsetPlan {
    /// Let the daemon pick a fresh random safe offset on every transmission.
    #[default]
    Random,
    /// Step deterministically across 4 evenly spaced slots inside the tier's safe sub-band.
    Spread,
    /// Use a fixed tone-0 offset (Hz from center, clamped to each tier's valid range).
    Fixed(f32),
}

impl OhfdOffsetPlan {
    /// Compute the `offset_hz` argument passed to `ControlCmd::OhfdTx` for `step_idx` and `tier`.
    pub fn offset_for_step(&self, step_idx: u32, tier: &str) -> Option<f32> {
        let max_off = ohfd_tier_max_offset_hz(tier);
        match *self {
            Self::Random => None,
            Self::Fixed(hz) => {
                if hz.is_finite() {
                    Some(hz.clamp(-90.0, max_off))
                } else {
                    None
                }
            }
            Self::Spread => {
                // 4 non-overlapping spread fractions across [-90, max_off], rounded to 0.5 Hz.
                const FRACS: [f32; 4] = [0.10, 0.37, 0.63, 0.90];
                let frac = FRACS[(step_idx as usize) % FRACS.len()];
                let raw = -90.0 + frac * (max_off + 90.0);
                let snapped = (raw * 2.0).round() * 0.5;
                Some(snapped.clamp(-90.0, max_off))
            }
        }
    }

    pub fn label(&self) -> String {
        match *self {
            Self::Random => "Random".to_owned(),
            Self::Spread => "Spread (4-slot)".to_owned(),
            Self::Fixed(hz) => format!("Fixed ({hz:+.0} Hz)"),
        }
    }
}

/// Optional downward-only TX power stepping across repeats (never louder than base `OHFD Drive`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OhfdPowerStep {
    /// Keep the configured `OHFD Drive` backoff constant on every transmission.
    #[default]
    Constant,
    /// Step attenuation down in 4 steps (`0, -3, -6, -9 dB` relative to base drive) and repeat.
    StepDown3dB,
    /// Step attenuation down in 4 steps (`0, -6, -12, -18 dB` relative to base drive) and repeat.
    StepDown6dB,
}

impl OhfdPowerStep {
    /// Extra attenuation (dB, `>= 0.0`) added to base `ohfd_tx_backoff_db` on `step_idx`.
    pub fn extra_backoff_db(&self, step_idx: u32) -> f32 {
        match *self {
            Self::Constant => 0.0,
            Self::StepDown3dB => ((step_idx % 4) as f32) * 3.0,
            Self::StepDown6dB => ((step_idx % 4) as f32) * 6.0,
        }
    }

    pub fn label(&self) -> &'static str {
        match *self {
            Self::Constant => "Constant",
            Self::StepDown3dB => "Step -3 dB ×4",
            Self::StepDown6dB => "Step -6 dB ×4",
        }
    }
}

/// Compute the effective `(tx_backoff_db, payload_power_dbm)` for one stepped transmission.
///
/// Guarantees `tx_backoff_db` is always `>= base_backoff_db` and `<= OHFD_MAX_TX_BACKOFF_DB`,
/// and keeps the encoded OHFD header power honest relative to the applied step attenuation.
pub fn compute_step_drive_and_power(
    base_backoff_db: f32,
    extra_backoff_db: f32,
    rig_pwr_dbm: i8,
    pwr_mode: OhfdTxPowerMode,
    fixed_pwr_dbm: i8,
) -> (f32, Option<i8>) {
    let base = if base_backoff_db.is_finite() {
        base_backoff_db.clamp(0.0, OHFD_MAX_TX_BACKOFF_DB)
    } else {
        OHFD_DEFAULT_TX_BACKOFF_DB
    };
    let extra = if extra_backoff_db.is_finite() {
        extra_backoff_db.max(0.0)
    } else {
        0.0
    };
    let total = (base + extra).clamp(base, OHFD_MAX_TX_BACKOFF_DB);
    let total_clean = if total == 0.0 { 0.0 } else { total };
    let applied_extra = (total_clean - base).max(0.0);

    let pwr = match pwr_mode {
        OhfdTxPowerMode::Auto => {
            let est = ((rig_pwr_dbm as f32) - total_clean)
                .round()
                .clamp(-30.0, 60.0) as i8;
            Some(quantize_ohfd_power_dbm(est))
        }
        OhfdTxPowerMode::Fixed => {
            let est = ((fixed_pwr_dbm as f32) - applied_extra)
                .round()
                .clamp(-30.0, 60.0) as i8;
            Some(quantize_ohfd_power_dbm(est))
        }
        OhfdTxPowerMode::Omit => None,
    };
    (total_clean, pwr)
}

/// Complete configuration for an attended OHFD repeating TX sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct OhfdRepeatConfig {
    pub tier_plan: OhfdTierPlan,
    pub is_short_text: bool,
    pub text: String,
    pub gap_sec: u32,
    pub jitter_max_sec: u32,
    pub offset_plan: OhfdOffsetPlan,
    pub power_step: OhfdPowerStep,
    /// Maximum number of transmissions before auto-stopping (`None` = manual stop).
    pub max_tx: Option<u32>,
}

impl Default for OhfdRepeatConfig {
    fn default() -> Self {
        Self {
            tier_plan: OhfdTierPlan::default(),
            is_short_text: false,
            text: String::new(),
            gap_sec: 120,
            jitter_max_sec: 15,
            offset_plan: OhfdOffsetPlan::Random,
            power_step: OhfdPowerStep::Constant,
            max_tx: Some(10),
        }
    }
}

impl OhfdRepeatConfig {
    /// Return a sanitized copy with clamped numeric bounds and normalized tier plan.
    pub fn sanitized(mut self) -> Self {
        self.tier_plan = self.tier_plan.normalized();
        self.text = self.text.trim().to_owned();
        self.gap_sec = self
            .gap_sec
            .clamp(OHFD_REPEAT_MIN_GAP_SEC, OHFD_REPEAT_MAX_GAP_SEC);
        self.jitter_max_sec = self.jitter_max_sec.min(OHFD_REPEAT_MAX_JITTER_SEC);
        if let OhfdOffsetPlan::Fixed(hz) = self.offset_plan {
            if !hz.is_finite() {
                self.offset_plan = OhfdOffsetPlan::Random;
            }
        }
        if let Some(m) = self.max_tx {
            self.max_tx = Some(m.clamp(1, 999));
        }
        self
    }
}

/// Current phase of the repeating OHFD TX sequencer.
#[derive(Debug, Clone, PartialEq)]
pub enum OhfdRepeatPhase {
    Idle,
    /// `OHFD_TX` was accepted by the daemon; waiting for `ohfd_tx_active` to go true (or complete).
    Launching {
        started_at: Instant,
        tier: String,
        expected_dur_sec: f64,
        prev_tx_count: u64,
    },
    /// Daemon confirmed `ohfd_tx_active == true`; waiting for transmission to finish.
    Transmitting {
        started_at: Instant,
        tier: String,
        expected_dur_sec: f64,
        prev_tx_count: u64,
    },
    /// Waiting during cool-down pause (or busy-channel deferral) before next transmission.
    Waiting {
        wait_until: Instant,
        total_wait_sec: u32,
        next_tier: String,
        deferred_busy: bool,
    },
}

/// Live repeating OHFD TX sequencer state exposed on `AppState` for GUI & TUI rendering.
#[derive(Debug, Clone)]
pub struct OhfdRepeatStatus {
    pub active: bool,
    pub config: OhfdRepeatConfig,
    pub phase: OhfdRepeatPhase,
    pub sent_count: u32,
    pub last_tier: Option<String>,
    pub last_offset_hz: Option<f32>,
    pub last_backoff_db: Option<f32>,
    pub last_power_dbm: Option<i8>,
    pub last_stop_reason: Option<String>,
}

impl Default for OhfdRepeatStatus {
    fn default() -> Self {
        Self {
            active: false,
            config: OhfdRepeatConfig::default(),
            phase: OhfdRepeatPhase::Idle,
            sent_count: 0,
            last_tier: None,
            last_offset_hz: None,
            last_backoff_db: None,
            last_power_dbm: None,
            last_stop_reason: None,
        }
    }
}

impl OhfdRepeatStatus {
    /// Mark the sequencer stopped with a human-readable reason.
    pub fn stop(&mut self, reason: impl Into<String>) {
        self.active = false;
        self.phase = OhfdRepeatPhase::Idle;
        self.last_stop_reason = Some(reason.into());
    }

    /// Seconds remaining until the next TX (when in `Waiting`), or `None` otherwise.
    pub fn next_tx_in_sec(&self, now: Instant) -> Option<u64> {
        match self.phase {
            OhfdRepeatPhase::Waiting { wait_until, .. } => {
                Some(wait_until.saturating_duration_since(now).as_secs())
            }
            _ => None,
        }
    }

    /// Elapsed seconds of the current transmission (when `Launching` or `Transmitting`).
    pub fn tx_elapsed_sec(&self, now: Instant) -> Option<(u64, u64)> {
        match self.phase {
            OhfdRepeatPhase::Launching {
                started_at,
                expected_dur_sec,
                ..
            }
            | OhfdRepeatPhase::Transmitting {
                started_at,
                expected_dur_sec,
                ..
            } => Some((
                now.saturating_duration_since(started_at).as_secs(),
                expected_dur_sec.round() as u64,
            )),
            _ => None,
        }
    }

    /// Compact single-line status string suitable for both GUI and TUI banners.
    pub fn summary_line(&self, now: Instant) -> String {
        if !self.active {
            return self
                .last_stop_reason
                .clone()
                .unwrap_or_else(|| "Repeat idle".to_owned());
        }
        let count_s = match self.config.max_tx {
            Some(m) => format!("{}/{m}", self.sent_count),
            None => format!("{}/∞", self.sent_count),
        };
        let step_detail = if self.config.power_step != OhfdPowerStep::Constant {
            match (self.last_backoff_db, self.last_power_dbm) {
                (Some(b), Some(p)) => {
                    format!(" · {p:+} dBm ({})", format_ohfd_drive_db(b))
                }
                (Some(b), None) => format!(" · {}", format_ohfd_drive_db(b)),
                _ => String::new(),
            }
        } else {
            String::new()
        };
        match &self.phase {
            OhfdRepeatPhase::Launching {
                started_at,
                tier,
                expected_dur_sec,
                ..
            }
            | OhfdRepeatPhase::Transmitting {
                started_at,
                tier,
                expected_dur_sec,
                ..
            } => {
                let el = now.saturating_duration_since(*started_at).as_secs();
                let dur = expected_dur_sec.round() as u64;
                format!("TX #{count_s} · {tier} ({el}s/{dur}s){step_detail}")
            }
            OhfdRepeatPhase::Waiting {
                wait_until,
                next_tier,
                deferred_busy,
                ..
            } => {
                let rem = wait_until.saturating_duration_since(now).as_secs();
                let mm = rem / 60;
                let ss = rem % 60;
                if *deferred_busy {
                    format!("Sent {count_s} · Busy — retry {next_tier} in {mm:02}:{ss:02}")
                } else {
                    format!("Sent {count_s} · Next: {next_tier} in {mm:02}:{ss:02}")
                }
            }
            OhfdRepeatPhase::Idle => format!("Sent {count_s}"),
        }
    }
}

/// Seed a lightweight SplitMix64 state from wall-clock nanoseconds + generation counter.
pub fn seed_jitter_rng(salt: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    nanos ^ salt.wrapping_mul(0xBF58_476D_1CE4_E5B9) ^ 0x94D0_49BB_1331_11EB
}

/// Draw an additive random jitter duration in `0..=max_sec` seconds (SplitMix64).
pub fn next_jitter_sec(rng_state: &mut u64, max_sec: u32) -> u32 {
    if max_sec == 0 {
        return 0;
    }
    *rng_state = rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *rng_state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z % ((max_sec as u64) + 1)) as u32
}

/// Defer an active waiting sequencer slightly (e.g., on CAT QSY) so we never key mid-tune.
pub(crate) fn defer_ohfd_repeat_for_qsy(seq: &mut OhfdRepeatStatus, settle: Duration) {
    if !seq.active {
        return;
    }
    if let OhfdRepeatPhase::Waiting {
        ref mut wait_until, ..
    } = seq.phase
    {
        let hold = Instant::now() + settle;
        if *wait_until < hold {
            *wait_until = hold;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_plans_cycle_in_expected_order_and_bounds() {
        let single = OhfdTierPlan::Single("ohfd120".into()).normalized();
        assert_eq!(single.tier_for_step(0), "OHFD120");
        assert_eq!(single.tier_for_step(5), "OHFD120");
        assert!((single.max_offset_hz() - 77.5).abs() < 0.01);

        let all = OhfdTierPlan::CycleAll;
        assert_eq!(
            (0..6).map(|i| all.tier_for_step(i)).collect::<Vec<_>>(),
            vec!["OHFD30", "OHFD60", "OHFD120", "OHFD30", "OHFD60", "OHFD120"]
        );
        assert!((all.max_offset_hz() - 40.0).abs() < 0.01);

        let dx = OhfdTierPlan::Cycle60_120;
        assert_eq!(
            (0..4).map(|i| dx.tier_for_step(i)).collect::<Vec<_>>(),
            vec!["OHFD60", "OHFD120", "OHFD60", "OHFD120"]
        );
        assert!((dx.max_offset_hz() - 65.0).abs() < 0.01);

        let fast = OhfdTierPlan::Cycle30_60;
        assert_eq!(
            (0..4).map(|i| fast.tier_for_step(i)).collect::<Vec<_>>(),
            vec!["OHFD30", "OHFD60", "OHFD30", "OHFD60"]
        );
    }

    #[test]
    fn offset_plans_stay_within_tier_bounds() {
        assert_eq!(OhfdOffsetPlan::Random.offset_for_step(0, "OHFD30"), None);
        assert_eq!(OhfdOffsetPlan::Fixed(70.0).offset_for_step(0, "OHFD30"), Some(40.0));
        assert_eq!(OhfdOffsetPlan::Fixed(70.0).offset_for_step(0, "OHFD120"), Some(70.0));
        assert_eq!(OhfdOffsetPlan::Fixed(-120.0).offset_for_step(0, "OHFD60"), Some(-90.0));

        for tier in ["OHFD30", "OHFD60", "OHFD120"] {
            let max_off = ohfd_tier_max_offset_hz(tier);
            let slots: Vec<f32> = (0..4)
                .map(|i| OhfdOffsetPlan::Spread.offset_for_step(i, tier).unwrap())
                .collect();
            for &s in &slots {
                assert!((-90.0..=max_off).contains(&s), "{tier} slot {s} out of bounds");
            }
            assert!(slots[0] < slots[1] && slots[1] < slots[2] && slots[2] < slots[3]);
        }
    }

    #[test]
    fn power_stepping_never_exceeds_base_drive_and_reports_honest_dbm() {
        // 100 W rig (50 dBm) with base -6 dB drive (~25 W / 44 -> 43 dBm)
        let mut last_backoff = -1.0_f32;
        for step in 0..4 {
            let extra = OhfdPowerStep::StepDown6dB.extra_backoff_db(step);
            let (bk, pwr) = compute_step_drive_and_power(6.0, extra, 50, OhfdTxPowerMode::Auto, 40);
            assert!((6.0..=OHFD_MAX_TX_BACKOFF_DB).contains(&bk));
            assert!(bk > last_backoff);
            last_backoff = bk;
            assert!(pwr.is_some());
        }
        // Clamped at 30 dB max backoff (never wraps or goes below base)
        let (bk, pwr) = compute_step_drive_and_power(24.0, 18.0, 40, OhfdTxPowerMode::Auto, 40);
        assert!((bk - 30.0).abs() < 0.01);
        assert_eq!(pwr, Some(10));

        // Fixed power mode also steps down by the applied extra attenuation
        let (bk_f, pwr_f) =
            compute_step_drive_and_power(6.0, 6.0, 50, OhfdTxPowerMode::Fixed, 37);
        assert!((bk_f - 12.0).abs() < 0.01);
        assert_eq!(pwr_f, Some(30)); // 37 - 6 = 31 -> quantized to 30 dBm

        // Omit stays None
        let (_, pwr_o) = compute_step_drive_and_power(6.0, 6.0, 50, OhfdTxPowerMode::Omit, 37);
        assert_eq!(pwr_o, None);
    }

    #[test]
    fn jitter_prng_respects_bounds_and_varies() {
        let mut rng = 0x1234_5678_9ABC_DEF0;
        assert_eq!(next_jitter_sec(&mut rng, 0), 0);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..64 {
            let j = next_jitter_sec(&mut rng, 30);
            assert!(j <= 30);
            seen.insert(j);
        }
        assert!(seen.len() >= 10, "jitter should spread across range");
    }

    #[test]
    fn config_sanitization_enforces_thermal_gap_floor() {
        let cfg = OhfdRepeatConfig {
            gap_sec: 2,
            jitter_max_sec: 999,
            max_tx: Some(0),
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.gap_sec, OHFD_REPEAT_MIN_GAP_SEC);
        assert_eq!(cfg.jitter_max_sec, OHFD_REPEAT_MAX_JITTER_SEC);
        assert_eq!(cfg.max_tx, Some(1));
    }
}
