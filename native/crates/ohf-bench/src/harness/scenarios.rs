//! Canonical 12-scenario closed-loop two-station HF QSO benchmark suite.

use crate::channel::{ChannelPreset, PaPreset, PathProfile, QrnPreset, QsbProfile};
use crate::harness::runner::QsoScenario;

/// Build the full 12-scenario canonical benchmark matrix.
pub fn canonical_scenarios() -> Vec<QsoScenario> {
    vec![
        // 1. High-SNR AWGN: exercises G5 -> G7 ramp & peak DATA_BURST framing ceiling
        QsoScenario {
            name: "awgn_high_28db".to_owned(),
            description: "High-SNR AWGN (+28 dB PEP, Tier 1 Class AB) — peak G6/G7 ramp & burst framing".to_owned(),
            a_to_b: PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 20_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 120.0,
            seed: 1001,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 2. Mid-SNR AWGN: exercises clean G3/G4 operation
        QsoScenario {
            name: "awgn_mid_18db".to_owned(),
            description: "Mid-SNR AWGN (+18 dB PEP, Tier 1 Class AB) — clean G3/G4 ACM stability".to_owned(),
            a_to_b: PathProfile::new(18.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(18.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 12_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 120.0,
            seed: 1002,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 3. Weak-signal AWGN: exercises G1/G0 survival floor
        QsoScenario {
            name: "awgn_weak_5db".to_owned(),
            description: "Weak-signal AWGN (+5 dB PEP, Tier 1 Class AB) — G1/G0 survival floor".to_owned(),
            a_to_b: PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(5.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 1_500,
            dial_freq_hz: 7_088_000.0,
            ack_timeout_sec: 6.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 180.0,
            seed: 1003,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 4. ITU-R F.1487 Quiet (0.5 ms, 0.1 Hz)
        QsoScenario {
            name: "itur_quiet_22db".to_owned(),
            description: "ITU-R F.1487 Quiet (0.5 ms, 0.1 Hz) at +22 dB PEP — slow notches + Turbo-FDE".to_owned(),
            a_to_b: PathProfile::new(22.0, ChannelPreset::Quiet, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(22.0, ChannelPreset::Quiet, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 12_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 180.0,
            seed: 1004,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 5. ITU-R F.1487 Moderate (1.0 ms, 0.5 Hz) — core mid-latitude skywave workhorse
        QsoScenario {
            name: "itur_moderate_20db".to_owned(),
            description: "ITU-R F.1487 Moderate (1.0 ms, 0.5 Hz) at +20 dB PEP — mid-lat skywave workhorse".to_owned(),
            a_to_b: PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(20.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 10_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 200.0,
            seed: 1005,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 6. ITU-R F.1487 Disturbed (2.0 ms, 1.0 Hz)
        QsoScenario {
            name: "itur_disturbed_18db".to_owned(),
            description: "ITU-R F.1487 Disturbed (2.0 ms, 1.0 Hz) at +18 dB PEP — multipath + IR-HARQ".to_owned(),
            a_to_b: PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(18.0, ChannelPreset::Disturbed, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 6_000,
            dial_freq_hz: 7_088_000.0,
            ack_timeout_sec: 6.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 220.0,
            seed: 1006,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 7. Disturbed 40m NVIS (4.0 ms, 3.0 Hz)
        QsoScenario {
            name: "nvis_40m_3hz_20db".to_owned(),
            description: "Disturbed 40m NVIS (4.0 ms, 3.0 Hz) at +20 dB PEP — fast Doppler vs high SNR".to_owned(),
            a_to_b: PathProfile::new(20.0, ChannelPreset::Nvis, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(20.0, ChannelPreset::Nvis, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 5_000,
            dial_freq_hz: 7_088_000.0,
            ack_timeout_sec: 6.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 240.0,
            seed: 1007,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 8. Severe Auroral Flutter (4.0 ms, 6.0 Hz)
        QsoScenario {
            name: "auroral_6hz_22db".to_owned(),
            description: "Severe Auroral Flutter (4.0 ms, 6.0 Hz) at +22 dB PEP — extreme Doppler stress".to_owned(),
            a_to_b: PathProfile::new(22.0, ChannelPreset::Auroral, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(22.0, ChannelPreset::Auroral, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 3_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 6.0,
            max_harq_attempts: 5,
            max_link_timeouts: 5,
            cw_id_enabled: false,
            max_sim_sec: 260.0,
            seed: 1008,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 9. Summer 40m Impulsive QRN (Middleton Class A)
        QsoScenario {
            name: "summer_40m_qrn_18db".to_owned(),
            description: "Moderate + Summer 40m Middleton Class A QRN at +18 dB PEP — adaptive blanker".to_owned(),
            a_to_b: PathProfile::new(18.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::Summer40m),
            b_to_a: PathProfile::new(18.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qrn(QrnPreset::Summer40m),
            narrow_only: false,
            payload_bytes: 8_000,
            dial_freq_hz: 7_088_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 200.0,
            seed: 1009,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 10. Asymmetric ERP (100 W Yagi forward vs 10 W QRP dipole reverse)
        QsoScenario {
            name: "asymmetric_100w_vs_qrp".to_owned(),
            description: "Asymmetric path: +22 dB PEP A->B vs +9 dB PEP B->A — SACK bottleneck stress".to_owned(),
            a_to_b: PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            b_to_a: PathProfile::new(9.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb),
            narrow_only: false,
            payload_bytes: 8_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 220.0,
            seed: 1010,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 11. Deep 14 dB QSB Fade Survival + Recovery
        QsoScenario {
            name: "qsb_deep_fade_survival".to_owned(),
            description: "Moderate +22 dB PEP with sudden -14 dB step fade (t=12..26s) + recovery".to_owned(),
            a_to_b: PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qsb(QsbProfile::StepFade {
                    start_sec: 12.0,
                    duration_sec: 14.0,
                    drop_db: 14.0,
                }),
            b_to_a: PathProfile::new(22.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_qsb(QsbProfile::StepFade {
                    start_sec: 12.0,
                    duration_sec: 14.0,
                    drop_db: 14.0,
                }),
            narrow_only: false,
            payload_bytes: 10_000,
            dial_freq_hz: 14_105_000.0,
            ack_timeout_sec: 5.0,
            max_harq_attempts: 5,
            max_link_timeouts: 5,
            cw_id_enabled: false,
            max_sim_sec: 240.0,
            seed: 1011,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
        // 12. 500 Hz Narrowband Crowded Band (30m / ACDS G0..N3)
        QsoScenario {
            name: "narrow_500hz_moderate".to_owned(),
            description: "500 Hz Narrowband (G0..N3) Moderate at +14 dB PEP — 30m / §97.221(c)(2) ACDS".to_owned(),
            a_to_b: PathProfile::new(14.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            b_to_a: PathProfile::new(14.0, ChannelPreset::Moderate, PaPreset::Tier1ClassAb)
                .with_occ_bw(400.0),
            narrow_only: true,
            payload_bytes: 1_800,
            dial_freq_hz: 10_133_000.0,
            ack_timeout_sec: 8.0,
            max_harq_attempts: 5,
            max_link_timeouts: 4,
            cw_id_enabled: false,
            max_sim_sec: 240.0,
            seed: 1012,
            empirical_a_to_b: None,
            empirical_b_to_a: None,
        },
    ]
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

/// Look up one canonical scenario by exact name (case-insensitive).
pub fn scenario_by_name(name: &str) -> Option<QsoScenario> {
    let target = name.trim().to_ascii_lowercase();
    canonical_scenarios()
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(&target))
}
