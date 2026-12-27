//! Rung 2B (Genie-PHY) & Rung 3 (Genie-L2 Half-Duplex) theoretical ceiling calculators.
//!
//! Uses `ohf-phy`'s exact frozen L1 Wire v2 block geometry and `ohf-l2`'s `GEAR_LADDER` /
//! `NARROW_GEAR_LADDER` parameters to compute the exact best-case throughput achievable by an
//! omniscient oracle with zero ACM lag, zero gear hunting, and zero lost SACKs.

use ohf_l2::{
    gear_profile, GearProfile, GEAR_LADDER, L2_HDR_BYTES, NARROW_GEAR_LADDER,
    SACK_BIN_BYTES, SUBFRAME_HDR_BYTES,
};
use ohf_phy::tables::{payload_geom, RRC_SPAN_SYM};
use ohf_phy::{mode_geom, HarqPhyModem};
use ohf_proto::GearId;
use serde::{Deserialize, Serialize};

const PREAMBLE_LEN_SYMS: usize = 256;

/// Exact transmitted burst air-time duration (seconds) for `(gear, payload_bytes, rv)`
/// matching `HarqPhyModem::encode_harq_burst`.
pub fn exact_burst_duration_sec(gear: GearId, payload_bytes: usize, rv: u8) -> f64 {
    let geom = mode_geom(gear.is_narrow());
    let pgeom = payload_geom(gear);
    let n_pay_blocks = HarqPhyModem::expected_payload_blocks(gear, payload_bytes, rv);
    let data_and_uw_syms =
        geom.n_uw + geom.hdr_blocks * geom.n_block() + n_pay_blocks * pgeom.n_block();
    // Account for preamble + framed symbols + RRC filter tail
    let total_syms = PREAMBLE_LEN_SYMS + data_and_uw_syms + RRC_SPAN_SYM;
    (total_syms as f64) / geom.baud
}

/// Exact transmitted air-time duration (seconds) of a Phase B Compact Narrow Short-SACK
/// (`8`-block QPSK `1.54 s` or `12`-block `pi/2-BPSK` `1.94 s`), matching
/// `HarqPhyModem::encode_narrow_short_sack`.
pub fn exact_short_sack_duration_sec(robust_bpsk: bool) -> f64 {
    let geom = mode_geom(true);
    let n_blocks = if robust_bpsk {
        ohf_phy::SHORT_SACK_ROBUST_BLOCKS
    } else {
        ohf_phy::SHORT_SACK_FAST_BLOCKS
    };
    let total_syms = PREAMBLE_LEN_SYMS + geom.n_uw + n_blocks * geom.n_block() + RRC_SPAN_SYM;
    (total_syms as f64) / geom.baud
}

/// Wire bytes required for a full `DATA_BURST` (or single `DATA` frame) at `gear` with `n_subframes`.
pub fn data_burst_wire_and_app_bytes_with_subs(gp: &GearProfile, n_subframes: usize) -> (usize, usize) {
    let subs = n_subframes.max(1);
    let app_bytes = gp.max_chunk_bytes * subs;
    let wire_bytes = if subs <= 1 {
        L2_HDR_BYTES + app_bytes
    } else {
        // L2 header + burst directory (2 B count/flags + 2 B CRC-16) + per-subframe headers
        L2_HDR_BYTES + 4 + subs * (SUBFRAME_HDR_BYTES + 4) + app_bytes
    };
    (wire_bytes, app_bytes)
}

/// Wire bytes required for a full `DATA_BURST` (or single `DATA` frame) at `gear`.
pub fn data_burst_wire_and_app_bytes(gp: &GearProfile) -> (usize, usize) {
    data_burst_wire_and_app_bytes_with_subs(gp, gp.max_subframes)
}

/// Wire bytes of a standard compact binary `SACK` frame (L2 Wire v2: 24 B header + 8 B body
/// = 32 B, exactly one G2/N1 codeword).
pub fn sack_wire_bytes() -> usize {
    L2_HDR_BYTES + SACK_BIN_BYTES
}

