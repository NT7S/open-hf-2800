//! US FCC Part 97 Regulatory Policy & Unattended-Station Enforcement (`v0.4.0-beta.9` parity).
//!
//! Direct port of `modem/open_hf_l2/regulatory.py`.

use ohf_proto::{GearId, StreamId};

/// 47 CFR § 97.221(b) — US HF ACDS wide (>500 Hz, <=2.8 kHz) subbands (Hz).
pub const ACDS_WIDE_HF_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_585_000.0, 3_600_000.0),   // 80m
    (7_100_000.0, 7_105_000.0),   // 40m
    (10_140_000.0, 10_150_000.0), // 30m
    (14_095_000.0, 14_099_500.0), // 20m (below 14.100 IBP beacon)
    (14_100_500.0, 14_112_000.0), // 20m (above 14.100 IBP beacon)
    (18_105_000.0, 18_110_000.0), // 17m
    (21_090_000.0, 21_100_000.0), // 15m
    (24_925_000.0, 24_930_000.0), // 12m
    (28_120_000.0, 28_189_000.0), // 10m
];

/// 47 CFR § 97.305(c) — US HF RTTY/Data-only segments (Hz) where Phone (`StreamId::Voice`) is NOT authorized.
pub const HF_DATA_NO_PHONE_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_500_000.0, 3_600_000.0),   // 80m
    (7_000_000.0, 7_125_000.0),   // 40m
    (10_100_000.0, 10_150_000.0), // 30m
    (14_000_000.0, 14_150_000.0), // 20m
    (18_068_000.0, 18_110_000.0), // 17m
    (21_000_000.0, 21_200_000.0), // 15m
    (24_890_000.0, 24_930_000.0), // 12m
    (28_000_000.0, 28_300_000.0), // 10m
];

/// 47 CFR § 97.305(c) — US HF Phone/Image-only segments (Hz) where RTTY/Data is NOT authorized.
pub const HF_PHONE_NO_DATA_SEGMENTS_HZ: &[(f64, f64)] = &[
    (3_600_000.0, 4_000_000.0),   // 80m/75m
    (7_125_000.0, 7_300_000.0),   // 40m
    (14_150_000.0, 14_350_000.0), // 20m
    (18_110_000.0, 18_168_000.0), // 17m
    (21_200_000.0, 21_450_000.0), // 15m
    (24_930_000.0, 24_990_000.0), // 12m
    (28_300_000.0, 29_700_000.0), // 10m
];

/// US HF RTTY/Data segments where § 97.221(c)(2) <=500 Hz interrogation-only ACDS is authorized.
pub const HF_ACDS_NARROW_SEGMENTS_HZ: &[(f64, f64)] = &[
    (1_800_000.0, 2_000_000.0),   // 160m
    (3_500_000.0, 3_600_000.0),   // 80m
    (7_000_000.0, 7_125_000.0),   // 40m
    (10_100_000.0, 10_150_000.0), // 30m
    (14_000_000.0, 14_150_000.0), // 20m
    (18_068_000.0, 18_110_000.0), // 17m
    (21_000_000.0, 21_200_000.0), // 15m
    (24_890_000.0, 24_930_000.0), // 12m
    (28_000_000.0, 28_300_000.0), // 10m
];

/// 47 CFR § 97.203(d) — US automatically controlled HF beacon segment (10m only).
pub const HF_AUTO_BEACON_SEGMENTS_HZ: &[(f64, f64)] = &[(28_200_000.0, 28_300_000.0)];

/// 47 CFR § 97.303(h) — US 60m discrete 2.8 kHz channels (edges = center +/- 1.4 kHz; no ACDS).
pub const US_60M_CHANNELS_HZ: &[(f64, f64)] = &[
    (5_330_600.0, 5_333_400.0), // Ch 1: center 5332.0 kHz (USB dial 5330.5 kHz)
    (5_346_600.0, 5_349_400.0), // Ch 2: center 5348.0 kHz (USB dial 5346.5 kHz)
    (5_357_100.0, 5_359_900.0), // Ch 3: center 5358.5 kHz (USB dial 5357.0 kHz)
    (5_371_600.0, 5_374_400.0), // Ch 4: center 5373.0 kHz (USB dial 5371.5 kHz)
    (5_403_600.0, 5_406_400.0), // Ch 5: center 5405.0 kHz (USB dial 5403.5 kHz)
];

/// 47 CFR § 97.305(c) — US 6m CW-only segment (50.000–50.100 MHz).
pub const VHF_6M_CW_ONLY_SEGMENTS_HZ: &[(f64, f64)] = &[(50_000_000.0, 50_100_000.0)];

