//! Closed-Loop Adaptive Coding & Modulation (ACM) controller for open-hf-2800 gears `G0`–`G7` / `N1`–`N3`.
//!
//! Direct port of `modem/open_hf_l2/acm.py`.

use ohf_proto::GearId;

use crate::ml_acm::AcmMode;

/// Operational ACM thresholds, PHY rates, and burst-aggregation limits for each gear.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GearProfile {
    pub gear_id: GearId,
    pub narrow_mode: bool,
    pub net_bps: u32,
    pub min_snr_db: f64,
    pub upshift_snr_db: f64,
    pub max_chunk_bytes: usize,
    pub max_subframes: usize,
}

/// Legacy 9-rung wide ladder (`G0`, `N1`, `G1`–`G7`) used when talking to v0.4–v0.6.2 peers
/// that do not advertise `FLAG_WIDE_G1H` (`0x01`).
pub const GEAR_LADDER_LEGACY: [GearProfile; 9] = [
    GearProfile { gear_id: GearId::G0, narrow_mode: true,  net_bps: 80,    min_snr_db: -10.0, upshift_snr_db: -99.0, max_chunk_bytes: 48,   max_subframes: 1 },
    // N1 bridge: NARROW_GEAR_LADDER's N1 thresholds (+5.0 / +6.5 dB in 400 Hz) less NARROW_SNR_OFFSET_DB.
    // Wide sessions keep short survival bridge bursts (48 B G0 / 128x2 B N1) so fades recover fast;
    // dedicated 500 Hz narrow sessions use NARROW_GEAR_LADDER's larger multi-subframe bursts below.
    GearProfile { gear_id: GearId::N1, narrow_mode: true,  net_bps: 240,   min_snr_db: -2.8,  upshift_snr_db: -1.3,  max_chunk_bytes: 128,  max_subframes: 2 },
    GearProfile { gear_id: GearId::G1, narrow_mode: false, net_bps: 600,   min_snr_db: -2.0,  upshift_snr_db: 0.0,   max_chunk_bytes: 128,  max_subframes: 2 },
    GearProfile { gear_id: GearId::G2, narrow_mode: false, net_bps: 1800,  min_snr_db: 4.5,   upshift_snr_db: 6.5,   max_chunk_bytes: 256,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G3, narrow_mode: false, net_bps: 3600,  min_snr_db: 10.0,  upshift_snr_db: 12.0,  max_chunk_bytes: 448,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G4, narrow_mode: false, net_bps: 5400,  min_snr_db: 13.2,  upshift_snr_db: 14.6,  max_chunk_bytes: 640,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G5, narrow_mode: false, net_bps: 6750,  min_snr_db: 17.2,  upshift_snr_db: 18.8,  max_chunk_bytes: 832,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G6, narrow_mode: false, net_bps: 9000,  min_snr_db: 21.5,  upshift_snr_db: 23.0,  max_chunk_bytes: 960,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G7, narrow_mode: false, net_bps: 10500, min_snr_db: 24.0,  upshift_snr_db: 25.5,  max_chunk_bytes: 1080, max_subframes: 6 },
];

/// Full 10-rung v0.7 wide ladder (`G0`, `N1`, `G1`, `G1H`, `G2`–`G7`), unlocked automatically when
/// both stations negotiate `FLAG_WIDE_G1H` (`0x01`). `G1H` (2400 Bd QPSK R=1/3, 1,200 bps) bridges
/// the 3x `G1` (600 bps) -> `G2` (1,800 bps) weak-signal gap.
pub const GEAR_LADDER: [GearProfile; 10] = [
    GearProfile { gear_id: GearId::G0,  narrow_mode: true,  net_bps: 80,    min_snr_db: -10.0, upshift_snr_db: -99.0, max_chunk_bytes: 48,   max_subframes: 1 },
    GearProfile { gear_id: GearId::N1,  narrow_mode: true,  net_bps: 240,   min_snr_db: -2.8,  upshift_snr_db: -1.3,  max_chunk_bytes: 128,  max_subframes: 2 },
    GearProfile { gear_id: GearId::G1,  narrow_mode: false, net_bps: 600,   min_snr_db: -2.0,  upshift_snr_db: 0.0,   max_chunk_bytes: 128,  max_subframes: 2 },
    GearProfile { gear_id: GearId::G1H, narrow_mode: false, net_bps: 1200,  min_snr_db: 2.0,   upshift_snr_db: 4.8,   max_chunk_bytes: 192,  max_subframes: 3 },
    GearProfile { gear_id: GearId::G2,  narrow_mode: false, net_bps: 1800,  min_snr_db: 4.5,   upshift_snr_db: 6.5,   max_chunk_bytes: 256,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G3,  narrow_mode: false, net_bps: 3600,  min_snr_db: 10.0,  upshift_snr_db: 12.0,  max_chunk_bytes: 448,  max_subframes: 4 },
    GearProfile { gear_id: GearId::G4,  narrow_mode: false, net_bps: 5400,  min_snr_db: 13.2,  upshift_snr_db: 14.6,  max_chunk_bytes: 640,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G5,  narrow_mode: false, net_bps: 6750,  min_snr_db: 17.2,  upshift_snr_db: 18.8,  max_chunk_bytes: 832,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G6,  narrow_mode: false, net_bps: 9000,  min_snr_db: 21.5,  upshift_snr_db: 23.0,  max_chunk_bytes: 960,  max_subframes: 5 },
    GearProfile { gear_id: GearId::G7,  narrow_mode: false, net_bps: 10500, min_snr_db: 24.0,  upshift_snr_db: 25.5,  max_chunk_bytes: 1080, max_subframes: 6 },
];

/// Legacy 4-rung 500 Hz Narrowband ladder (`G0`, `N1`–`N3`) used when talking to v0.5/v0.6 peers
/// that do not advertise `FLAG_NARROW_V2` (`0x20`).
pub const NARROW_GEAR_LADDER_LEGACY: [GearProfile; 4] = [
    GearProfile { gear_id: GearId::G0, narrow_mode: true, net_bps: 80,  min_snr_db: 0.0,  upshift_snr_db: -99.0, max_chunk_bytes: 96,  max_subframes: 1 },
    GearProfile { gear_id: GearId::N1, narrow_mode: true, net_bps: 240, min_snr_db: 5.0,  upshift_snr_db: 6.5,   max_chunk_bytes: 128, max_subframes: 3 },
    GearProfile { gear_id: GearId::N2, narrow_mode: true, net_bps: 480, min_snr_db: 10.0, upshift_snr_db: 11.5,  max_chunk_bytes: 160, max_subframes: 5 },
    GearProfile { gear_id: GearId::N3, narrow_mode: true, net_bps: 720, min_snr_db: 14.0, upshift_snr_db: 15.5,  max_chunk_bytes: 224, max_subframes: 6 },
];

/// Full 7-rung OHF500 Phase B Narrowband ladder (`G0`, `N0`, `N1`, `N1H`, `N2H`, `N4`, `N5`),
/// unlocked automatically when both stations negotiate `FLAG_NARROW_V2` (`0x20`).
/// Strictly monotonic in both SNR and PHY rate (`80 -> 178 -> 240 -> 450 -> 762 -> 1000 -> 1500 bps`),
/// using higher data duty cycle (`32/16`, `40/16`, `48/16`) on Phase B gears while keeping the
/// 16-symbol Zadoff-Chu UW for fading/Doppler robustness. Every gear stays within `<= 19.4 s`
/// air time (>5.5 s below 25 s PTT watchdog TOT).
pub const NARROW_GEAR_LADDER: [GearProfile; 7] = [
    GearProfile { gear_id: GearId::G0,  narrow_mode: true, net_bps: 80,   min_snr_db: -2.0, upshift_snr_db: -99.0, max_chunk_bytes: 112, max_subframes: 1 },
    GearProfile { gear_id: GearId::N0,  narrow_mode: true, net_bps: 178,  min_snr_db: 1.5,  upshift_snr_db: 2.5,   max_chunk_bytes: 152, max_subframes: 2 },
    GearProfile { gear_id: GearId::N1,  narrow_mode: true, net_bps: 240,  min_snr_db: 4.0,  upshift_snr_db: 5.0,   max_chunk_bytes: 136, max_subframes: 3 },
    GearProfile { gear_id: GearId::N1H, narrow_mode: true, net_bps: 450,  min_snr_db: 6.8,  upshift_snr_db: 7.6,   max_chunk_bytes: 164, max_subframes: 5 },
    GearProfile { gear_id: GearId::N2H, narrow_mode: true, net_bps: 762,  min_snr_db: 11.4, upshift_snr_db: 12.2,  max_chunk_bytes: 240, max_subframes: 6 },
    GearProfile { gear_id: GearId::N4,  narrow_mode: true, net_bps: 1000, min_snr_db: 15.2, upshift_snr_db: 16.0,  max_chunk_bytes: 320, max_subframes: 6 },
    GearProfile { gear_id: GearId::N5,  narrow_mode: true, net_bps: 1500, min_snr_db: 20.5, upshift_snr_db: 21.5,  max_chunk_bytes: 480, max_subframes: 6 },
];

impl GearProfile {
    /// Keep-gear hysteresis floor on proven steady (non-fading AWGN/groundwave) wide channels.
    ///
    /// Calibrated against Empirical-Bayes + joint PRE25/All-UW `ohf-phy` AWGN waterfalls
    /// (`G3 <= 9.5`, `G4 <= 12.0`, `G5 = 15.0`, `G6 <= 19.5`, `G7 = 23.0 dB`) with >= 1 dB margin,
    /// avoiding the +2.5 to +4.0 dB Rayleigh-fading tax baked into `GEAR_LADDER` on flat paths.
    pub fn steady_min_snr_db(self) -> f64 {
        if self.narrow_mode {
            return self.min_snr_db;
        }
        match self.gear_id {
            GearId::G1H => 1.5,
            GearId::G2 => 4.5,
            GearId::G3 => 9.5,
            GearId::G4 => 13.0,
            GearId::G5 => 15.8,
            GearId::G6 => 20.2,
            GearId::G7 => 23.2,
            _ => self.min_snr_db,
        }
    }

    /// Upshift threshold on proven steady (non-fading AWGN/groundwave) wide channels.
    pub fn steady_upshift_snr_db(self) -> f64 {
        if self.narrow_mode {
            return self.upshift_snr_db;
        }
        match self.gear_id {
            GearId::G1H => 3.2,
            GearId::G2 => 5.5,
            GearId::G3 => 10.5,
            GearId::G4 => 13.8,
            GearId::G5 => 16.6,
            GearId::G6 => 21.0,
            GearId::G7 => 24.0,
            _ => self.upshift_snr_db,
        }
    }

    /// Maximum subframes per `DATA_BURST` on proven steady wide links (`~7.8-9.5 s` air time,
    /// `<= 171/255` L1 payload blocks, `< 40%` of the 25 s PTT watchdog). Base `max_subframes`
    /// remains active on fading, recovery, or retry overs for rapid QSB/HARQ agility.
    pub fn steady_max_subframes(self) -> usize {
        if self.narrow_mode {
            return self.max_subframes;
        }
        match self.gear_id {
            GearId::G1 => 4,
            GearId::G1H => 5,
            GearId::G2 => 6,
            GearId::G3 => 8,
            GearId::G4 => 9,
            GearId::G5 => 9,
            GearId::G6 => 10,
            GearId::G7 => 10,
            _ => self.max_subframes,
        }
    }
}