/// Effective channel SINR (dB) seen by the equalizer after accounting for:
/// - TX PA distortion floor (`pa_evm_db`),
/// - multipath fading loss (~1.5–2.5 dB when `delay_spread_ms > 0.2 ms`),
/// - Doppler channel-estimation / ICI floor calibrated to `sim/results/summary.md`.
pub fn effective_post_eq_sinr_db(
    rx_snr_db: f64,
    pa_evm_db: Option<f64>,
    delay_spread_ms: f64,
    doppler_hz: f64,
    narrow_mode: bool,
) -> f64 {
    let snr_lin = 10.0_f64.powf(rx_snr_db / 10.0).max(1e-6);
    let mut inv_sinr = 1.0 / snr_lin;

    // Hardware PA / ALC EVM ceiling
    if let Some(evm_db) = pa_evm_db {
        if evm_db.is_finite() && evm_db < -1.0 {
            inv_sinr += 10.0_f64.powf(evm_db / 10.0);
        }
    }

    // Doppler floor: calibrated against real 3-pass Turbo TV-MMSE performance
    // (3 Hz NVIS supports G3 cleanly; above ~4 Hz, turbo decision-feedback degrades steeply
    // so 6 Hz Auroral caps at G2/G3 with IR-HARQ).
    if doppler_hz > 0.05 {
        let t_blk = if narrow_mode { 0.100 } else { 128.0 / 2400.0 };
        let fd_tb = doppler_hz * t_blk;
        let fd2 = fd_tb * fd_tb;
        if narrow_mode {
            inv_sinr += 0.60 * fd2 + 2.5 * fd2 * fd2;
        } else {
            inv_sinr += 0.28 * fd2 + 3.4 * fd2 * fd2;
        }
    }

    // Frequency-selective multipath fading penalty (Rayleigh notch loss for fixed-rate burst;
    // calibrated to the 3-pass Turbo TV-MMSE + Wiener UW + BICM-ID + 40-iter LDPC decoder).
    let fade_penalty_db = if delay_spread_ms >= 1.5 {
        1.2
    } else if delay_spread_ms >= 0.4 {
        1.1
    } else if delay_spread_ms > 0.05 {
        0.7
    } else {
        0.0
    };

    10.0 * (1.0 / inv_sinr.max(1e-12)).log10() - fade_penalty_db
}

/// Frozen empirical 50% QC-LDPC single-shot RV0 waterfall cliff (dB) per gear.
///
/// Decoupled intentionally from `ohf_l2::GEAR_LADDER.min_snr_db` so L2 ACM hysteresis tuning
/// can never shift (or game) the Rung 2B/3 Genie-PHY and Genie-L2 ceilings.
fn frozen_phy_cliff_50_db(gear: GearId, narrow_session: bool) -> f64 {
    match gear {
        GearId::G0 => if narrow_session { -3.8 } else { -11.8 },
        GearId::N0 => -0.3,
        GearId::N1 => if narrow_session { 2.2 } else { -5.6 },
        GearId::N1H => 5.2,
        GearId::N2 => 8.2,
        GearId::N2H => 9.6,
        GearId::N3 => 12.2,
        GearId::N4 => 13.4,
        GearId::N5 => 18.7,
        GearId::G1 => -3.8,
        GearId::G1H => -0.8,
        GearId::G2 => 2.7,
        GearId::G3 => 8.2,
        GearId::G4 => 12.0,
        GearId::G5 => 15.0,
        GearId::G6 => 17.8,
        GearId::G7 => 21.2,
    }
}

/// Smooth single-shot RV0 decode probability for gear `gp` at effective post-EQ SINR.
pub fn gear_rv0_success_prob_for_mode(
    gp: &GearProfile,
    eff_sinr_db: f64,
    fading: bool,
    narrow_session: bool,
) -> f64 {
    // Calibrated against real ohf-phy AWGN/fading waterfalls (~1.8 dB below the operational
    // ~90-95% keep-gear floor), frozen independently of L2 ACM threshold tuning.
    let width = if fading { 1.6 } else { 0.75 };
    let cliff_50_db = frozen_phy_cliff_50_db(gp.gear_id, narrow_session);
    let margin = eff_sinr_db - cliff_50_db;
    1.0 / (1.0 + (-margin / width).exp())
}