pub fn emission_bw_hz(gear: GearId) -> f64 {
    if gear.is_narrow() {
        500.0
    } else {
        2800.0
    }
}

pub fn rf_edges_hz(dial_hz: f64, carrier_hz: f64, gear: GearId) -> (f64, f64) {
    let center = dial_hz + carrier_hz;
    let half_bw = 0.5 * emission_bw_hz(gear);
    (center - half_bw, center + half_bw)
}

fn contained_in_any(lo_hz: f64, hi_hz: f64, segments: &[(f64, f64)]) -> bool {
    segments
        .iter()
        .any(|&(seg_lo, seg_hi)| lo_hz >= seg_lo && hi_hz <= seg_hi)
}

fn overlaps_any(lo_hz: f64, hi_hz: f64, segments: &[(f64, f64)]) -> bool {
    segments
        .iter()
        .any(|&(seg_lo, seg_hi)| hi_hz > seg_lo && lo_hz < seg_hi)
}

pub fn in_acds_wide_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, ACDS_WIDE_HF_SEGMENTS_HZ)
}

pub fn in_acds_narrow_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    if !gear.is_narrow() {
        return false;
    }
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, HF_ACDS_NARROW_SEGMENTS_HZ)
}

pub fn in_auto_beacon_subband(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    if lo >= 50_100_000.0 {
        return true;
    }
    contained_in_any(lo, hi, HF_AUTO_BEACON_SEGMENTS_HZ)
}

pub fn in_us_60m_channel(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    US_60M_CHANNELS_HZ
        .iter()
        .any(|&(seg_lo, seg_hi)| lo >= (seg_lo - 10.0) && hi <= (seg_hi + 10.0))
}

pub fn in_6m_cw_only_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, VHF_6M_CW_ONLY_SEGMENTS_HZ)
}

pub fn in_hf_data_no_phone_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, HF_DATA_NO_PHONE_SEGMENTS_HZ)
}

