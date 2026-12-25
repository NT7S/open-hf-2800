//! Tiered closed-loop two-station HF QSO benchmark suites:
//!
//! - `fast` (4 smoke scenarios, ~8 s) — routine CI `cargo test --release`
//! - `core` / `full` (12 canonical scenarios, ~26 s) — standard baseline & regression gate
//! - `stress` (6 hardware/propagation/QRM stress scenarios, ~20 s) — periodic QSB, overdriven ALC,
//!   CFO/SRO/hum shack stress, wide->G0 fallback, narrow 2.2 kHz IF filter, and in-band CW QRM
//! - `extended` (all 27 scenarios: 12 core + 6 stress + 9 additional real-world scenarios, ~80 s) —
//!   comprehensive baseline including G6/G7 peak AWGN, PureSignal/DPD, severe 80m thunderstorm QRN,
//!   5 ms long-path echo, weak 500 Hz POTA/SOTA, LBT QRM busy hold, § 97.119 CW ID compliance, and
//!   bidirectional chat preemption during file transfer.

use crate::channel::{ChannelConfig, ChannelPreset, PaPreset, PathProfile, QrnPreset, QsbProfile};
use crate::harness::runner::QsoScenario;

#[allow(clippy::too_many_arguments)]
fn make_scenario(
    name: &str,
    description: &str,
    a_to_b: PathProfile,
    b_to_a: PathProfile,
    narrow_only: bool,
    payload_bytes: usize,
    dial_freq_hz: f64,
    ack_timeout_sec: f64,
    max_harq_attempts: u32,
    max_link_timeouts: u32,
    max_sim_sec: f64,
    seed: u64,
) -> QsoScenario {
    QsoScenario {
        name: name.to_owned(),
        description: description.to_owned(),
        a_to_b,
        b_to_a,
        narrow_only,
        payload_bytes,
        dial_freq_hz,
        ack_timeout_sec,
        max_harq_attempts,
        max_link_timeouts,
        cw_id_enabled: false,
        id_interval_sec: None,
        reverse_chat_msgs: Vec::new(),
        max_sim_sec,
        seed,
        acm_mode_a: ohf_l2::AcmMode::Classic,
        acm_mode_b: ohf_l2::AcmMode::Classic,
        empirical_a_to_b: None,
        empirical_b_to_a: None,
    }
}