/// Smooth single-shot RV0 decode probability for gear `gp` at effective post-EQ SINR.
pub fn gear_rv0_success_prob(gp: &GearProfile, eff_sinr_db: f64, fading: bool) -> f64 {
    // Infer session mode from the profile thresholds: wide G0/N1 sit at -10.0/-2.8 dB,
    // while 500 Hz narrow G0/N1 sit at -2.0/+4.0 dB (legacy 0.0/+5.0 dB).
    let narrow_session = gp.narrow_mode
        && match gp.gear_id {
            GearId::G0 => gp.min_snr_db >= -5.0,
            GearId::N1 => gp.min_snr_db >= 0.0,
            _ => true,
        };
    gear_rv0_success_prob_for_mode(gp, eff_sinr_db, fading, narrow_session)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenieEstimate {
    pub optimal_gear: GearId,
    pub genie_phy_bps: f64,
    pub genie_l2_bps: f64,
    pub eff_sinr_db: f64,
    pub est_rv0_prob: f64,
    pub burst_dur_sec: f64,
    pub sack_dur_sec: f64,
}

/// Evaluate Rung 2B (Genie-PHY) and Rung 3 (Genie-L2 half-duplex) ceilings for an instantaneous
/// channel state.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_genie_ceilings(
    rx_snr_db: f64,
    pa_evm_db: Option<f64>,
    delay_spread_ms: f64,
    doppler_hz: f64,
    narrow_only: bool,
    ptt_turnaround_sec: f64,
    prop_delay_sec: f64,
    rev_control_gear: GearId,
) -> GenieEstimate {
    let ladder: &[GearProfile] = if narrow_only {
        &NARROW_GEAR_LADDER
    } else {
        &GEAR_LADDER
    };
    let eff_sinr = effective_post_eq_sinr_db(
        rx_snr_db,
        pa_evm_db,
        delay_spread_ms,
        doppler_hz,
        narrow_only,
    );
    let fading = delay_spread_ms > 0.05 || doppler_hz > 0.05;
    // Phase B 500 Hz narrow sessions use Compact Narrow Short-SACK (1.54 s QPSK / 1.94 s BPSK)
    // instead of a full 4.34 s N1 L2 SACK.
    let sack_dur = if narrow_only {
        exact_short_sack_duration_sec(rev_control_gear == GearId::G0)
    } else {
        exact_burst_duration_sec(rev_control_gear, sack_wire_bytes(), 0)
    };
    let turnaround_rtt = 2.0 * ptt_turnaround_sec.max(0.0) + 2.0 * prop_delay_sec.max(0.0);

    let mut best_phy_bps = 0.0f64;
    let mut best_l2_bps = 0.0f64;
    let mut best_gear = ladder[0].gear_id;
    let mut best_prob = 0.0f64;
    let mut best_burst_dur = 1.0f64;

    for gp in ladder {
        // In wide ladder, G0/N1 run narrow (400 Bd); adjust effective SNR scale when wide session
        let eff_for_gear = if !narrow_only && gp.narrow_mode {
            effective_post_eq_sinr_db(rx_snr_db, pa_evm_db, delay_spread_ms, doppler_hz, true)
        } else {
            eff_sinr
        };
        // Smooth 4-RV Type-II IR-HARQ delivery model (replaces the legacy discontinuous
        // `p_ok >= 0.15` 1-RV infinite-gain cliff):
        //   RV0: base SINR (`1.00x` air)
        //   RV1: +2.4 dB cumulative combining gain (`+0.58x` air + 1 SACK + RTT)
        //   RV2: +3.9 dB cumulative combining gain (`+0.58x` air + 1 SACK + RTT)
        //   RV3: +5.0 dB cumulative combining gain (`+1.00x` air + 1 SACK + RTT)
        let p0 = gear_rv0_success_prob_for_mode(gp, eff_for_gear, fading, narrow_only);
        let p1 = gear_rv0_success_prob_for_mode(gp, eff_for_gear + 2.4, fading, narrow_only).max(p0);
        let p2 = gear_rv0_success_prob_for_mode(gp, eff_for_gear + 3.9, fading, narrow_only).max(p1);
        let p3 = gear_rv0_success_prob_for_mode(gp, eff_for_gear + 5.0, fading, narrow_only).max(p2);

        let exp_phy_air = 1.0 + (1.0 - p0) * 0.58 + (1.0 - p1) * 0.58 + (1.0 - p2) * 1.0;
        let phy_rate = (gp.net_bps as f64) * p3 / exp_phy_air;
        if phy_rate > best_phy_bps {
            best_phy_bps = phy_rate;
        }

        let subs = if !narrow_only && !gp.narrow_mode {
            if !fading {
                gp.steady_max_subframes()
            } else {
                // Match live ACM's proven-clean fading burst cap so Genie-L2 is never gamed
                match gp.gear_id {
                    GearId::G2 => gp.max_subframes + 1,
                    GearId::G3 | GearId::G4 | GearId::G5 => gp.max_subframes + 2,
                    _ => gp.max_subframes,
                }
            }
        } else {
            gp.max_subframes
        };
        let (wire_b, app_b) = data_burst_wire_and_app_bytes_with_subs(gp, subs);
        let burst_dur = exact_burst_duration_sec(gp.gear_id, wire_b, 0);
        let rv1_extra = 0.58 * burst_dur + sack_dur + turnaround_rtt;
        let rv3_extra = burst_dur + sack_dur + turnaround_rtt;
        let cycle_sec = (burst_dur
            + sack_dur
            + turnaround_rtt
            + (1.0 - p0) * rv1_extra
            + (1.0 - p1) * rv1_extra
            + (1.0 - p2) * rv3_extra)
            .max(0.1);
        let l2_rate = (app_b as f64 * 8.0 * p3) / cycle_sec;

        if l2_rate > best_l2_bps {
            best_l2_bps = l2_rate;
            best_gear = gp.gear_id;
            best_prob = p0;
            best_burst_dur = burst_dur;
        }
    }

    GenieEstimate {
        optimal_gear: best_gear,
        genie_phy_bps: best_phy_bps,
        genie_l2_bps: best_l2_bps,
        eff_sinr_db: eff_sinr,
        est_rv0_prob: best_prob,
        burst_dur_sec: best_burst_dur,
        sack_dur_sec: sack_dur,
    }
}