pub fn in_hf_phone_no_data_segment(dial_hz: f64, carrier_hz: f64, gear: GearId) -> bool {
    let (lo, hi) = rf_edges_hz(dial_hz, carrier_hz, gear);
    overlaps_any(lo, hi, HF_PHONE_NO_DATA_SEGMENTS_HZ)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxPolicyDecision {
    pub allowed: bool,
    pub reason: String,
    pub force_narrow: bool,
}

impl TxPolicyDecision {
    pub fn allow(force_narrow: bool) -> Self {
        Self {
            allowed: true,
            reason: String::new(),
            force_narrow,
        }
    }

    pub fn block(reason: impl Into<String>, force_narrow: bool) -> Self {
        Self {
            allowed: false,
            reason: reason.into(),
            force_narrow,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct TxPolicyInput<'a> {
    pub unattended: bool,
    pub narrow_locked: bool,
    pub dial_hz: Option<f64>,
    pub has_live_cat: bool,
    pub gear: GearId,
    pub carrier_hz: f64,
    pub tx_kind: &'a str,
    pub stream_id: Option<u8>,
    pub is_interrogation_reply: bool,
}

/// Check whether a proposed transmission complies with `--narrow-only`, `--unattended`, and § 97.305(c).
pub fn evaluate_tx_policy(inp: TxPolicyInput<'_>) -> TxPolicyDecision {
    let narrow = inp.gear.is_narrow();

    // 1. Hard --narrow-only lock
    if inp.narrow_locked && !narrow {
        return TxPolicyDecision::block(
            format!(
                "Wide gear {} blocked: --narrow-only ceiling is locked (<=500 Hz).",
                inp.gear.as_str()
            ),
            true,
        );
    }

    // 2. Emission-type subband separation (§ 97.305(c)): VOICE vs RTTY/Data
    let is_voice = inp.stream_id == Some(StreamId::Voice as u8);
    let is_image = inp.stream_id == Some(StreamId::Image as u8);
    if is_voice {
        if inp.unattended {
            return TxPolicyDecision::block(
                "StreamID.VOICE (phone emission) is blocked in --unattended ACDS mode (§ 97.221 / § 97.305(c)).",
                false,
            );
        }
        let Some(dial) = inp.dial_hz.filter(|&f| f > 0.0) else {
            return TxPolicyDecision::block(
                "StreamID.VOICE (phone emission) blocked: dial frequency is unknown (configure CAT or --freq-hz in an authorized phone segment per § 97.305(c)).",
                false,
            );
        };
        if in_hf_data_no_phone_segment(dial, inp.carrier_hz, inp.gear) {
            return TxPolicyDecision::block(
                format!(
                    "StreamID.VOICE (phone emission) blocked at {:.4} MHz: HF RTTY/data segment does not authorize phone (§ 97.305(c)).",
                    dial / 1e6
                ),
                false,
            );
        }
    } else if !is_image {
        if let Some(dial) = inp.dial_hz.filter(|&f| f > 0.0) {
            if in_hf_phone_no_data_segment(dial, inp.carrier_hz, inp.gear) {
                return TxPolicyDecision::block(
                    format!(
                        "Data emission ({}) blocked at {:.4} MHz: US HF phone/image subband does not authorize RTTY/data emissions (§ 97.305(c)).",
                        inp.tx_kind,
                        dial / 1e6
                    ),
                    false,
                );
            }
        }
    }

    // 2b. US 6m CW-only segment (50.000-50.100 MHz) & 60m channelized 2.8 kHz enforcement (§ 97.303(h))
    if let Some(dial) = inp.dial_hz.filter(|&f| f > 0.0) {
        if in_6m_cw_only_segment(dial, inp.carrier_hz, inp.gear) {
            return TxPolicyDecision::block(
                format!(
                    "Emission ({}) blocked at {:.4} MHz: 50.000–50.100 MHz is CW-only (§ 97.305(c)); use 50.100–54.000 MHz (e.g. 50.320 MHz).",
                    inp.tx_kind,
                    dial / 1e6
                ),
                false,
            );
        }
        if (5_300_000.0..=5_410_000.0).contains(&dial)
            && !in_us_60m_channel(dial, inp.carrier_hz, inp.gear)
        {
            return TxPolicyDecision::block(
                format!(
                    "60m emission ({}) blocked at {:.4} MHz: must stay inside one of the five 2.8 kHz US 60m channels (§ 97.303(h); USB dial 5.3305, 5.3465, 5.3570, 5.3715, or 5.4035 MHz).",
                    inp.tx_kind,
                    dial / 1e6
                ),
                false,
            );
        }
    }

    // 3. Attended / local-control mode
    if !inp.unattended {
        return TxPolicyDecision::allow(false);
    }

    // 4. Unattended mode (--unattended): live CAT dial frequency is mandatory
    let dial = match inp.dial_hz {
        Some(f) if inp.has_live_cat && f > 0.0 => f,
        _ => {
            return TxPolicyDecision::block(
                "TX blocked in --unattended mode: live CAT dial frequency is unknown or stale.",
                false,
            );
        }
    };

    // 5. Unattended beacons -> § 97.203(d) (28.200-28.300 MHz only on HF)
    if inp.tx_kind == "beacon" {
        if !in_auto_beacon_subband(dial, inp.carrier_hz, inp.gear) {
            return TxPolicyDecision::block(
                format!(
                    "Unattended beacon blocked at {:.4} MHz: 47 CFR § 97.203(d) restricts automatically controlled HF beacons to 28.200–28.300 MHz.",
                    dial / 1e6
                ),
                false,
            );
        }
        return TxPolicyDecision::allow(false);
    }

    // 6. Inside § 97.221(b) ACDS wide subbands
    if in_acds_wide_subband(dial, inp.carrier_hz, inp.gear) {
        return TxPolicyDecision::allow(false);
    }

    // 7. Outside § 97.221(b) -> § 97.221(c)(2): <= 500 Hz ONLY, and ONLY on interrogation
    if !narrow {
        return TxPolicyDecision::block(
            format!(
                "Wide gear {} blocked at {:.4} MHz in --unattended mode: outside § 97.221(b) ACDS wide subbands, bandwidth is capped at 500 Hz (§ 97.221(c)(2)).",
                inp.gear.as_str(),
                dial / 1e6
            ),
            true,
        );
    }
    if !in_acds_narrow_subband(dial, inp.carrier_hz, inp.gear) {
        return TxPolicyDecision::block(
            format!(
                "Unattended TX blocked at {:.4} MHz: outside US HF RTTY/data subbands authorized under § 97.221.",
                dial / 1e6
            ),
            true,
        );
    }
    if !inp.is_interrogation_reply {
        return TxPolicyDecision::block(
            format!(
                "Unsolicited unattended TX ({}) blocked at {:.4} MHz: outside § 97.221(b), § 97.221(c)(2) permits transmitting only when responding to interrogation.",
                inp.tx_kind,
                dial / 1e6
            ),
            true,
        );
    }

    TxPolicyDecision::allow(true)
}
