//! 4-rung Gap-to-Capacity mathematical invariants: Shannon fading Jensen inequality,
//! PPV finite-blocklength bounds, Genie-PHY/L2 ordering, Doppler gear-capping, and UW helpers.

use num_complex::Complex64;
use ohf_bench::capacity::{
    effective_eb_n0_db, evaluate_genie_ceilings, exact_burst_duration_sec, ohf_ppv_ceiling_bps,
    shannon_awgn_bps, shannon_fading_bps, shannon_from_h_profile_db,
};
use ohf_phy::{doppler_hz_from_coherence, summarize_h_profile_db, H_PROFILE_BINS};
use ohf_proto::GearId;

#[test]
fn shannon_fading_obeys_jensen_inequality_and_matches_awgn_when_flat() {
    let flat = vec![1.0; 64];
    let c_awgn = shannon_awgn_bps(2400.0, 15.0);
    let c_flat = shannon_fading_bps(2400.0, 15.0, &flat);
    assert!((c_awgn - c_flat).abs() < 1e-9);

    // Deep selective notch with identical mean power must have strictly lower capacity (Jensen)
    let mut notched = vec![1.0; 64];
    for (i, slot) in notched.iter_mut().enumerate() {
        *slot = if i % 4 == 0 { 0.05 } else { 1.3167 };
    }
    let c_notched = shannon_fading_bps(2400.0, 15.0, &notched);
    assert!(
        c_notched < c_awgn,
        "selective fading capacity ({c_notched:.1}) must be < flat AWGN ({c_awgn:.1})"
    );

    // Profile dB version matches flat AWGN when all bins are 0 dB
    let zero_prof = vec![0.0_f32; 16];
    let c_prof = shannon_from_h_profile_db(2400.0, 15.0, 2400.0, &zero_prof);
    assert!((c_prof - c_awgn).abs() < 1e-6);
}

#[test]
fn ppv_finite_blocklength_and_genie_ceilings_are_strictly_ordered() {
    let mut prev_ppv = 0.0;
    for snr_db in [0.0, 6.0, 12.0, 18.0, 24.0] {
        let c_sh = shannon_awgn_bps(2400.0, snr_db);
        let c_ppv = ohf_ppv_ceiling_bps(false, snr_db, &[]);
        assert!(c_ppv > 0.0 && c_ppv < c_sh);
        assert!(c_ppv > prev_ppv);
        prev_ppv = c_ppv;

        let ge = evaluate_genie_ceilings(snr_db, None, 0.0, 0.0, false, 0.25, 0.015, GearId::G1);
        assert!(
            ge.genie_l2_bps <= ge.genie_phy_bps + 1e-6,
            "Genie-L2 ({:.1}) must not exceed Genie-PHY ({:.1})",
            ge.genie_l2_bps,
            ge.genie_phy_bps
        );
        assert!(
            ge.genie_phy_bps <= c_ppv + 1e-6,
            "Genie-PHY ({:.1}) must not exceed PPV ({:.1}) at {snr_db} dB",
            ge.genie_phy_bps,
            c_ppv
        );
        assert!(
            ge.genie_phy_bps <= c_sh + 1e-6,
            "Genie-PHY ({:.1}) must not exceed Shannon ({:.1}) at {snr_db} dB",
            ge.genie_phy_bps,
            c_sh
        );
    }

    // Full wide & narrow, AWGN & fading sweep (-18..=+35 dB): enforce strict
    // Genie-L2 <= Genie-PHY <= PPV <= Shannon ordering everywhere so no cliff/burst update can invert bounds.
    for narrow_only in [false, true] {
        let occ_bw = if narrow_only { 400.0 } else { 2400.0 };
        let bw_shift_db = if narrow_only {
            0.0
        } else {
            10.0 * (2500.0_f64 / occ_bw).log10()
        };
        for &(tau_ms, dop_hz) in &[(0.0, 0.0), (1.0, 1.0), (2.0, 3.0)] {
            let mut snr = -18.0_f64;
            while snr <= 35.0 {
                let rev_ctrl = if narrow_only {
                    if snr < 6.5 { GearId::G0 } else { GearId::N1 }
                } else if snr >= 8.0 {
                    GearId::G2
                } else {
                    GearId::G1
                };
                let c_sh = shannon_awgn_bps(occ_bw, snr + bw_shift_db);
                let c_ppv = ohf_ppv_ceiling_bps(narrow_only, snr + bw_shift_db, &[]);
                let ge = evaluate_genie_ceilings(
                    snr, None, tau_ms, dop_hz, narrow_only, 0.25, 0.015, rev_ctrl,
                );
                assert!(
                    ge.genie_l2_bps <= ge.genie_phy_bps + 1e-6,
                    "narrow={narrow_only} tau={tau_ms} dop={dop_hz} snr={snr}: L2 {:.1} > PHY {:.1}",
                    ge.genie_l2_bps,
                    ge.genie_phy_bps
                );
                assert!(
                    ge.genie_phy_bps <= c_ppv + 1e-6,
                    "narrow={narrow_only} tau={tau_ms} dop={dop_hz} snr={snr}: PHY {:.1} > PPV {:.1}",
                    ge.genie_phy_bps,
                    c_ppv
                );
                assert!(
                    c_ppv <= c_sh + 1e-6,
                    "narrow={narrow_only} snr={snr}: PPV {:.1} > Shannon {:.1}",
                    c_ppv,
                    c_sh
                );
                snr += 2.0;
            }
        }
    }

    // Eb/N0 sanity check: at 2500 bps in 2500 Hz BW, Eb/N0 == SNR
    let eb = effective_eb_n0_db(10.0, 2500.0, 2500.0).unwrap();
    assert!((eb - 10.0).abs() < 1e-9);
}