/// Helper to return nominal PHY burst rate (bps) of any gear.
pub fn gear_phy_bps(gear: GearId) -> f64 {
    gear_profile(gear).net_bps as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use ciborium::Value as CborValue;
    use ohf_l2::cbor::cbor_kv;
    use ohf_l2::{pack_l2_frame, CallsignAddress, FrameType, L2Frame};

    #[test]
    fn sack_wire_bytes_matches_real_compact_sack() {
        let mut f = L2Frame::new(
            FrameType::Sack,
            CallsignAddress::parse("W7AW").unwrap(),
            CallsignAddress::parse("NT7S").unwrap(),
        );
        f.seq = 5;
        f.session_id = 0x1A2B;
        f.meta = vec![
            cbor_kv("ack_seq", CborValue::Integer(42.into())),
            cbor_kv("ack_bitmap", CborValue::Integer(0x000F.into())),
            cbor_kv("sub_count", CborValue::Integer(4.into())),
            cbor_kv("ok", CborValue::Bool(true)),
            cbor_kv("next_rv", CborValue::Integer(0.into())),
            cbor_kv("snr", CborValue::Float(23.5)),
            cbor_kv("evm", CborValue::Float(-22.0)),
            cbor_kv("rec_gear", CborValue::Text("G6".to_owned())),
        ];
        let wire = pack_l2_frame(&f).unwrap();
        assert_eq!(sack_wire_bytes(), wire.len());
        assert_eq!(sack_wire_bytes(), 32);

        // The reverse-SACK airtime the genie charges must equal a real 32 B SACK burst.
        let m = HarqPhyModem::default();
        for g in [GearId::G1, GearId::G2, GearId::N1] {
            let tx = m.encode_harq_burst_default(&wire, g, "W7AW", 1, 0).unwrap();
            let est = exact_burst_duration_sec(g, sack_wire_bytes(), 0);
            assert!((est - tx.duration_sec).abs() < 1e-9, "{}: {est} vs {}", g.as_str(), tx.duration_sec);
        }
    }
}