pub fn gear_profile_for_mode(gear: GearId, narrow_session: bool) -> GearProfile {
    match gear {
        GearId::G0 => if narrow_session { NARROW_GEAR_LADDER[0] } else { GEAR_LADDER[0] },
        GearId::G1 => GEAR_LADDER[2],
        GearId::G1H => GEAR_LADDER[3],
        GearId::G2 => GEAR_LADDER[4],
        GearId::G3 => GEAR_LADDER[5],
        GearId::G4 => GEAR_LADDER[6],
        GearId::G5 => GEAR_LADDER[7],
        GearId::G6 => GEAR_LADDER[8],
        GearId::G7 => GEAR_LADDER[9],
        GearId::N0 => NARROW_GEAR_LADDER[1],
        GearId::N1 => if narrow_session { NARROW_GEAR_LADDER[2] } else { GEAR_LADDER[1] },
        GearId::N1H => NARROW_GEAR_LADDER[3],
        GearId::N2 => NARROW_GEAR_LADDER_LEGACY[2],
        GearId::N2H => NARROW_GEAR_LADDER[4],
        GearId::N3 => NARROW_GEAR_LADDER_LEGACY[3],
        GearId::N4 => NARROW_GEAR_LADDER[5],
        GearId::N5 => NARROW_GEAR_LADDER[6],
    }
}

pub fn gear_profile(gear: GearId) -> GearProfile {
    gear_profile_for_mode(gear, false)
}

/// Effective SNR combining UW `snr_db` with a fading-aware post-EQ EVM guard.
///
/// On flat/static channels (`delay_spread_ms < 0.15 ms` and `doppler_coherence >= 0.992`), a
/// `+4.0 dB` EVM allowance accounts for finite-UW estimation and uncoded hard-decision bias at
/// mid-SNR while still capping overdriven PAs at high SNR. On multipath/fading channels
/// (`delay_spread_ms >= 0.15 ms` or `0 < doppler_coherence < 0.992`), MMSE notch inversion
/// depresses post-EQ EVM 5–9 dB below `est_snr_db` even with a clean PA, so a `+9.0 dB` allowance
/// prevents falsely pinning skywave QSOs in lower gears (while `G6`/`G7` enforce explicit EVM floors).
fn effective_acm_snr(
    snr_db: f64,
    evm_db: Option<f64>,
    delay_spread_ms: f64,
    doppler_coherence: f64,
) -> f64 {
    let mut eff_snr = snr_db;
    if let Some(evm) = evm_db {
        if evm < -1.0 {
            let fading_or_mp =
                delay_spread_ms >= 0.15 || (doppler_coherence > 0.0 && doppler_coherence < 0.992);
            let evm_margin = if fading_or_mp { 9.0 } else { 4.0 };
            eff_snr = eff_snr.min(-evm + evm_margin);
        }
    }
    eff_snr
}

/// Recommend best legacy 500 Hz Narrow gear (`G0`, `N1`–`N3`) for a measured SNR/EVM.
pub fn recommend_narrow_gear_for_snr(snr_db: f64, evm_db: Option<f64>) -> GearId {
    recommend_narrow_gear_for_channel_ext(snr_db, evm_db, 0.0, false)
}

/// Recommend best legacy 500 Hz Narrow gear (`G0`, `N1`–`N3`) with multipath-aware EVM allowance.
pub fn recommend_narrow_gear_for_channel(
    snr_db: f64,
    evm_db: Option<f64>,
    delay_spread_ms: f64,
) -> GearId {
    recommend_narrow_gear_for_channel_ext(snr_db, evm_db, delay_spread_ms, false)
}

/// Recommend best 500 Hz Narrow gear (`G0`–`N3` legacy, or full 7-rung `G0`–`N5` when
/// `extended_narrow` is `true` after `FLAG_NARROW_V2` negotiation).
pub fn recommend_narrow_gear_for_channel_ext(
    snr_db: f64,
    evm_db: Option<f64>,
    delay_spread_ms: f64,
    extended_narrow: bool,
) -> GearId {
    let eff_snr = effective_acm_snr(snr_db, evm_db, delay_spread_ms, 1.0);
    let ladder: &[GearProfile] = if extended_narrow {
        &NARROW_GEAR_LADDER
    } else {
        &NARROW_GEAR_LADDER_LEGACY
    };
    let mut best = ladder[0].gear_id;
    for gp in ladder {
        if eff_snr >= gp.upshift_snr_db {
            best = gp.gear_id;
        }
    }
    best
}

/// Closed-loop ACM state machine with asymmetric hysteresis and HARQ feedback.
#[derive(Debug, Clone)]
pub struct AcmController {
    pub narrow_only: bool,
    /// When `true` (after `FLAG_NARROW_V2` negotiation), narrow sessions use the full 7-rung
    /// [`NARROW_GEAR_LADDER`] (`G0`, `N0`, `N1`, `N1H`, `N2H`, `N4`, `N5`).
    /// When `false`, narrow sessions stay strictly on [`NARROW_GEAR_LADDER_LEGACY`] (`G0`, `N1`–`N3`)
    /// for 100% compatibility with v0.5/v0.6 stations.
    pub extended_narrow: bool,
    /// When `true` (after `FLAG_WIDE_G1H` negotiation), wide sessions use the full 10-rung
    /// [`GEAR_LADDER`] including intermediate `G1H` (1,200 bps QPSK R=1/3).
    /// When `false`, wide sessions stay strictly on [`GEAR_LADDER_LEGACY`] (`G0`, `N1`, `G1`–`G7`)
    /// for 100% compatibility with v0.4–v0.6.2 stations.
    pub extended_wide: bool,
    configured_max_gear: GearId,
    pub min_idx: usize,
    pub max_idx: usize,
    pub current_idx: usize,
    pub ewma_alpha: f64,
    pub snr_ewma_db: Option<f64>,
    pub evm_ewma_db: Option<f64>,
    pub consecutive_rv0_acks: u32,
    /// Monotonic streak of clean RV0 ACKs (does not reset on upshift; resets on any `!acked` or
    /// `rv_used >= 1`). Used to distinguish proven steady links from freshly recovered/fading ones.
    pub clean_rv0_streak: u32,
    pub consecutive_failures: u32,
    /// Consecutive clean RV0 ACKs where the peer recommended a gear lower than `current_idx`.
    /// Used in `AcmMode::Ml` so persistent non-SNR impairments (CW QRM, IF filter rolloff,
    /// Doppler flutter, impulsive QRN) proactively step down even when `est_snr_db >= min_snr_db`.
    pub consecutive_lower_recs: u32,
    recent_rx_snrs: [f64; 6],
    recent_rx_snr_len: usize,
    recent_rx_snr_pos: usize,
    last_rx_snr_db: Option<f64>,
    pub mode: AcmMode,
}

impl AcmController {
    pub fn new(
        initial_gear: GearId,
        min_gear: GearId,
        max_gear: GearId,
        allow_narrow_fallback: bool,
        narrow_only: bool,
        ewma_alpha: f64,
    ) -> Self {
        let extended_narrow = narrow_only
            && (initial_gear.is_narrow_v2_ext()
                || min_gear.is_narrow_v2_ext()
                || max_gear.is_narrow_v2_ext());
        let extended_wide = !narrow_only
            && (initial_gear.is_wide_v2_ext()
                || min_gear.is_wide_v2_ext()
                || max_gear.is_wide_v2_ext());
        let ladder: &[GearProfile] = if narrow_only {
            if extended_narrow {
                &NARROW_GEAR_LADDER
            } else {
                &NARROW_GEAR_LADDER_LEGACY
            }
        } else if extended_wide {
            &GEAR_LADDER
        } else {
            &GEAR_LADDER_LEGACY
        };
        let find_idx = |g: GearId| ladder.iter().position(|p| p.gear_id == g);

        let (min_idx, max_idx, current_idx) = if narrow_only {
            let min_i = find_idx(min_gear).unwrap_or(0);
            let max_i = find_idx(max_gear).unwrap_or(ladder.len() - 1);
            let default_init = find_idx(GearId::N1).unwrap_or(1);
            let init_i = find_idx(initial_gear).unwrap_or(default_init);
            (min_i, max_i.max(min_i), init_i.clamp(min_i, max_i.max(min_i)))
        } else {
            let g1_i = find_idx(GearId::G1).unwrap_or(2);
            let g2_i = find_idx(GearId::G2).unwrap_or(3);
            let raw_min = find_idx(min_gear).unwrap_or(0);
            let min_i = if allow_narrow_fallback {
                raw_min
            } else {
                raw_min.max(g1_i)
            };
            let max_i = find_idx(max_gear).unwrap_or(ladder.len() - 1).max(min_i);
            let init_i = find_idx(initial_gear).unwrap_or(g2_i).clamp(min_i, max_i);
            (min_i, max_i, init_i)
        };

        Self {
            narrow_only,
            extended_narrow,
            extended_wide,
            configured_max_gear: max_gear,
            min_idx,
            max_idx,
            current_idx,
            ewma_alpha,
            snr_ewma_db: None,
            evm_ewma_db: None,
            consecutive_rv0_acks: 0,
            clean_rv0_streak: 0,
            consecutive_failures: 0,
            consecutive_lower_recs: 0,
            recent_rx_snrs: [0.0; 6],
            recent_rx_snr_len: 0,
            recent_rx_snr_pos: 0,
            last_rx_snr_db: None,
            mode: AcmMode::Classic,
        }
    }

    pub fn with_mode(mut self, mode: AcmMode) -> Self {
        self.mode = mode;
        self
    }

    /// Switch a `narrow_only` controller between legacy 4-rung (`G0`, `N1`–`N3`) and Phase B
    /// 7-rung (`G0`..`N5`) ladders while preserving the active gear and explicit floor/ceiling.
    pub fn set_extended_narrow(&mut self, enabled: bool) {
        if !self.narrow_only || self.extended_narrow == enabled {
            return;
        }
        let old_ladder = self.ladder();
        let cur_g = old_ladder[self.current_idx].gear_id;
        let min_g = old_ladder[self.min_idx].gear_id;
        let uncapped_narrow_top = matches!(self.configured_max_gear, GearId::N3 | GearId::N5 | GearId::G7);

        self.extended_narrow = enabled;
        let new_ladder = self.ladder();
        let find_or_below = |g: GearId| -> usize {
            if let Some(i) = new_ladder.iter().position(|p| p.gear_id == g) {
                return i;
            }
            // Map by robustness, not net_bps: net_bps is not ordered by SNR across the two
            // ladders (N2H 762 bps @ 11.4 dB would otherwise land on N3 720 bps @ 14.0 dB).
            let target_snr = gear_profile_for_mode(g, true).min_snr_db;
            new_ladder
                .iter()
                .rposition(|p| p.min_snr_db <= target_snr)
                .unwrap_or(0)
        };
        self.min_idx = find_or_below(min_g);
        self.max_idx = if uncapped_narrow_top {
            new_ladder.len() - 1
        } else {
            find_or_below(self.configured_max_gear).max(self.min_idx)
        };
        self.current_idx = find_or_below(cur_g).clamp(self.min_idx, self.max_idx);
    }