#[test]
fn genie_model_caps_high_order_gears_under_severe_nvis_and_auroral_doppler() {
    // High SNR (+28 dB, well above G7 upshift 25.5 dB) on AWGN -> picks G7
    let g_awgn = evaluate_genie_ceilings(28.0, None, 0.0, 0.0, false, 0.25, 0.015, GearId::G1);
    assert_eq!(g_awgn.optimal_gear, GearId::G7);

    // Same +28 dB SNR under 6 Hz Severe Auroral flutter -> caps down to G1..G3 (never G6/G7!)
    let g_aur = evaluate_genie_ceilings(28.0, None, 2.0, 6.0, false, 0.25, 0.015, GearId::G1);
    assert!(
        matches!(g_aur.optimal_gear, GearId::G1 | GearId::G2 | GearId::G3),
        "Auroral 6 Hz should cap gear to G1..G3, got {:?}",
        g_aur.optimal_gear
    );
    assert!(g_aur.genie_l2_bps < g_awgn.genie_l2_bps * 0.5);

    // Exact burst duration check: matches real HarqPhyModem::encode_harq_burst across all
    // Phase B split-geometry narrow gears (N0=32/16, N2H=40/16, N1H/N4/N5=48/16) and wide G4.
    let phy = ohf_phy::HarqPhyModem::default();
    for (gear, pay_len) in [
        (GearId::G4, 3250usize),
        (GearId::G0, 112),
        (GearId::N0, 304),
        (GearId::N1, 408),
        (GearId::N1H, 820),
        (GearId::N2H, 1440),
        (GearId::N4, 1920),
        (GearId::N5, 2880),
    ] {
        let payload = vec![0x5Au8; pay_len];
        for rv in [0u8, 1] {
            let tx = phy
                .encode_harq_burst_default(&payload, gear, "NT7S", 1, rv)
                .expect("encode burst");
            let pred = exact_burst_duration_sec(gear, pay_len, rv);
            assert!(
                (pred - tx.duration_sec).abs() < 1e-6,
                "{gear:?} rv{rv} len={pay_len}: exact_burst_duration_sec={pred:.6}s != encode={:.6}s",
                tx.duration_sec
            );
        }
    }
}

#[test]
fn uw_profile_summary_and_doppler_coherence_inversion_are_accurate() {
    // Known Gaussian Doppler R(dt) = exp(-2*pi^2 * sigma_f^2 * dt^2), f_d = 2*sigma_f
    let dt = 128.0 / 2400.0;
    let true_fd = 2.5;
    let sigma_f = true_fd * 0.5;
    let coh = (-2.0 * std::f64::consts::PI.powi(2) * sigma_f * sigma_f * dt * dt).exp();
    let est_fd = doppler_hz_from_coherence(coh, dt);
    assert!(
        (est_fd - true_fd).abs() < 1e-6,
        "expected {true_fd}, got {est_fd}"
    );
    assert_eq!(doppler_hz_from_coherence(1.0, dt), 0.0);

    // Flat H(f) -> 16 zero-dB bins
    let h_flat = vec![Complex64::new(2.0, 0.0); 4 * 128];
    let prof = summarize_h_profile_db(&h_flat, 4, 128, H_PROFILE_BINS);
    assert_eq!(prof.len(), H_PROFILE_BINS);
    assert!(prof.iter().all(|&v| v.abs() < 1e-6));
}