/// Build the 12 canonical core benchmark scenarios (`--suite core` / `--suite full`).
pub fn canonical_scenarios() -> Vec<QsoScenario> {
    vec![
        // 1. High-SNR AWGN: exercises G5 -> G7 ramp & peak DATA_BURST framing ceiling
        make_scenario(
            "awgn_high_28db",
            "High-SNR AWGN (+28 dB PEP, Tier 1 Class AB) — peak G6/G7 ramp & burst framing",
            PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            false,
            20_000,
            14_105_000.0,
            5.0,
            5,
            4,
            120.0,
            1001,
        ),
        // 2. Mid-SNR AWGN: exercises clean G3/G4 operation
        make_scenario(
            "awgn_mid_18db",
            "Mid-SNR AWGN (+18 dB PEP, Tier 1 Class AB) — clean G3/G4 ACM stability",
            PathProfile::new(18.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            PathProfile::new(18.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            false,
            12_000,
            14_105_000.0,
            5.0,
            5,
            4,
            120.0,
            1002,
        ),
        // 3. Weak-signal AWGN: exercises G1/G0 survival floor
        make_scenario(
            "awgn_weak_5db",
            "Weak-signal AWGN (+5 dB PEP, Tier 1 Class AB) — G1/G0 survival floor",
            PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            false,
            1_500,
            7_088_000.0,
            6.0,
            5,
            4,
            180.0,
            1003,
        ),
        // 4. ITU-R F.1487 Quiet (0.5 ms, 0.1 Hz)
        make_scenario(
            "itur_quiet_22db",
            "ITU-R F.1487 Quiet (0.5 ms, 0.1 Hz) at +22 dB PEP — slow notches + Turbo-FDE",
            PathProfile::new(22.0, ChannelPreset::Quiet, PaPreset::Tier1ClassAb),
            PathProfile::new(22.0, ChannelPreset::Quiet, PaPreset::Tier1ClassAb),
            false,
            12_000,
            14_105_000.0,
            5.0,
            5,
            4,
            180.0,
            1004,
        ),
        // 5. ITU-R F.1487 Moderate (1.0 ms, 0.5 Hz) — core mid-latitude skywave workhorse
        make_scenario(
            "itur_moderate_20db",
            "ITU-R F.1487 Moderate (1.0 ms, 0.5 Hz) at +20 dB PEP — mid-lat skywave workhorse",
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            false,
            10_000,
            14_105_000.0,
            5.0,
            5,
            4,
            200.0,
            1005,
        ),
        // 6. ITU-R F.1487 Disturbed (2.0 ms, 1.0 Hz)
        make_scenario(
            "itur_disturbed_18db",
            "ITU-R F.1487 Disturbed (2.0 ms, 1.0 Hz) at +18 dB PEP — multipath + IR-HARQ",
            PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb),
            PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb),
            false,
            6_000,
            7_088_000.0,
            6.0,
            5,
            4,
            220.0,
            1006,
        ),
        // 7. Disturbed 40m NVIS (4.0 ms, 3.0 Hz)
        make_scenario(
            "nvis_40m_3hz_20db",
            "Disturbed 40m NVIS (4.0 ms, 3.0 Hz) at +20 dB PEP — fast Doppler vs high SNR",
            PathProfile::new(20.0, ChannelPreset::Nvis, PaPreset::Tier1ClassAb),
            PathProfile::new(20.0, ChannelPreset::Nvis, PaPreset::Tier1ClassAb),
            false,
            5_000,
            7_088_000.0,
            6.0,
            5,
            4,
            240.0,
            1007,
        ),
        // 8. Severe Auroral Flutter (4.0 ms, 6.0 Hz)
        make_scenario(
            "auroral_6hz_22db",
            "Severe Auroral Flutter (4.0 ms, 6.0 Hz) at +22 dB PEP — extreme Doppler stress",
            PathProfile::new(22.0, ChannelPreset::Auroral, PaPreset::Tier1ClassAb),
            PathProfile::new(22.0, ChannelPreset::Auroral, PaPreset::Tier1ClassAb),
            false,
            3_000,
            14_105_000.0,
            6.0,
            5,
            5,
            260.0,
            1008,
        ),
        // 9. Summer 40m Impulsive QRN (Middleton Class A)
        make_scenario(
            "summer_40m_qrn_18db",
            "Moderate + Summer 40m Middleton Class A QRN at +18 dB PEP — adaptive blanker",
            PathProfile::new(18.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::Summer40m),
            PathProfile::new(18.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::Summer40m),
            false,
            8_000,
            7_088_000.0,
            5.0,
            5,
            4,
            200.0,
            1009,
        ),
        // 10. Asymmetric ERP (100 W Yagi forward vs 10 W QRP dipole reverse)
        make_scenario(
            "asymmetric_100w_vs_qrp",
            "Asymmetric path: +22 dB PEP A->B vs +9 dB PEP B->A — SACK bottleneck stress",
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            PathProfile::new(9.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            false,
            8_000,
            14_105_000.0,
            5.0,
            5,
            4,
            220.0,
            1010,
        ),
        // 11. Deep 14 dB QSB Fade Survival + Recovery
        make_scenario(
            "qsb_deep_fade_survival",
            "Moderate +22 dB PEP with sudden -14 dB step fade (t=12..26s) + recovery",
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::StepFade {
                    start_sec: 12.0,
                    duration_sec: 14.0,
                    drop_db: 14.0,
                },
            ),
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::StepFade {
                    start_sec: 12.0,
                    duration_sec: 14.0,
                    drop_db: 14.0,
                },
            ),
            false,
            10_000,
            14_105_000.0,
            5.0,
            5,
            5,
            240.0,
            1011,
        ),
        // 12. 500 Hz Narrowband Crowded Band (30m / ACDS G0..N3)
        make_scenario(
            "narrow_500hz_moderate",
            "500 Hz Narrowband (G0..N3) Moderate at +14 dB PEP — 30m / §97.221(c)(2) ACDS",
            PathProfile::new(14.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            PathProfile::new(14.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            true,
            1_800,
            10_133_000.0,
            8.0,
            5,
            4,
            240.0,
            1012,
        ),
    ]
}

/// Top 6 high-impact hardware, propagation, and QRM stress scenarios (`--suite stress`).
pub fn stress_scenarios() -> Vec<QsoScenario> {
    vec![
        // S1. Continuous sinusoidal QSB (Faraday rotation): checks ACM phase-lag hunting
        make_scenario(
            "periodic_qsb_20s",
            "Moderate +22 dB PEP with continuous 12 dB p-p sinusoidal QSB (20 s period)",
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::Sinusoidal {
                    depth_db: 12.0,
                    period_sec: 20.0,
                    phase_rad: 0.4,
                },
            ),
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::Sinusoidal {
                    depth_db: 12.0,
                    period_sec: 20.0,
                    phase_rad: 0.4,
                },
            ),
            false,
            10_000,
            14_105_000.0,
            5.0,
            5,
            5,
            240.0,
            2001,
        ),
        // S2. Overdriven ALC PA (+28 dB PEP AWGN): checks PA linearity cap & automated diagnosis
        make_scenario(
            "overdriven_alc_pa_28db",
            "Overdriven ALC PA (+28 dB PEP AWGN) — hardware EVM cap & automated TX diagnosis",
            PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc),
            PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc),
            false,
            12_000,
            14_105_000.0,
            5.0,
            5,
            4,
            160.0,
            2002,
        ),
        // S3. Older rig + cheap USB soundcard: +/-180 Hz CFO, +/-120 ppm SRO, 60 Hz hum + Moderate
        make_scenario(
            "cfo_sro_hum_shack_stress",
            "Shack impairment stress: +180 Hz CFO, +120 ppm SRO, 60 Hz hum + Moderate +20 dB",
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_cfo_sro(180.0, 120.0)
                .with_hum(60.0, 0.12),
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_cfo_sro(-180.0, -120.0)
                .with_hum(60.0, 0.12),
            false,
            8_000,
            7_088_000.0,
            5.0,
            5,
            4,
            220.0,
            2003,
        ),
        // S4. Weak-signal wide -> G0 400-baud narrowband auto-fallback & recovery
        make_scenario(
            "sub_zero_g0_fallback",
            "Wide->G0 narrowband fallback & recovery (+5 dB PEP AWGN with -9 dB deep fade t=6..40 s)",
            PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::StepFade {
                    start_sec: 6.0,
                    duration_sec: 34.0,
                    drop_db: 9.0,
                },
            ),
            PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb).with_qsb(
                QsbProfile::StepFade {
                    start_sec: 6.0,
                    duration_sec: 34.0,
                    drop_db: 9.0,
                },
            ),
            false,
            1_000,
            7_088_000.0,
            7.0,
            5,
            6,
            300.0,
            2004,
        ),
        // S5. Misconfigured narrow 2.2 kHz SSB IF passband filter (band-edge roll-off + group delay)
        make_scenario(
            "narrow_if_filter_2200hz",
            "Misconfigured 2.2 kHz SSB IF filter (4th-order Butterworth, -80 Hz offset) + Moderate +22 dB",
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_if_filter(2200.0, -80.0),
            PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_if_filter(2200.0, -80.0),
            false,
            8_000,
            14_105_000.0,
            5.0,
            5,
            4,
            220.0,
            2005,
        ),
        // S6. Active in-band 18 WPM CW interferer inside the 2.8 kHz passband
        make_scenario(
            "inband_cw_qrm",
            "In-band 18 WPM CW QRM (+420 Hz offset, +10 dB SIR vs PEP) + Moderate +20 dB",
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_cw_qrm(420.0, 10.0, 18.0),
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_cw_qrm(-380.0, 10.0, 18.0),
            false,
            6_000,
            7_088_000.0,
            5.0,
            5,
            5,
            240.0,
            2006,
        ),
    ]
}