    /// Switch a wide controller between legacy 9-rung (`G0`, `N1`, `G1`–`G7`) and v0.7 10-rung
    /// (`G0`, `N1`, `G1`, `G1H`, `G2`–`G7`) ladders while preserving active gear and bounds.
    pub fn set_extended_wide(&mut self, enabled: bool) {
        if self.narrow_only || self.extended_wide == enabled {
            return;
        }
        let old_ladder = self.ladder();
        let cur_g = old_ladder[self.current_idx].gear_id;
        let min_g = old_ladder[self.min_idx].gear_id;

        self.extended_wide = enabled;
        let new_ladder = self.ladder();
        let find_or_below = |g: GearId| -> usize {
            if let Some(i) = new_ladder.iter().position(|p| p.gear_id == g) {
                return i;
            }
            let target_snr = gear_profile_for_mode(g, false).min_snr_db;
            new_ladder
                .iter()
                .rposition(|p| p.min_snr_db <= target_snr)
                .unwrap_or(0)
        };
        self.min_idx = find_or_below(min_g);
        self.max_idx = find_or_below(self.configured_max_gear).max(self.min_idx);
        self.current_idx = find_or_below(cur_g).clamp(self.min_idx, self.max_idx);
    }

    pub fn ladder(&self) -> &'static [GearProfile] {
        if self.narrow_only {
            if self.extended_narrow {
                &NARROW_GEAR_LADDER
            } else {
                &NARROW_GEAR_LADDER_LEGACY
            }
        } else if self.extended_wide {
            &GEAR_LADDER
        } else {
            &GEAR_LADDER_LEGACY
        }
    }

    /// Ladder indices in `[min_idx, max_idx]` that a run of lost bursts steps down through: the
    /// whole range on the narrow ladder; on the wide ladder everything but the N1 bridge, which
    /// is entered only on measured SNR / the peer's recommendation.
    fn loss_rungs(&self) -> Vec<usize> {
        let ladder = self.ladder();
        (self.min_idx..=self.max_idx.max(self.min_idx))
            .filter(|&i| self.narrow_only || ladder[i].gear_id != GearId::N1 || i == self.min_idx)
            .collect()
    }

    pub fn index_of(&self, gear: GearId) -> Option<usize> {
        self.ladder().iter().position(|p| p.gear_id == gear)
    }

    pub fn current_gear(&self) -> GearProfile {
        self.ladder()[self.current_idx]
    }

    pub fn set_gear(&mut self, gear: GearId) -> bool {
        if let Some(idx) = self.index_of(gear) {
            self.current_idx = idx.clamp(self.min_idx, self.max_idx);
            true
        } else {
            false
        }
    }

    pub fn reset_to(&mut self, gear: GearId) {
        self.set_gear(gear);
        self.snr_ewma_db = None;
        self.evm_ewma_db = None;
        self.consecutive_rv0_acks = 0;
        self.clean_rv0_streak = 0;
        self.consecutive_failures = 0;
        self.consecutive_lower_recs = 0;
        self.recent_rx_snr_len = 0;
        self.recent_rx_snr_pos = 0;
        self.last_rx_snr_db = None;
    }

    /// Standard deviation (dB) of recent outbound peer-reported SNR values (when >= 2 samples).
    pub fn outbound_snr_std(&self) -> Option<f64> {
        if self.recent_rx_snr_len < 2 {
            return None;
        }
        let n = self.recent_rx_snr_len as f64;
        let mean: f64 = self.recent_rx_snrs[..self.recent_rx_snr_len].iter().sum::<f64>() / n;
        let var: f64 = self.recent_rx_snrs[..self.recent_rx_snr_len]
            .iter()
            .map(|&v| {
                let d = v - mean;
                d * d
            })
            .sum::<f64>()
            / n;
        Some(var.sqrt())
    }

    /// True when the sender's own outbound telemetry indicates a clean, low-volatility wide link
    /// (AWGN / groundwave rather than Rayleigh fading or PA clipping).
    pub fn is_outbound_steady(&self) -> bool {
        if self.narrow_only || self.clean_rv0_streak == 0 {
            return false;
        }
        let Some(snr) = self.snr_ewma_db else {
            return false;
        };
        // Low-SNR BPSK (G1, snr <= 5 dB): uncoded hard-decision EVM saturates near 0 dB (and
        // packs as 0/None in compact binary SACKs), so verify steady AWGN via >= 2 low-volatility
        // SNR samples (`std <= 1.25 dB`).
        if snr <= 5.0 {
            if self.recent_rx_snr_len < 2 {
                return false;
            }
            if let Some(evm) = self.evm_ewma_db {
                if !evm.is_finite() || evm > 1.0 {
                    return false;
                }
            }
            return self.outbound_snr_std().is_some_and(|std| std <= 1.25);
        }
        let Some(evm) = self.evm_ewma_db else {
            return false;
        };
        if !evm.is_finite() || evm >= -1.0 || (snr + evm) > 2.2 {
            return false;
        }
        if self.recent_rx_snr_len < 2 && (snr + evm) > 1.2 {
            return false;
        }
        self.outbound_snr_std().is_none_or(|std| std <= 1.25)
    }

    /// Adaptive `DATA_BURST` subframe cap for the current gear: uses compact base `max_subframes`
    /// on recovery/retry overs, scales up modestly (+1/+2) on proven clean fading overs to reduce
    /// half-duplex turnaround overhead while preserving partial-burst salvage, and expands to
    /// `steady_max_subframes()` on proven steady wide links.
    pub fn effective_max_subframes(&self, has_retries: bool) -> usize {
        let gp = self.current_gear();
        if self.narrow_only || has_retries {
            return gp.max_subframes;
        }
        if self.is_outbound_steady() {
            if self
                .snr_ewma_db
                .is_some_and(|s| s < gp.steady_min_snr_db() + 0.5)
            {
                return gp.max_subframes;
            }
            let steady = gp.steady_max_subframes();
            return if self.clean_rv0_streak == 1 {
                steady.min(gp.max_subframes + 3)
            } else {
                steady
            };
        }
        // Proven-clean fading wide link: expand burst modestly (+1 after 1 clean RV0, +2 after 2+
        // clean RV0s on G3..G5) when EWMA SNR clears the gear's fading floor with headroom.
        if self.clean_rv0_streak >= 1
            && self.snr_ewma_db.is_some_and(|s| s >= gp.min_snr_db + 1.0)
        {
            let fading_cap = match gp.gear_id {
                GearId::G2 => gp.max_subframes + 1,
                GearId::G3 | GearId::G4 | GearId::G5 => gp.max_subframes + 2,
                _ => gp.max_subframes,
            };
            return if self.clean_rv0_streak == 1 {
                fading_cap.min(gp.max_subframes + 1)
            } else {
                fading_cap
            };
        }
        gp.max_subframes
    }

    /// Compute receiver-side recommended TX gear given measured link SNR & EVM.
    pub fn recommend_gear_for_snr(&self, snr_db: f64, evm_db: Option<f64>) -> GearId {
        self.recommend_gear_for_channel(snr_db, evm_db, 0.0, 1.0)
    }

    /// Compute receiver-side recommended TX gear given SNR, EVM, RMS delay spread (ms),
    /// and adjacent-UW Doppler coherence `[0.0..1.0]`.
    pub fn recommend_gear_for_channel(
        &self,
        snr_db: f64,
        evm_db: Option<f64>,
        delay_spread_ms: f64,
        doppler_coherence: f64,
    ) -> GearId {
        self.recommend_gear_for_channel_steady(
            snr_db,
            evm_db,
            delay_spread_ms,
            doppler_coherence,
            false,
        )
    }

    /// Compute receiver-side recommended TX gear, optionally applying calibrated steady-channel
    /// wide thresholds when the receiver's 4-gate classifier proves a flat/groundwave channel.
    pub fn recommend_gear_for_channel_steady(
        &self,
        snr_db: f64,
        evm_db: Option<f64>,
        delay_spread_ms: f64,
        doppler_coherence: f64,
        steady_channel: bool,
    ) -> GearId {
        let eff_snr = effective_acm_snr(snr_db, evm_db, delay_spread_ms, doppler_coherence);
        let use_steady = steady_channel && !self.narrow_only;
        let ladder = self.ladder();
        let mut best = self.min_idx;
        for (idx, gp) in ladder
            .iter()
            .enumerate()
            .take(self.max_idx + 1)
            .skip(self.min_idx)
        {
            let thresh = if use_steady {
                gp.steady_upshift_snr_db()
            } else {
                gp.upshift_snr_db
            };
            if eff_snr >= thresh {
                // High-order 32/64/128-APSK (G6/G7) are sensitive to TX PA/ALC peak compression
                // even when filter group delay exceeds 0.15 ms (which unlocks the +7.5 dB multipath
                // margin on G0..G5): require strong post-EQ EVM before unlocking G6/G7 (#135).
                let evm_floor = if use_steady {
                    match gp.gear_id {
                        GearId::G6 => 21.0,
                        GearId::G7 => 23.8,
                        _ => gp.min_snr_db,
                    }
                } else {
                    gp.min_snr_db
                };
                if matches!(gp.gear_id, GearId::G6 | GearId::G7)
                    && evm_db.is_some_and(|e| e < -1.0 && -e < evm_floor)
                {
                    continue;
                }
                best = idx;
            }
        }
        // Doppler coherence ceiling on wide gears: with 4-tap Wiener CIR + mid-block MAP DD-CIR +
        // BICM-ID, high-SNR 6 Hz Auroral links (`coh in 0.50..0.85`, `eff_snr >= 13.5`) sustain G3;
        // extreme flutter (`coh < 0.50`) or weaker Auroral links stay safely at G2.
        if !self.narrow_only && snr_db >= 8.0 && doppler_coherence > 0.0 {
            let dop_cap = if doppler_coherence < 0.50 {
                self.index_of(GearId::G2).unwrap_or(self.max_idx)
            } else if doppler_coherence < 0.85 {
                if eff_snr >= 13.5 && snr_db >= 14.0 {
                    self.index_of(GearId::G3).unwrap_or(self.max_idx)
                } else {
                    self.index_of(GearId::G2).unwrap_or(self.max_idx)
                }
            } else if doppler_coherence < 0.935 {
                self.index_of(GearId::G3).unwrap_or(self.max_idx)
            } else {
                self.max_idx
            };
            best = best.min(dop_cap.clamp(self.min_idx, self.max_idx));
        }
        ladder[best].gear_id
    }

    /// Apply initial `CONN_ACK` feedback from the responder on session establishment.
    ///
    /// Replaces the legacy double-tick in `handle_conn_ack`: on clean high-confidence wide links
    /// (`snr + evm <= 2.5` or `target <= G5` with `>= +1.0 dB` headroom), jumps directly to the
    /// responder's recommended gear (capping a single `G1`-probe jump at `G6` unless `-evm >= 24.5`
    /// and `snr >= 25.5` so marginally clipped PAs never fail burst #1 on `G7`). On fading or
    /// marginal handshakes, keeps the conservative `+1`/`+2` ramp.
    pub fn apply_conn_ack_feedback(
        &mut self,
        rx_snr_db: Option<f64>,
        rx_evm_db: Option<f64>,
        peer_recommended_gear: Option<GearId>,
    ) -> GearId {
        if self.narrow_only {
            return self.update_from_feedback(rx_snr_db, rx_evm_db, peer_recommended_gear, true, 0);
        }
        let was_initial = self.snr_ewma_db.is_none();
        let start_idx = self.current_idx;
        let g = self.update_from_feedback(rx_snr_db, rx_evm_db, peer_recommended_gear, true, 0);
        if !was_initial {
            return g;
        }
        let Some(rec_g) = peer_recommended_gear else {
            return g;
        };
        let Some(mut target_idx) = self.index_of(rec_g) else {
            return g;
        };
        target_idx = target_idx.clamp(self.min_idx, self.max_idx);
        if target_idx <= self.current_idx {
            return self.current_gear().gear_id;
        }
        let ladder = self.ladder();
        let clean_evm = rx_snr_db.is_some()
            && rx_evm_db.is_some_and(|e| e.is_finite() && e < -1.0 && (rx_snr_db.unwrap() + e) <= 2.5);
        let g5_idx = self.index_of(GearId::G5).unwrap_or(self.max_idx);
        let g6_idx = self.index_of(GearId::G6).unwrap_or(self.max_idx);
        let g7_idx = self.index_of(GearId::G7).unwrap_or(self.max_idx);
        let strong_mid_margin = if rx_evm_db.is_some() { 1.5 } else { 0.0 };
        let strong_mid = target_idx <= g5_idx
            && rx_snr_db.is_some_and(|s| s >= ladder[target_idx].upshift_snr_db + strong_mid_margin);
        if clean_evm || strong_mid {
            // `CONNECT` was transmitted at low-PAPR G1; guard direct jumps to high-PAPR 64/128-APSK
            // when post-EQ EVM does not confirm PA linearity headroom.
            if target_idx == g7_idx {
                let g7_proven = rx_snr_db.is_some_and(|s| s >= 25.5)
                    && rx_evm_db.is_some_and(|e| e <= -24.5);
                if !g7_proven {
                    target_idx = g6_idx.min(self.max_idx);
                }
            }
            if target_idx == g6_idx {
                let g6_proven = rx_evm_db.is_some_and(|e| e <= -18.5);
                if !g6_proven {
                    target_idx = g5_idx.min(self.max_idx);
                }
            }
            self.current_idx = target_idx.max(self.current_idx);
            self.consecutive_rv0_acks = 0;
        } else {
            // Fading or marginal CONN_ACK: keep conservative +1/+2 ramp relative to start_idx
            // (so survival-floor initialization never stacks +1/+2 on top of fast_survival_escape).
            let big_headroom = target_idx >= start_idx + 2
                && self.snr_ewma_db.is_some_and(|s| {
                    start_idx + 2 < ladder.len()
                        && s >= ladder[start_idx + 2].upshift_snr_db + 2.0
                });
            let step = if big_headroom { 2 } else { 1 };
            self.current_idx = (start_idx + step).min(target_idx).max(self.current_idx);
            self.consecutive_rv0_acks = 0;
        }
        self.current_gear().gear_id
    }

    /// Observe reverse-path SNR/EVM telemetry from a peer NACK of our own control `SACK`
    /// (`sack_reverse` with `ok=false`) without penalizing `consecutive_failures` or dropping
    /// the outbound `DATA` gear straight toward `G0`.
    pub fn observe_reverse_channel(&mut self, rx_snr_db: Option<f64>, rx_evm_db: Option<f64>) {
        if let Some(snr) = rx_snr_db {
            if snr.is_finite() {
                self.recent_rx_snrs[self.recent_rx_snr_pos] = snr;
                self.recent_rx_snr_pos = (self.recent_rx_snr_pos + 1) % self.recent_rx_snrs.len();
                self.recent_rx_snr_len = (self.recent_rx_snr_len + 1).min(self.recent_rx_snrs.len());
                self.last_rx_snr_db = Some(snr);
                self.snr_ewma_db = Some(match self.snr_ewma_db {
                    None => snr,
                    Some(prev) => {
                        let alpha = if snr <= prev - 4.0 {
                            0.65
                        } else {
                            self.ewma_alpha
                        };
                        (1.0 - alpha) * prev + alpha * snr
                    }
                });
            }
        }
        if let Some(evm) = rx_evm_db {
            if evm.is_finite() && evm < 0.0 {
                self.evm_ewma_db = Some(match self.evm_ewma_db {
                    None => evm,
                    Some(prev) => (1.0 - self.ewma_alpha) * prev + self.ewma_alpha * evm,
                });
            }
        }
    }

    /// Update local TX gear from peer SACK/NACK telemetry and HARQ outcome.
    pub fn update_from_feedback(
        &mut self,
        rx_snr_db: Option<f64>,
        rx_evm_db: Option<f64>,
        peer_recommended_gear: Option<GearId>,
        acked: bool,
        rv_used: u8,
    ) -> GearId {
        let is_initial_feedback = self.snr_ewma_db.is_none();
        let prev_inst_snr = self.last_rx_snr_db;
        if let Some(snr) = rx_snr_db {
            if snr.is_finite() {
                self.recent_rx_snrs[self.recent_rx_snr_pos] = snr;
                self.recent_rx_snr_pos = (self.recent_rx_snr_pos + 1) % self.recent_rx_snrs.len();
                self.recent_rx_snr_len = (self.recent_rx_snr_len + 1).min(self.recent_rx_snrs.len());
                self.last_rx_snr_db = Some(snr);
            }
            self.snr_ewma_db = Some(match self.snr_ewma_db {
                None => snr,
                Some(prev) => {
                    // Track sudden QSB swings (>= 4 dB in either direction) faster so faded history
                    // neither delays post-trough recovery nor masks a fast falling flank.
                    let fast_up = acked && rv_used == 0 && snr >= prev + 4.0;
                    let fast_down = snr <= prev - 4.0;
                    let alpha = if fast_up || fast_down {
                        0.65
                    } else {
                        self.ewma_alpha
                    };
                    (1.0 - alpha) * prev + alpha * snr
                }
            });
        }
        if let Some(evm) = rx_evm_db {
            if evm < 0.0 {
                self.evm_ewma_db = Some(match self.evm_ewma_db {
                    None => evm,
                    Some(prev) => (1.0 - self.ewma_alpha) * prev + self.ewma_alpha * evm,
                });
            }
        }

        if !acked {
            self.consecutive_rv0_acks = 0;
            self.clean_rv0_streak = 0;
            self.consecutive_lower_recs = 0;
            self.consecutive_failures += 1;
            // Step down over the loss rungs (on the wide ladder these skip the N1 bridge, so a lost
            // burst at G2 lands on G1, not narrow N1): 1st failure 1 rung (2 from 3+ above the
            // floor), 2nd failure to at most the first rung above the floor (G1), then the floor.
            let rungs = self.loss_rungs();
            let k = rungs
                .iter()
                .rposition(|&i| i <= self.current_idx)
                .unwrap_or(0);
            let on_rung = rungs.get(k) == Some(&self.current_idx);
            let new_k = if !on_rung {
                // Between rungs (wide-ladder N1): the next rung down.
                k
            } else if self.consecutive_failures == 1 {
                k.saturating_sub(if k >= 3 { 2 } else { 1 })
            } else if self.consecutive_failures == 2 && k > 1 {
                (k - 1).min(1)
            } else {
                0
            };
            self.current_idx = rungs.get(new_k).copied().unwrap_or(self.min_idx);
            return self.current_gear().gear_id;
        }

        self.consecutive_failures = 0;
        if rv_used >= 2 {
            self.consecutive_rv0_acks = 0;
            self.clean_rv0_streak = 0;
            self.consecutive_lower_recs = 0;
            self.current_idx = self.current_idx.saturating_sub(1).max(self.min_idx);
            return self.current_gear().gear_id;
        }
        if rv_used == 1 {
            self.consecutive_rv0_acks = 0;
            self.clean_rv0_streak = 0;
            self.consecutive_lower_recs = 0;
            // If RV1 needed repair AND the peer recommends a lower gear because SNR is clearly
            // below the gear's floor or a hard PA/EVM ceiling is hit, step down 1 gear instead
            // of repeating RV1 on the failing gear.
            if let (Some(peer_g), Some(snr)) = (peer_recommended_gear, rx_snr_db) {
                if let Some(p_idx) = self.index_of(peer_g) {
                    let cur_min = self.ladder()[self.current_idx].min_snr_db;
                    let below_floor = snr < cur_min - 1.0;
                    let pa_capped = rx_evm_db.is_some_and(|evm| {
                        evm.is_finite() && evm < -1.0 && -evm < cur_min + 1.5 && (snr + evm) > 4.0
                    });
                    if p_idx < self.current_idx && (below_floor || pa_capped) {
                        self.current_idx = self.current_idx.saturating_sub(1).max(self.min_idx);
                    }
                }
            }
            return self.current_gear().gear_id;
        }

        self.consecutive_rv0_acks += 1;
        self.clean_rv0_streak = self.clean_rv0_streak.saturating_add(1);

        let mut target_idx = self.current_idx;
        if let Some(peer_g) = peer_recommended_gear {
            if let Some(idx) = self.index_of(peer_g) {
                target_idx = idx;
            }
        } else if let Some(snr_e) = self.snr_ewma_db {
            let rec = self.recommend_gear_for_snr(snr_e, self.evm_ewma_db);
            if let Some(idx) = self.index_of(rec) {
                target_idx = idx;
            }
        }
        target_idx = target_idx.clamp(self.min_idx, self.max_idx);

        if target_idx < self.current_idx {
            self.consecutive_lower_recs += 1;
            let ladder = self.ladder();
            let cur_min_snr = if self.is_outbound_steady() {
                ladder[self.current_idx].steady_min_snr_db()
            } else {
                ladder[self.current_idx].min_snr_db
            };
            // Always obey the peer's initial recommendation (e.g. CONN_ACK before the default
            // gear has ever been proven), any deep drop (>= 2 gears), or smoothed SNR falling
            // below the current gear's hysteresis floor (`min_snr_db`). A 1-gear dip inside
            // `[min_snr_db, upshift_snr_db)` on a subsequent clean RV0 ACK holds steady so
            // normal fading/estimation jitter does not ping-pong a proven working gear.
            // In active ML mode, also obey proactive receiver-side drops when instantaneous SNR
            // falls below `cur_min_snr`, post-EQ EVM is degraded (e.g. PA clipping / multipath),
            // or the GBDT persistently recommends a lower gear for 2 consecutive clean ACKs
            // (catching non-SNR impairments like CW QRM, narrow IF rolloff, or Doppler flutter).
            let ml_active = self.mode == AcmMode::Ml;
            let deep_drop = self.current_idx.saturating_sub(target_idx) >= 2;
            let below_hysteresis_floor = self.snr_ewma_db.is_none_or(|s| s < cur_min_snr);
            // Only flag EVM degradation when post-EQ EVM breaches the gear's SNR floor directly
            // (`-e < cur_min_snr`) or diverges significantly from SNR (`snr + evm > 3.5`, e.g.
            // PA/ALC clipping or severe multipath distortion), preserving clean AWGN hysteresis.
            let evm_degraded = rx_evm_db
                .filter(|e| e.is_finite() && *e < -1.0)
                .is_some_and(|e| {
                    -e < cur_min_snr
                        || (rx_snr_db.is_some_and(|s| (s + e) > 3.5) && -e < cur_min_snr + 4.5)
                });
            let ml_proactive_drop = ml_active
                && (rx_snr_db.is_some_and(|s| s < cur_min_snr)
                    || evm_degraded
                    || self.consecutive_lower_recs >= 2);
            // Classic falling-flank QSB & persistent EVM-floor downshift:
            // - On a sharp falling QSB flank (`snr <= prev - 3.0 dB` nearing gear floor), step
            //   down proactively before the next burst fails into the trough.
            // - On persistent EVM degradation (2+ lower recs with `-evm < cur_min + 2.0`), step down.
            let falling_flank_drop = !self.narrow_only
                && rx_snr_db.is_some_and(|s| {
                    prev_inst_snr.is_some_and(|p| s <= p - 3.0) && s < cur_min_snr + 1.5
                });
            let persistent_evm_drop = self.consecutive_lower_recs >= 2
                && rx_evm_db
                    .filter(|e| e.is_finite() && *e < -1.0)
                    .is_some_and(|e| -e < cur_min_snr + 2.0);
            if is_initial_feedback
                || deep_drop
                || below_hysteresis_floor
                || ml_proactive_drop
                || falling_flank_drop
                || persistent_evm_drop
            {
                self.current_idx = target_idx;
                self.consecutive_lower_recs = 0;
            }
            self.consecutive_rv0_acks = 0;
        } else if target_idx > self.current_idx {
            self.consecutive_lower_recs = 0;
            let ml_active = self.mode == AcmMode::Ml;
            let ladder = self.ladder();
            let survival_floor = if self.narrow_only {
                self.current_idx == 0
            } else {
                matches!(
                    ladder[self.current_idx].gear_id,
                    GearId::G0 | GearId::N1 | GearId::G1
                )
            };
            if ml_active {
                // In ML mode, receiver-side GBDT recommendations already embed EWMA, trend,
                // volatility, Doppler, multipath, PA distortion, QRN, and CW-QRM margins.
                if is_initial_feedback && rx_snr_db.is_some() && self.narrow_only {
                    // Narrow initial handshake (CONNECT/CONN_ACK): jump directly to the peer's
                    // calibrated recommendation (guarding high-PAPR 32/64-APSK N4/N5 unless
                    // low-PAPR CONNECT EVM proves linear headroom). Wide CONNECT handshakes
                    // use `apply_conn_ack_feedback` so fading/echo/CW paths keep the +1/+2 ramp
                    // while clean flat paths jump directly to G6/G7.
                    let mut init_idx = target_idx;
                    if self.extended_narrow {
                        let n2h_idx = self.index_of(GearId::N2H).unwrap_or(init_idx);
                        let high_apsk_ok = rx_snr_db.is_some_and(|s| {
                            rx_evm_db.is_some_and(|e| e.is_finite() && e <= -18.0 && (s + e) <= 3.0)
                        });
                        if init_idx > n2h_idx && !high_apsk_ok {
                            init_idx = n2h_idx.max(self.current_idx);
                        }
                    }
                    self.current_idx = init_idx.max(self.current_idx);
                    self.consecutive_rv0_acks = 0;
                } else if !self.narrow_only
                    && ladder[self.current_idx].gear_id == GearId::G0
                    && self.index_of(GearId::G1).is_some_and(|gi| target_idx >= gi)
                    && self.consecutive_rv0_acks >= 1
                    && rx_snr_db.is_some_and(|s| s >= 0.0)
                {
                    // Mirror Classic `g0_skip_n1`: when wide SNR >= 0 dB and peer recommends G1+,
                    // jump straight G0 -> G1 instead of stepping into narrow N1.
                    self.current_idx = self.index_of(GearId::G1).unwrap().min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if !is_initial_feedback && survival_floor && self.consecutive_rv0_acks == 1 {
                    let step = if target_idx >= self.current_idx + 2
                        && rx_snr_db.is_some_and(|s| {
                            self.current_idx + 2 < ladder.len()
                                && s >= ladder[self.current_idx + 2].upshift_snr_db + 1.0
                        }) {
                        2
                    } else {
                        1
                    };
                    self.current_idx = (self.current_idx + step).min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if !is_initial_feedback && self.consecutive_rv0_acks >= 1 {
                    let steady = self.is_outbound_steady();
                    let next_up = |i: usize| {
                        if steady {
                            ladder[i].steady_upshift_snr_db()
                        } else {
                            ladder[i].upshift_snr_db
                        }
                    };
                    let jump2 = target_idx >= self.current_idx + 2
                        && rx_snr_db.is_some_and(|s| {
                            self.current_idx + 2 < ladder.len()
                                && s >= next_up(self.current_idx + 2) + 1.0
                        });
                    let step1_confident = self.consecutive_rv0_acks >= 2
                        || self.snr_ewma_db.is_some_and(|s| {
                            self.current_idx + 1 < ladder.len()
                                && s >= next_up(self.current_idx + 1) + 0.5
                        });
                    if jump2 {
                        self.current_idx = (self.current_idx + 2).min(target_idx);
                        self.consecutive_rv0_acks = 0;
                    } else if step1_confident {
                        self.current_idx = (self.current_idx + 1).min(target_idx);
                        self.consecutive_rv0_acks = 0;
                    }
                }
            } else if self.narrow_only {
                // Narrow 500 Hz overs are 15-20 s long (~3x wider than 2.8 kHz overs), so waiting
                // 2 full bursts (~36 s) to step up wastes half a short QSO. Jump directly on
                // initial CONN_ACK when an outbound SNR measurement is present and clears target
                // by >= +1.5 dB (inbound-only `handle_connect` calls pass `rx_snr_db = None` and
                // must never upshift), and step up after 1 clean RV0 ACK when EWMA SNR clears the
                // next rung by >= +1.5 dB.
                if is_initial_feedback && rx_snr_db.is_some() {
                    if self.extended_narrow {
                        // Phase B 7-rung narrow ladder has fine ~2-4 dB steps; jump directly on
                        // CONN_ACK up to N2H, and only jump straight to 32/64-APSK (N4/N5) when
                        // low-PAPR CONNECT EVM proves linear flat headroom (avoids burst #1 RV1).
                        let n2h_idx = self.index_of(GearId::N2H).unwrap_or(target_idx);
                        let high_apsk_ok = rx_snr_db.is_some_and(|s| {
                            rx_evm_db.is_some_and(|e| e.is_finite() && e <= -18.0 && (s + e) <= 3.0)
                        });
                        self.current_idx = if target_idx > n2h_idx && !high_apsk_ok {
                            n2h_idx.max(self.current_idx)
                        } else {
                            target_idx
                        };
                    } else {
                        let jump_all =
                            rx_snr_db.is_some_and(|s| s >= ladder[target_idx].upshift_snr_db + 1.5);
                        self.current_idx = if jump_all {
                            target_idx
                        } else {
                            (self.current_idx + 1).min(target_idx)
                        };
                    }
                    self.consecutive_rv0_acks = 0;
                } else if !is_initial_feedback {
                    let margin2 = if self.extended_narrow { 0.8 } else { 2.0 };
                    let margin1 = if self.extended_narrow { 0.5 } else { 1.5 };
                    let jump2 = target_idx >= self.current_idx + 2
                        && self.snr_ewma_db.is_some_and(|s| {
                            self.current_idx + 2 < ladder.len()
                                && s >= ladder[self.current_idx + 2].upshift_snr_db + margin2
                        });
                    let next_up = ladder.get(self.current_idx + 1).map(|g| g.upshift_snr_db);
                    let peer_confirmed_step1 = self.extended_narrow
                        && self.consecutive_rv0_acks >= 1
                        && peer_recommended_gear.is_some()
                        && next_up.is_some_and(|u| rx_snr_db.is_some_and(|s| s >= u));
                    let step1_fast = self.consecutive_rv0_acks >= 1
                        && (peer_confirmed_step1
                            || next_up.is_some_and(|u| {
                                self.snr_ewma_db.is_some_and(|s| s >= u + margin1)
                            }));
                    if jump2 {
                        self.current_idx = (self.current_idx + 2).min(target_idx);
                        self.consecutive_rv0_acks = 0;
                    } else if step1_fast || self.consecutive_rv0_acks >= 2 {
                        self.current_idx = (self.current_idx + 1).min(target_idx);
                        self.consecutive_rv0_acks = 0;
                    }
                }
            } else {
                // Weak-signal G0 fast recovery:
                // - When wide SNR >= 0 dB and peer recommends G1+, jump straight G0 -> G1 (skip N1).
                // - When narrow SNR >= +5 dB (-2.8 dB wide) and peer recommends N1+, step G0 -> N1
                //   in 1 ACK instead of burning a second 14 s G0 burst.
                let g1_idx = self.index_of(GearId::G1);
                let n1_idx = self.index_of(GearId::N1);
                let g0_skip_n1 = ladder[self.current_idx].gear_id == GearId::G0
                    && g1_idx.is_some_and(|gi| target_idx >= gi)
                    && self.consecutive_rv0_acks >= 1
                    && rx_snr_db.is_some_and(|s| s >= 0.0);
                let g0_fast_n1 = !is_initial_feedback
                    && ladder[self.current_idx].gear_id == GearId::G0
                    && n1_idx.is_some_and(|ni| target_idx >= ni)
                    && self.consecutive_rv0_acks >= 1
                    && rx_snr_db.is_some_and(|s| s >= -2.8);
                let fast_survival_escape = survival_floor
                    && self.consecutive_rv0_acks == 1
                    && target_idx >= self.current_idx + 2
                    && rx_snr_db.is_some_and(|s| {
                        self.current_idx + 1 < ladder.len()
                            && s >= ladder[self.current_idx + 1].upshift_snr_db + 3.0
                    });
                let steady_fast_step = !is_initial_feedback
                    && self.clean_rv0_streak >= 2
                    && self.is_outbound_steady()
                    && self.consecutive_rv0_acks >= 1
                    && self.snr_ewma_db.is_some_and(|s| {
                        self.current_idx + 1 < ladder.len()
                            && s >= ladder[self.current_idx + 1].steady_upshift_snr_db() + 0.8
                    });
                // Rising QSB crest (`snr >= prev + 2.5 dB`) or sustained clean fading streak (`>= 3`
                // consecutive RV0 ACKs) with solid headroom climbs in 1 ACK instead of missing the crest.
                let next_fading_up = ladder.get(self.current_idx + 1).map(|g| g.upshift_snr_db);
                let rising_qsb_step = !is_initial_feedback
                    && self.consecutive_rv0_acks >= 1
                    && next_fading_up.is_some_and(|u| {
                        rx_snr_db.is_some_and(|s| {
                            prev_inst_snr.is_some_and(|p| s >= p + 2.5) && s >= u + 0.5
                        })
                    });
                let proven_fading_step = !is_initial_feedback
                    && self.consecutive_rv0_acks >= 1
                    && next_fading_up.is_some_and(|u| {
                        let sustained = self.clean_rv0_streak >= 3
                            && self.snr_ewma_db.is_some_and(|se| se >= u + 0.8)
                            && rx_snr_db.is_some_and(|s| s >= u + 0.5);
                        // Post-fade fast escape from an artificially low gear (e.g. G2 after a
                        // deep QSB trough when EWMA SNR is already >= +3.5 dB above next rung
                        // and peer recommends >= +2 gears higher).
                        let strong_post_fade = self.clean_rv0_streak == 1
                            && target_idx >= self.current_idx + 2
                            && self.snr_ewma_db.is_some_and(|se| se >= u + 3.5)
                            && rx_snr_db.is_some_and(|s| s >= u + 3.0);
                        sustained || strong_post_fade
                    });
                if g0_skip_n1 {
                    self.current_idx = g1_idx.unwrap().min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if g0_fast_n1 {
                    self.current_idx = n1_idx.unwrap().min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if fast_survival_escape {
                    self.current_idx = (self.current_idx + 1).min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if steady_fast_step {
                    let jump2 = target_idx >= self.current_idx + 2
                        && self.snr_ewma_db.is_some_and(|s| {
                            self.current_idx + 2 < ladder.len()
                                && s >= ladder[self.current_idx + 2].steady_upshift_snr_db() + 1.5
                        });
                    let step = if jump2 { 2 } else { 1 };
                    self.current_idx = (self.current_idx + step).min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if self.consecutive_rv0_acks >= 2 {
                    let big_headroom = target_idx >= self.current_idx + 2
                        && self.snr_ewma_db.is_some_and(|s| {
                            self.current_idx + 2 < ladder.len()
                                && s >= ladder[self.current_idx + 2].upshift_snr_db + 2.0
                        });
                    let step = if big_headroom { 2 } else { 1 };
                    self.current_idx = (self.current_idx + step).min(target_idx);
                    self.consecutive_rv0_acks = 0;
                } else if rising_qsb_step || proven_fading_step {
                    self.current_idx = (self.current_idx + 1).min(target_idx);
                    self.consecutive_rv0_acks = 0;
                }
            }
        } else {
            self.consecutive_lower_recs = 0;
        }

        self.current_gear().gear_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acm_upshifts_after_consecutive_clean_acks_and_downshifts_immediately_on_failure() {
        let mut acm = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(acm.current_gear().gear_id, GearId::G2);

        // First clean ACK with high SNR recommendation should not jump immediately (hysteresis = 2)
        let g1 = acm.update_from_feedback(Some(22.0), Some(-28.0), Some(GearId::G6), true, 0);
        assert_eq!(g1, GearId::G2);
        // Second consecutive clean ACK climbs
        let g2 = acm.update_from_feedback(Some(22.0), Some(-28.0), Some(GearId::G6), true, 0);
        assert!(g2 as u8 > GearId::G2 as u8);

        // Single timeout failure steps down immediately
        let before = acm.current_idx;
        let g_fail = acm.update_from_feedback(None, None, None, false, 0);
        assert!(acm.current_idx < before);
        assert_eq!(g_fail, acm.current_gear().gear_id);
    }

    #[test]
    fn narrow_acm_stays_within_narrow_ladder_and_evm_caps_recommendation() {
        let mut acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert!(acm.current_gear().gear_id.is_narrow());
        // Wide gear recommendations are ignored on narrow ladder
        acm.update_from_feedback(Some(25.0), Some(-28.0), Some(GearId::G7), true, 0);
        acm.update_from_feedback(Some(25.0), Some(-28.0), Some(GearId::G7), true, 0);
        assert!(acm.current_gear().gear_id.is_narrow());

        // High SNR but poor EVM (-10 dB) must cap narrow recommendation below N3
        let rec = recommend_narrow_gear_for_snr(24.0, Some(-10.0));
        assert_ne!(rec, GearId::N3);
        assert_eq!(recommend_narrow_gear_for_snr(24.0, Some(-28.0)), GearId::N3);
    }

    #[test]
    fn acm_fading_evm_hysteresis_doppler_cap_and_initial_downshift() {
        // 1. Initial CONN_ACK recommendation (unproven default G2) must be obeyed even if SNR >= G2.min_snr_db
        let mut acm_weak = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        let g0 = acm_weak.update_from_feedback(Some(4.6), Some(1.2), Some(GearId::G1), true, 0);
        assert_eq!(g0, GearId::G1, "initial CONN_ACK rec_gear=G1 must override unproven G2");

        // 2. Proven G3 must hold inside [min_snr_db=10.0, upshift_snr_db=12.0) on a clean RV0 ACK
        let mut acm = AcmController::new(GearId::G3, GearId::G0, GearId::G7, true, false, 0.35);
        acm.update_from_feedback(Some(13.0), Some(-10.0), Some(GearId::G3), true, 0);
        let held = acm.update_from_feedback(Some(11.4), Some(-8.8), Some(GearId::G2), true, 0);
        assert_eq!(held, GearId::G3, "proven G3 should hold inside hysteresis band on clean RV0");
        // Drop below min_snr_db (10.0) steps down to G2
        acm.update_from_feedback(Some(7.0), Some(-6.0), Some(GearId::G2), true, 0);
        let dropped = acm.update_from_feedback(Some(7.0), Some(-6.0), Some(GearId::G2), true, 0);
        assert_eq!(dropped, GearId::G2);

        // 3. Multipath EVM (-9.5 dB at +15 dB SNR, tau=0.4 ms) allows G3/G4; flat overdriven PA (-16 dB at +26 dB) caps below G6/G7
        let rec_fade = acm.recommend_gear_for_channel(15.0, Some(-9.5), 0.4, 0.97);
        assert!(
            matches!(rec_fade, GearId::G3 | GearId::G4),
            "multipath +15 dB should allow G3/G4, got {:?}",
            rec_fade
        );
        let rec_clip = acm.recommend_gear_for_channel(26.0, Some(-16.0), 0.0, 0.995);
        assert!(
            (rec_clip as u8) <= (GearId::G5 as u8),
            "overdriven flat PA (-16 dB EVM) must cap below G6/G7, got {:?}",
            rec_clip
        );

        // 4. Doppler coherence caps high-SNR links to G3 (NVIS / high-SNR Auroral) and G2 (extreme/weak Auroral)
        assert_eq!(acm.recommend_gear_for_channel(24.0, Some(-18.0), 2.0, 0.90), GearId::G3);
        assert_eq!(acm.recommend_gear_for_channel(24.0, Some(-18.0), 2.0, 0.70), GearId::G3);
        assert_eq!(acm.recommend_gear_for_channel(12.5, Some(-10.0), 2.0, 0.70), GearId::G2);
        assert_eq!(acm.recommend_gear_for_channel(24.0, Some(-18.0), 2.0, 0.45), GearId::G2);

        // 5. Survival-floor fast escape: stuck at G1 after a fade, one clean RV0 ACK at +18 dB
        // (rec_gear=G4) escapes G1 -> G2 immediately and speeds up EWMA recovery; G2 still requires 2 ACKs
        let mut acm_qsb = AcmController::new(GearId::G1, GearId::G0, GearId::G7, true, false, 0.35);
        acm_qsb.update_from_feedback(Some(3.0), Some(-1.0), Some(GearId::G1), true, 1);
        let escaped = acm_qsb.update_from_feedback(Some(18.0), Some(-11.5), Some(GearId::G4), true, 0);
        assert_eq!(escaped, GearId::G2, "G1 survival floor should step up to G2 on first clean +18 dB RV0");
        assert!(
            acm_qsb.snr_ewma_db.unwrap() > 12.0,
            "upward +15 dB QSB recovery jump should blend faster than alpha=0.35, got {:?}",
            acm_qsb.snr_ewma_db
        );
        // Once at G2, normal 2-ACK hysteresis still applies
        let hold_g2 = acm_qsb.update_from_feedback(Some(18.0), Some(-11.5), Some(GearId::G4), true, 0);
        assert_eq!(hold_g2, GearId::G2);
    }

    #[test]
    fn wide_ladder_bridges_g0_to_g1_with_n1_and_respects_no_narrow_fallback() {
        for g in GearId::ALL {
            assert_eq!(gear_profile(g).gear_id, g);
        }

        // Wide ladder includes N1 between G0 and G1
        let mut acm = AcmController::new(GearId::G0, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(acm.index_of(GearId::N1), Some(1));
        assert_eq!(acm.index_of(GearId::G1), Some(2));
        // Marginal weak skywave (-0.8 dB wide = +7.0 dB in 400 Hz) recommends N1 instead of G0
        assert_eq!(acm.recommend_gear_for_snr(-0.8, None), GearId::N1);
        acm.update_from_feedback(Some(-0.8), None, Some(GearId::N1), true, 0);
        let stepped = acm.update_from_feedback(Some(-0.8), None, Some(GearId::N1), true, 0);
        assert_eq!(stepped, GearId::N1, "wide ACM should step G0 -> N1 at -0.8 dB wide SNR");

        // Wide-ladder N1 thresholds are the legacy narrow ladder's, moved to the 2500-Hz scale.
        let off = crate::engine::NARROW_SNR_OFFSET_DB;
        let (w, n) = (GEAR_LADDER[1], NARROW_GEAR_LADDER_LEGACY[1]);
        assert_eq!((w.gear_id, n.gear_id), (GearId::N1, GearId::N1));
        assert!((w.min_snr_db + off - n.min_snr_db).abs() < 1e-9);
        assert!((w.upshift_snr_db + off - n.upshift_snr_db).abs() < 1e-9);

        // Lost bursts step down over G0/G1/G2.. exactly as before N1 was added; N1 itself falls to G0.
        for (start, want) in [
            (GearId::G2, [GearId::G1, GearId::G0, GearId::G0]),
            (GearId::G3, [GearId::G1, GearId::G0, GearId::G0]),
            (GearId::G4, [GearId::G2, GearId::G1, GearId::G0]),
            (GearId::N1, [GearId::G0, GearId::G0, GearId::G0]),
        ] {
            let mut a = AcmController::new(start, GearId::G0, GearId::G7, true, false, 0.35);
            let got: Vec<GearId> = (0..3)
                .map(|_| a.update_from_feedback(None, None, None, false, 0))
                .collect();
            assert_eq!(got, want, "loss cascade from {start:?}");
        }
        // Narrow ladder is unchanged: N1 is an ordinary rung (N3 drops two rungs to N1).
        let mut nar = AcmController::new(GearId::N3, GearId::G0, GearId::N3, true, true, 0.35);
        assert_eq!(nar.update_from_feedback(None, None, None, false, 0), GearId::N1);

        // When narrow fallback is disabled, min_idx starts at G1 (excluding both G0 and N1)
        let wide_only = AcmController::new(GearId::G2, GearId::G0, GearId::G7, false, false, 0.35);
        assert_eq!(wide_only.ladder()[wide_only.min_idx].gear_id, GearId::G1);
    }

    #[test]
    fn ml_mode_proactively_downshifts_on_non_snr_impairments_and_shadow_matches_classic() {
        // 1. Shadow must execute bit-identical gear transitions to Classic.
        let mut classic =
            AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Classic);
        let mut shadow =
            AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Shadow);
        let seq = [
            (Some(22.0), Some(-22.0), Some(GearId::G5), true, 0u8),
            (Some(23.0), Some(-23.0), Some(GearId::G5), true, 0),
            (Some(21.0), Some(-12.0), Some(GearId::G3), true, 0),
            (Some(14.0), Some(-12.0), Some(GearId::G3), false, 0),
            (Some(19.0), Some(-18.0), Some(GearId::G4), true, 1),
            (Some(25.0), Some(-24.0), Some(GearId::G6), true, 0),
            (Some(26.0), Some(-25.0), Some(GearId::G6), true, 0),
        ];
        for (snr, evm, rec, acked, rv) in seq {
            assert_eq!(
                classic.update_from_feedback(snr, evm, rec, acked, rv),
                shadow.update_from_feedback(snr, evm, rec, acked, rv),
            );
        }

        // 2. ML mode proactively obeys a 1-gear downshift on PA/EVM degradation even when SNR stays high.
        let mut ml_evm =
            AcmController::new(GearId::G5, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        ml_evm.update_from_feedback(Some(24.0), Some(-23.0), Some(GearId::G5), true, 0);
        // SNR still 22 dB (> G5 min_snr 18.5 dB), but PA clipping drives EVM to -14 dB.
        let after_evm =
            ml_evm.update_from_feedback(Some(22.0), Some(-14.0), Some(GearId::G4), true, 0);
        assert_eq!(
            after_evm,
            GearId::G4,
            "ML mode should immediately obey 1-gear downshift on degraded EVM"
        );

        // 3. ML mode obeys a persistent 1-gear downshift for non-SNR/non-EVM impairments (e.g. CW/QRN)
        // on 2 consecutive lower recs without ping-ponging on a single noisy blip.
        let mut ml_persist =
            AcmController::new(GearId::G5, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        ml_persist.update_from_feedback(Some(24.0), Some(-24.0), Some(GearId::G5), true, 0);
        let first_blip =
            ml_persist.update_from_feedback(Some(23.5), Some(-24.0), Some(GearId::G4), true, 0);
        assert_eq!(first_blip, GearId::G5, "single blip with high SNR/EVM holds steady");
        let second_rec =
            ml_persist.update_from_feedback(Some(23.5), Some(-24.0), Some(GearId::G4), true, 0);
        assert_eq!(
            second_rec,
            GearId::G4,
            "2nd consecutive lower ML recommendation must step down"
        );
    }

    #[test]
    fn narrow_500hz_fast_initial_jump_and_single_ack_headroom_upshift() {
        use crate::callsign::CallsignAddress;
        use crate::frames::{pack_l2_frame, FrameFlags, FrameType, L2Frame, SubFrame};

        // 0. Inbound-only `handle_connect` (`rx_snr_db = None`, including duplicate CONNECT) must
        //    NEVER prematurely bump responder gear without an outbound SNR measurement.
        let mut acm_in = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert_eq!(
            acm_in.update_from_feedback(None, None, Some(GearId::N3), true, 0),
            GearId::N1
        );
        assert_eq!(
            acm_in.update_from_feedback(None, None, Some(GearId::N3), true, 0),
            GearId::N1
        );

        // 1. Initial CONN_ACK feedback with strong outbound headroom jumps directly N1 -> N3.
        let mut acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert_eq!(
            acm.update_from_feedback(Some(18.0), Some(-20.0), Some(GearId::N3), true, 0),
            GearId::N3
        );

        // 2. Narrow initial feedback with modest headroom (< +1.5 dB above target) steps +1.
        let mut acm_mod = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert_eq!(
            acm_mod.update_from_feedback(Some(16.0), Some(-18.0), Some(GearId::N3), true, 0),
            GearId::N2
        );

        // 3. Subsequent clean RV0 ACK with >= +1.5 dB EWMA margin steps up in 1 over,
        //    and >= +2.0 dB above the +2 rung jumps +2 (G0 -> N2). Shadow == Classic.
        let mut acm_rec = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        acm_rec.snr_ewma_db = Some(14.0);
        assert_eq!(
            acm_rec.update_from_feedback(Some(14.0), Some(-16.0), Some(GearId::N2), true, 0),
            GearId::N2
        );
        let mut acm_j2 = AcmController::new(GearId::G0, GearId::G0, GearId::N3, true, true, 0.35);
        let mut acm_sh = AcmController::new(GearId::G0, GearId::G0, GearId::N3, true, true, 0.35)
            .with_mode(AcmMode::Shadow);
        acm_j2.snr_ewma_db = Some(14.0);
        acm_sh.snr_ewma_db = Some(14.0);
        assert_eq!(
            acm_j2.update_from_feedback(Some(14.0), Some(-16.0), Some(GearId::N2), true, 0),
            GearId::N2
        );
        assert_eq!(
            acm_sh.update_from_feedback(Some(14.0), Some(-16.0), Some(GearId::N2), true, 0),
            GearId::N2
        );

        // 4. Every narrow gear's real packed max DATA / DATA_BURST (with 11-char callsigns and
        //    incompressible payloads) stays safely within 180 PHY blocks and <= 20.5 s airtime,
        //    and within the L1 header Chase-combining TTL.
        let phy = ohf_phy::HarqPhyModem::default();
        let src = CallsignAddress::parse("KH6/W1ABC-1").unwrap();
        let dst = CallsignAddress::parse("VP2E/W1AB/P").unwrap();
        for gp in NARROW_GEAR_LADDER_LEGACY.iter().chain(NARROW_GEAR_LADDER.iter()) {
            let wire = if gp.max_subframes <= 1 {
                let mut f = L2Frame::new(FrameType::Data, src.clone(), dst.clone());
                f.seq = 1;
                f.stream_id = 2;
                f.session_id = 1;
                f.payload = vec![0x55u8; gp.max_chunk_bytes];
                pack_l2_frame(&f).unwrap()
            } else {
                let mut f = L2Frame::new(FrameType::DataBurst, src.clone(), dst.clone());
                f.seq = 1;
                f.stream_id = 2;
                f.session_id = 1;
                f.subframes = (0..gp.max_subframes)
                    .map(|i| SubFrame {
                        stream_id: 2,
                        flags: FrameFlags::default().to_u8(),
                        stream_offset: (i * gp.max_chunk_bytes) as u32,
                        payload: vec![0x55u8; gp.max_chunk_bytes],
                    })
                    .collect();
                pack_l2_frame(&f).unwrap()
            };
            let tx = phy
                .encode_harq_burst_default(&wire, gp.gear_id, "KH6/W1ABC-1", 1, 0)
                .expect("narrow max DATA_BURST encodes cleanly");
            assert!(
                tx.header.n_payload_blocks <= 180,
                "{:?} max DATA_BURST exceeds 180 blocks: {}",
                gp.gear_id,
                tx.header.n_payload_blocks
            );
            assert!(
                tx.duration_sec <= 20.5,
                "{:?} max DATA_BURST exceeds 20.5 s safety margin below 25 s PTT TOT: {:.2}s",
                gp.gear_id,
                tx.duration_sec
            );
            assert!(
                tx.duration_sec + 15.0 <= ohf_phy::HarqPhyModem::HEADER_COMBINE_TTL_SEC,
                "{:?} burst ({:.2}s) + 15 s retry timeout exceeds HEADER_COMBINE_TTL_SEC ({:.1}s)",
                gp.gear_id,
                tx.duration_sec,
                ohf_phy::HarqPhyModem::HEADER_COMBINE_TTL_SEC
            );
        }
    }

    #[test]
    fn narrow_v2_extended_ladder_is_strictly_monotonic_and_toggles_cleanly() {
        // Phase B ladder must be strictly monotonic in both PHY rate and SNR thresholds.
        for pair in NARROW_GEAR_LADDER.windows(2) {
            assert!(pair[1].net_bps > pair[0].net_bps);
            assert!(pair[1].min_snr_db > pair[0].min_snr_db);
            assert!(pair[1].upshift_snr_db > pair[0].upshift_snr_db);
        }

        // Default narrow controller starts on legacy 4-rung ladder (backward compatible).
        let mut acm = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35);
        assert!(!acm.extended_narrow);
        assert_eq!(acm.ladder().len(), 4);

        // Enabling extended_narrow unlocks full 7-rung ladder up to N5 and keeps active gear N1.
        acm.set_extended_narrow(true);
        assert!(acm.extended_narrow);
        assert_eq!(acm.ladder().len(), 7);
        assert_eq!(acm.current_gear().gear_id, GearId::N1);
        assert_eq!(acm.ladder()[acm.max_idx].gear_id, GearId::N5);

        // Initial CONN_ACK feedback on Phase B ladder jumps directly to target_idx (N1 -> N5).
        assert_eq!(
            acm.update_from_feedback(Some(22.5), Some(-24.0), Some(GearId::N5), true, 0),
            GearId::N5
        );

        // Disabling extended_narrow (e.g. session reset) maps cleanly back to legacy 4-rung ladder.
        acm.set_extended_narrow(false);
        assert!(!acm.extended_narrow);
        assert_eq!(acm.ladder().len(), 4);
        assert_eq!(acm.current_gear().gear_id, GearId::N3);

        // Custom ceiling below top (e.g. max_gear = N2 or N4) is preserved across false -> true toggles.
        let mut capped = AcmController::new(GearId::N1, GearId::G0, GearId::N2, true, true, 0.35);
        capped.set_extended_narrow(true);
        assert_eq!(capped.ladder()[capped.max_idx].gear_id, GearId::N1H);
        capped.set_extended_narrow(false);
        assert_eq!(capped.ladder()[capped.max_idx].gear_id, GearId::N2);

        let mut capped_n4 = AcmController::new(GearId::N1, GearId::G0, GearId::N4, true, true, 0.35);
        assert!(capped_n4.extended_narrow);
        assert_eq!(capped_n4.ladder()[capped_n4.max_idx].gear_id, GearId::N4);
        capped_n4.set_extended_narrow(false);
        assert_eq!(capped_n4.ladder()[capped_n4.max_idx].gear_id, GearId::N3);
        capped_n4.set_extended_narrow(true);
        assert_eq!(
            capped_n4.ladder()[capped_n4.max_idx].gear_id,
            GearId::N4,
            "explicit --max-gear N4 must not be lifted to N5 after session reset toggle"
        );

        // AcmMode::Ml inbound-only feedback (rx_snr_db = None, e.g. responder handle_connect
        // including duplicate CONNECTs and survival-floor G0/G1) must NEVER upshift before an
        // outbound SNR report arrives.
        let mut ml_in = AcmController::new(GearId::N1, GearId::G0, GearId::N3, true, true, 0.35)
            .with_mode(AcmMode::Ml);
        for _ in 0..3 {
            assert_eq!(
                ml_in.update_from_feedback(None, None, Some(GearId::N3), true, 0),
                GearId::N1,
                "ML duplicate inbound CONNECT must not upshift without outbound SNR"
            );
        }
        let mut ml_g0 = AcmController::new(GearId::G0, GearId::G0, GearId::N3, true, true, 0.35)
            .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_g0.update_from_feedback(None, None, Some(GearId::N3), true, 0),
            GearId::G0,
            "ML survival-floor G0 must not upshift on inbound CONNECT without outbound SNR"
        );
        // AcmMode::Ml on Phase B (narrow_only && extended_narrow) runs active ML sender policy
        // while preserving hysteresis hold on clean AWGN EVM (no spurious proactive drop).
        let mut ml_pb = AcmController::new(GearId::N1, GearId::G0, GearId::N5, true, true, 0.35)
            .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_pb.update_from_feedback(Some(17.5), Some(-17.5), Some(GearId::N4), true, 0),
            GearId::N2H,
            "Phase B CONN_ACK with EVM=-17.5 (> -18.0) must cap jump at N2H"
        );
        // Clean flat EVM=-18.5 (<= -18.0, snr+evm=-0.5 <= 3.0) unlocks direct jump to N4 on CONN_ACK.
        let mut ml_pb_clean =
            AcmController::new(GearId::N1, GearId::G0, GearId::N5, true, true, 0.35)
                .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_pb_clean.update_from_feedback(Some(18.0), Some(-18.5), Some(GearId::N4), true, 0),
            GearId::N4
        );
        // Realistic clean AWGN inside N4 hysteresis band (SNR=15.5 >= 15.2, EVM=-15.5):
        // must hold N4 on a single 1-gear peer dip instead of triggering evm_degraded ping-pong.
        assert_eq!(
            ml_pb_clean.update_from_feedback(Some(15.5), Some(-15.5), Some(GearId::N2H), true, 0),
            GearId::N4
        );
        // PA-clipped EVM (-14.0 at SNR=18.0 -> snr+evm=+4.0 > 3.5) proactively drops N4 -> N2H.
        assert_eq!(
            ml_pb_clean.update_from_feedback(Some(18.0), Some(-14.0), Some(GearId::N2H), true, 0),
            GearId::N2H
        );

        // Wide AcmMode::Ml through apply_conn_ack_feedback:
        // 1. Clean high-SNR G7 jump guarded to G6 when EVM does not prove G7 (-24.5 dB),
        //    and to G5 when EVM does not prove G6 (-18.5 dB).
        let mut ml_g7_cap =
            AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_g7_cap.apply_conn_ack_feedback(Some(26.0), Some(-24.0), Some(GearId::G7)),
            GearId::G6
        );
        let mut ml_g6_cap =
            AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_g6_cap.apply_conn_ack_feedback(Some(20.0), Some(-18.0), Some(GearId::G6)),
            GearId::G5
        );
        // 2. Fading/marginal CONN_ACK keeps conservative +1 ramp instead of jumping blindly to G4.
        let mut ml_fade =
            AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_fade.apply_conn_ack_feedback(Some(15.0), Some(-9.5), Some(GearId::G4)),
            GearId::G3
        );
        // 3. Shadow matches Classic bit-for-bit on apply_conn_ack_feedback.
        let mut cl_ca = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
            .with_mode(AcmMode::Classic);
        let mut sh_ca = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35)
            .with_mode(AcmMode::Shadow);
        assert_eq!(
            cl_ca.apply_conn_ack_feedback(Some(26.5), Some(-25.5), Some(GearId::G7)),
            sh_ca.apply_conn_ack_feedback(Some(26.5), Some(-25.5), Some(GearId::G7))
        );
        // 4. Wide ML skips N1 and jumps straight G0 -> G1 at 0.0 <= snr < 1.0 dB.
        let mut ml_g0_wide =
            AcmController::new(GearId::G0, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        assert_eq!(
            ml_g0_wide.apply_conn_ack_feedback(Some(0.5), Some(-0.5), Some(GearId::G1)),
            GearId::G1
        );
        let mut ml_g0_rec =
            AcmController::new(GearId::G0, GearId::G0, GearId::G7, true, false, 0.35)
                .with_mode(AcmMode::Ml);
        ml_g0_rec.update_from_feedback(Some(-4.0), None, Some(GearId::G0), true, 0);
        assert_eq!(
            ml_g0_rec.update_from_feedback(Some(0.5), None, Some(GearId::G1), true, 0),
            GearId::G1
        );
    }

    #[test]
    fn high_order_g6_g7_evm_guard_prevents_pa_compression_recommendations_issue_135() {
        let acm = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);

        // Issue #135 table: PA soft-limiter compression (flat or with 0.25 ms filter/echo spread)
        // must NOT recommend G6 at -20 dB EVM or G7 at -23.3..-23.6 dB EVM.
        assert_eq!(acm.recommend_gear_for_channel(26.4, Some(-20.1), 0.00, 1.0), GearId::G5);
        assert_eq!(acm.recommend_gear_for_channel(25.8, Some(-19.9), 0.25, 1.0), GearId::G5);
        assert_eq!(acm.recommend_gear_for_channel(30.4, Some(-23.6), 0.00, 1.0), GearId::G6);
        assert_eq!(acm.recommend_gear_for_channel(29.2, Some(-23.3), 0.26, 1.0), GearId::G6);

        // Clean echo path with no PA clipping (-24.2 dB EVM) still unlocks G7 cleanly.
        assert_eq!(acm.recommend_gear_for_channel(26.9, Some(-24.2), 0.26, 1.0), GearId::G7);

        // Lower gears (G0..G5) retain the full +7.5 dB multipath EVM allowance.
        assert_eq!(acm.recommend_gear_for_channel(21.5, Some(-15.0), 0.60, 1.0), GearId::G5);
        assert_eq!(acm.recommend_gear_for_channel(18.0, Some(-11.5), 0.60, 1.0), GearId::G4);
    }

    #[test]
    fn steady_wide_acm_thresholds_burst_expansion_and_conn_ack_feedback() {
        // G5 nominal PHY rate matches actual 32-APSK R=3/4 2400*5*0.75*(96/128) = 6750 bps.
        assert_eq!(gear_profile(GearId::G5).net_bps, 6750);

        let acm_rec = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        // On a proven steady groundwave channel at +17.0 dB SNR / -16.8 dB EVM (HB9AUR 10 m):
        // fading ladder caps at G4, while steady ladder unlocks G5.
        assert_eq!(
            acm_rec.recommend_gear_for_channel_steady(17.0, Some(-16.8), 0.15, 0.996, false),
            GearId::G4
        );
        assert_eq!(
            acm_rec.recommend_gear_for_channel_steady(17.0, Some(-16.8), 0.15, 0.996, true),
            GearId::G5
        );
        // G6/G7 PA-compression EVM guard remains strict even on steady channels.
        assert_eq!(
            acm_rec.recommend_gear_for_channel_steady(25.0, Some(-20.0), 0.10, 0.999, true),
            GearId::G5
        );

        // apply_conn_ack_feedback: clean groundwave G1 probe jumps directly to G6 (no +2 cap),
        // but caps a G1-probe G7 recommendation to G6 unless -evm >= 24.5 && snr >= 25.5.
        let mut acm_g7_cap = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(
            acm_g7_cap.apply_conn_ack_feedback(Some(25.0), Some(-24.0), Some(GearId::G7)),
            GearId::G6
        );
        let mut acm_g7_ok = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(
            acm_g7_ok.apply_conn_ack_feedback(Some(26.5), Some(-25.5), Some(GearId::G7)),
            GearId::G7
        );
        // Fading/marginal CONN_ACK (snr + evm > 2.5) keeps conservative +1/+2 ramp.
        let mut acm_fade = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(
            acm_fade.apply_conn_ack_feedback(Some(22.0), Some(-17.0), Some(GearId::G6)),
            GearId::G4
        );

        // Adaptive steady burst expansion + retry snap-back + 1-ACK steady upshift.
        let mut acm = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(acm.effective_max_subframes(false), 4); // unproven -> base G2 (4)
        assert_eq!(
            acm.apply_conn_ack_feedback(Some(17.5), Some(-17.0), Some(GearId::G4)),
            GearId::G4
        );
        // clean_rv0_streak == 1 -> partial expansion (base 5 + 3 = 8, <= steady 9)
        assert_eq!(acm.effective_max_subframes(false), 8);
        assert_eq!(acm.effective_max_subframes(true), 5); // retries snap back to base 5
        // Second clean RV0 ACK -> streak == 2 -> 1-ACK steady upshift to G5 & full steady subframes (9)
        assert_eq!(
            acm.update_from_feedback(Some(17.6), Some(-17.1), Some(GearId::G5), true, 0),
            GearId::G5
        );
        assert_eq!(acm.effective_max_subframes(false), 9);
        // RV1 repair resets clean_rv0_streak and immediately snaps back to base max_subframes (5)
        assert_eq!(
            acm.update_from_feedback(Some(17.0), Some(-16.5), Some(GearId::G5), true, 1),
            GearId::G5
        );
        assert_eq!(acm.clean_rv0_streak, 0);
        assert_eq!(acm.effective_max_subframes(false), 5);
    }

    #[test]
    fn wave_b_low_snr_bpsk_steady_g0_recovery_rv1_stepdown_and_jump2_precedence() {
        // 1. Low-SNR BPSK (G1, snr <= 5 dB) verifies steady AWGN via >= 2 low-volatility samples
        // even when compact SACK omits EVM, and expands G1 steady subframes to 4.
        let mut acm_g1 = AcmController::new(GearId::G1, GearId::G0, GearId::G7, true, false, 0.35);
        acm_g1.update_from_feedback(Some(2.0), None, Some(GearId::G1), true, 0);
        assert!(!acm_g1.is_outbound_steady(), "1 sample at <=5 dB is not yet steady");
        acm_g1.update_from_feedback(Some(2.2), None, Some(GearId::G1), true, 0);
        assert!(acm_g1.is_outbound_steady(), "2 stable samples at <=5 dB prove steady BPSK");
        assert_eq!(acm_g1.effective_max_subframes(false), 4);

        // 2. Weak-signal G0 fast recovery: G0 -> G1 skip-N1 at >= 0 dB, and G0 -> N1 in 1 ACK at -2 dB.
        let mut acm_skip = AcmController::new(GearId::G0, GearId::G0, GearId::G7, true, false, 0.35);
        acm_skip.update_from_feedback(Some(-6.0), None, Some(GearId::G0), true, 0);
        assert_eq!(
            acm_skip.update_from_feedback(Some(1.0), None, Some(GearId::G1), true, 0),
            GearId::G1
        );
        let mut acm_n1 = AcmController::new(GearId::G0, GearId::G0, GearId::G7, true, false, 0.35);
        acm_n1.update_from_feedback(Some(-6.0), None, Some(GearId::G0), true, 0);
        assert_eq!(
            acm_n1.update_from_feedback(Some(-2.0), None, Some(GearId::N1), true, 0),
            GearId::N1
        );

        // 3. RV1 repair steps down 1 gear when peer recommends lower AND snr < cur_min - 1.0,
        // while holding steady when snr is near/above cur_min.
        let mut acm_rv1 = AcmController::new(GearId::G4, GearId::G0, GearId::G7, true, false, 0.35);
        assert_eq!(
            acm_rv1.update_from_feedback(Some(13.0), Some(-10.0), Some(GearId::G3), true, 1),
            GearId::G4,
            "RV1 near G4 floor (13.0 vs 13.2) holds gear"
        );
        assert_eq!(
            acm_rv1.update_from_feedback(Some(11.0), Some(-9.0), Some(GearId::G3), true, 1),
            GearId::G3,
            "RV1 clearly below G4 floor (11.0 < 12.2) steps down 1 gear"
        );

        // 4. `consecutive_rv0_acks >= 2` with big headroom takes precedence over `rising_qsb_step`
        // and jumps +2 (G2 -> G4) when SNR surges from trough to crest.
        let mut acm_j2 = AcmController::new(GearId::G2, GearId::G0, GearId::G7, true, false, 0.35);
        acm_j2.update_from_feedback(Some(11.0), Some(-8.2), Some(GearId::G2), true, 0);
        acm_j2.update_from_feedback(Some(11.4), Some(-8.1), Some(GearId::G2), true, 0);
        assert_eq!(
            acm_j2.update_from_feedback(Some(19.6), Some(-12.5), Some(GearId::G5), true, 0),
            GearId::G4,
            "3rd consecutive clean RV0 with +8 dB surge must jump G2 -> G4 (+2)"
        );
    }
}