/// Additional 9 real-world scenarios included in `--suite extended` (complete 27-scenario matrix).
pub fn backlog_scenarios() -> Vec<QsoScenario> {
    let longpath_ch = ChannelConfig {
        name: "Trans-Equatorial Long-Path (5.0 ms, 0.8 Hz)".to_owned(),
        delays_ms: vec![0.0, 5.0],
        doppler_spread_hz: 0.8,
        path_powers: vec![0.55, 0.45],
        fading: true,
        num_sinusoids: 64,
    };

    let mut cw_id_sc = make_scenario(
        "part97_cw_id_compliance",
        "§ 97.119 periodic + EOT CW ID overhead (35 s interval) on Moderate +20 dB PEP",
        PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
        PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
        false,
        12_000,
        14_105_000.0,
        5.0,
        5,
        4,
        220.0,
        3006,
    );
    cw_id_sc.cw_id_enabled = true;
    cw_id_sc.id_interval_sec = Some(35.0);

    let mut bidir_sc = make_scenario(
        "bidirectional_chat_during_file",
        "Bidirectional QSO: A->B 8 KB file with periodic B->A urgent chat preemption",
        PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
        PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
        false,
        8_000,
        14_105_000.0,
        5.0,
        5,
        4,
        220.0,
        3007,
    );
    bidir_sc.reverse_chat_msgs = vec![
        (5.0, "QSL NT7S solid copy here in Seattle, file coming in clean!".to_owned()),
        (16.0, "WX overcast 52F, running 50W into dipole, 73 de W7AW".to_owned()),
        (28.0, "Standing by for end of transfer.".to_owned()),
    ];

    vec![
        // B1. Tier 2 PureSignal / DPD PA at +24 dB PEP Moderate (apples-to-apples PEP efficiency)
        make_scenario(
            "puresignal_dpd_24db",
            "Tier 2 PureSignal/DPD PA (+24 dB PEP Moderate) — lower OBO PEP-efficiency gain",
            PathProfile::new(24.0, ChannelPreset::Moderate, PaPreset::Tier2Dpd),
            PathProfile::new(24.0, ChannelPreset::Moderate, PaPreset::Tier2Dpd),
            false,
            12_000,
            14_105_000.0,
            5.0,
            5,
            4,
            180.0,
            3001,
        ),
        // B2. Severe 80m/160m Thunderstorm QRN (A=0.01, gamma=0.01) + Disturbed fading
        make_scenario(
            "severe_storm_80m_qrn",
            "Severe 80m Thunderstorm QRN (A=0.01, gamma=0.01) + Disturbed +18 dB PEP",
            PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::SevereStorm),
            PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::SevereStorm),
            false,
            6_000,
            3_588_000.0,
            6.0,
            5,
            5,
            240.0,
            3002,
        ),
        // B3. Long-path / trans-equatorial 5.0 ms delay spread past the wide 4.58 ms equalizer horizon
        make_scenario(
            "longpath_echo_5ms",
            "Long-path 5.0 ms echo (0.8 Hz Doppler) at +20 dB PEP — exceeds wide 4.58 ms EQ, holds G0",
            PathProfile::new(20.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb)
                .with_channel(longpath_ch.clone()),
            PathProfile::new(20.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb)
                .with_channel(longpath_ch),
            false,
            400,
            14_105_000.0,
            6.0,
            5,
            6,
            360.0,
            3003,
        ),
        // B4. Weak-signal 500 Hz POTA/SOTA QRP (+5 dB PEP Moderate -> N1/G0 survival floor)
        make_scenario(
            "weak_500hz_pota_qrp",
            "Weak 500 Hz POTA/SOTA QRP (+5 dB PEP Moderate) — N1 <-> G0 narrow survival floor",
            PathProfile::new(5.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            PathProfile::new(5.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            true,
            800,
            10_133_000.0,
            9.0,
            5,
            5,
            300.0,
            3004,
        ),
        // B5. External QRM / pre-connect LBT busy-channel hold (15 s CONNECT busy window, #62 / #140)
        make_scenario(
            "lbt_qrm_busy_hold",
            "Moderate +20 dB held by 15 s pre-connect external QRM busy window (t=0..15 s)",
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_busy_windows(vec![(0.0, 15.0)]),
            PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_busy_windows(vec![(0.0, 15.0)]),
            false,
            8_000,
            14_105_000.0,
            5.0,
            5,
            5,
            220.0,
            3005,
        ),
        // B6. § 97.119 CW Station ID compliance air-time tax
        cw_id_sc,
        // B7. Bidirectional QSO: urgent reverse chat during file transfer
        bidir_sc,
        // B8. Peak G6/G7 AWGN (+34 dB PEP Class AB -> +26.7 dB RX SNR) — verifies top-gear ~6-7 kbps raw ceiling
        make_scenario(
            "awgn_g7_34db",
            "Peak-SNR AWGN (+34 dB PEP Class AB -> +26.7 dB RX SNR) — verifies G6/G7 ~6-7 kbps raw ceiling",
            PathProfile::new(34.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            PathProfile::new(34.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            false,
            32_000,
            14_105_000.0,
            5.0,
            5,
            4,
            120.0,
            3008,
        ),
        // B9. Asymmetric 20m skywave (weak dipole A->B +4 dB PEP vs strong beam B->A +22 dB PEP):
        // models real 20m NT7S-2 <-> K5PO QSO (N1 weak-skywave bridge + asymmetric G1 SACK upgrade).
        {
            let mut sc = make_scenario(
                "asymmetric_skywave_qrp_to_beam",
                "Asymmetric 20m skywave: weak dipole A->B (+4 dB PEP Mod) vs strong beam B->A (+22 dB PEP Mod)",
                PathProfile::new(4.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
                PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
                false,
                960,
                14_115_000.0,
                6.0,
                5,
                5,
                360.0,
                3009,
            );
            sc.reverse_chat_msgs = vec![
                (85.0, "QSL NT7S-2 solid copy on the beam, file coming through!".to_owned()),
            ];
            sc
        },
    ]
}

/// Complete 27-scenario extended matrix (`--suite extended`: 12 core + 6 stress + 9 backlog).
pub fn extended_scenarios() -> Vec<QsoScenario> {
    let mut all = canonical_scenarios();
    all.extend(stress_scenarios());
    all.extend(backlog_scenarios());
    all
}

/// Fast 4-scenario subset suitable for routine `cargo test --release` CI runs (~5–10 s on `random`).
pub fn fast_smoke_scenarios() -> Vec<QsoScenario> {
    let all = canonical_scenarios();
    let keep = [
        "awgn_high_28db",
        "itur_moderate_20db",
        "summer_40m_qrn_18db",
        "narrow_500hz_moderate",
    ];
    all.into_iter()
        .filter(|s| keep.contains(&s.name.as_str()))
        .map(|mut s| {
            // Trim payload slightly for ultra-fast CI smoke runtime while preserving ACM ramp
            s.payload_bytes = (s.payload_bytes / 2).max(1_000);
            s
        })
        .collect()
}

/// Look up any scenario across all 27 suites (`core`, `stress`, `backlog`) by exact name.
pub fn scenario_by_name(name: &str) -> Option<QsoScenario> {
    let target = name.trim().to_ascii_lowercase();
    extended_scenarios()
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(&target))
}
