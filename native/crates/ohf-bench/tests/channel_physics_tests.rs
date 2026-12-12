//! RF channel physics, Rapp PA calibration, QRN statistics, and propagation/SWPC unit tests.

use num_complex::Complex64;
use ohf_bench::channel::{
    add_cw_qrm, apply_if_passband_filter, apply_rapp_pa, generate_noise, if_filter_power_response,
    pep_noise_variance_per_sample, ChannelPreset, CwQrmConfig, IfFilterConfig, PaPreset, QrnPreset,
    QsbProfile, Rng64, WattersonPath,
};
use ohf_phy::HarqPhyModem;
use ohf_proto::GearId;
use ohf_bench::prop::{
    geomagnetic_latitude_deg, great_circle_km_and_midpoint, noise_floor_dbm, parse_maidenhead,
    parse_space_weather_str, predict_propagation_envelope, NoiseEnvironment, PropagationQuery,
    SpaceWeatherSnapshot,
};

#[test]
fn watterson_fading_conserves_mean_power_and_tracks_continuous_phase() {
    let mut rng = Rng64::from_seed(42);
    let path = WattersonPath::new(ChannelPreset::Moderate.config(), &mut rng);
    assert!((path.rms_delay_spread_ms() - 0.5).abs() < 1e-6);

    // Average instantaneous channel power over 200 seconds should be near 1.0
    let mut p_sum = 0.0;
    let n = 4000;
    for i in 0..n {
        let t = (i as f64) * 0.05;
        let p = path.tap_gain_at(0, t).norm_sqr() + path.tap_gain_at(1, t).norm_sqr();
        p_sum += p;
    }
    let mean_p = p_sum / (n as f64);
    assert!(
        (0.80..=1.20).contains(&mean_p),
        "expected unit mean Watterson power, got {mean_p:.3}"
    );

    // Continuity across adjacent bursts: gain at end of burst 1 == gain at start of burst 2
    let g_end = path.tap_gain_at(0, 5.0);
    let g_next = path.tap_gain_at(0, 5.0001);
    assert!((g_end - g_next).norm() < 0.01);
}

#[test]
fn middleton_class_a_preserves_total_power_and_exhibits_high_kurtosis() {
    let mut rng = Rng64::from_seed(777);
    let sigma2 = pep_noise_variance_per_sample(10.0, 19_200.0, 2500.0, 1.0);
    let qrn = QrnPreset::Summer40m.config();
    let (w, floor) = generate_noise(200_000, sigma2, &qrn, &mut rng);
    assert!(floor < sigma2);

    let m2 = w.iter().map(|c| c.norm_sqr()).sum::<f64>() / (w.len() as f64);
    let m4 = w
        .iter()
        .map(|c| {
            let p = c.norm_sqr();
            p * p
        })
        .sum::<f64>()
        / (w.len() as f64);
    let excess_kurtosis = (m4 / (m2 * m2)) - 2.0;

    assert!(
        (m2 / sigma2 - 1.0).abs() < 0.12,
        "total-power QRN variance drifted: m2={m2}, sigma2={sigma2}"
    );
    assert!(
        excess_kurtosis > 10.0,
        "expected strongly impulsive QRN kurtosis > 10, got {excess_kurtosis:.2}"
    );
}

#[test]
fn rapp_pa_presets_match_tier1_tier2_and_overdriven_evm_ordering() {
    // Use a real G4 UW-SC-FDE burst so PAPR and PA EVM match sim/results/summary.md
    let modem = HarqPhyModem::default();
    let tx = modem
        .encode_harq_burst(&[0x3Cu8; 320], GearId::G4, "NT7S", 1, 0, 1500.0, -1.5)
        .unwrap();
    let x = &tx.baseband_iq;

    let t1 = apply_rapp_pa(
        x,
        &PaPreset::Tier1ClassAb.config(),
        PaPreset::Tier1ClassAb.calibrated_ibo_db(Some(GearId::G4)),
    );
    let t2 = apply_rapp_pa(
        x,
        &PaPreset::Tier2Dpd.config(),
        PaPreset::Tier2Dpd.calibrated_ibo_db(Some(GearId::G4)),
    );
    let ov = apply_rapp_pa(
        x,
        &PaPreset::OverdrivenAlc.config(),
        PaPreset::OverdrivenAlc.calibrated_ibo_db(Some(GearId::G4)),
    );

    // Tier 2 DPD delivers ~1.8x-2x more clean average power than Tier 1 Class AB
    assert!(t2.avg_power_norm > t1.avg_power_norm * 1.5);
    // Clean Tier 1 & Tier 2 stay well below -30 dB PA EVM; Overdriven ALC degrades sharply
    assert!(t1.pa_evm_db < -30.0, "Tier 1 EVM too high: {:.1}", t1.pa_evm_db);
    assert!(t2.pa_evm_db < -34.0, "Tier 2 EVM too high: {:.1}", t2.pa_evm_db);
    assert!(
        ov.pa_evm_db > -24.0,
        "Overdriven ALC should degrade PA EVM > -24 dB, got {:.1}",
        ov.pa_evm_db
    );
}

#[test]
fn qsb_step_fade_and_empirical_trace_interpolate_cleanly() {
    let step = QsbProfile::StepFade {
        start_sec: 10.0,
        duration_sec: 10.0,
        drop_db: 14.0,
    };
    assert_eq!(step.delta_db_at(5.0), 0.0);
    assert!((step.delta_db_at(15.0) + 14.0).abs() < 1e-6);
    assert_eq!(step.delta_db_at(25.0), 0.0);

    let trace = QsbProfile::EmpiricalTrace(vec![(0.0, 0.0), (10.0, -10.0), (20.0, 2.0)]);
    assert!((trace.delta_db_at(5.0) + 5.0).abs() < 1e-6);
    assert!((trace.delta_db_at(15.0) + 4.0).abs() < 1e-6);
}

#[test]
fn propagation_itu_p372_maidenhead_geomagnetic_and_swpc_parser() {
    // Noise floor ordering across environments
    let qr = noise_floor_dbm(7.1, 2500.0, NoiseEnvironment::QuietRural, false);
    let ru = noise_floor_dbm(7.1, 2500.0, NoiseEnvironment::Rural, false);
    let re = noise_floor_dbm(7.1, 2500.0, NoiseEnvironment::Residential, false);
    let ci = noise_floor_dbm(7.1, 2500.0, NoiseEnvironment::City, false);
    assert!(qr < ru && ru < re && re < ci);

    // CN85 (Oregon) to CN87 (Seattle) ~ 220-280 km
    let (lat1, lon1) = parse_maidenhead("CN85ic").unwrap();
    let (lat2, lon2) = parse_maidenhead("CN87uq").unwrap();
    let (dist_km, mid_lat, mid_lon) = great_circle_km_and_midpoint(lat1, lon1, lat2, lon2);
    assert!((200.0..=350.0).contains(&dist_km), "dist_km={dist_km}");
    let glat = geomagnetic_latitude_deg(mid_lat, mid_lon);
    assert!((45.0..=60.0).contains(&glat), "glat={glat}");

    // Short 40m path under Kp=4 maps to NVIS; high-latitude path under Kp=6 maps to Auroral
    let env_nvis = predict_propagation_envelope(&PropagationQuery {
        grid_tx: "CN85".to_owned(),
        grid_rx: "CN87".to_owned(),
        freq_mhz: 7.088,
        tx_power_w: 100.0,
        tx_ant_gain_dbi: 2.0,
        rx_ant_gain_dbi: 2.0,
        rx_noise_env: NoiseEnvironment::Rural,
        utc_hour: 19.0,
        utc_year_month: None,
        space_weather: SpaceWeatherSnapshot {
            sfi: 150.0,
            ssn: 105.0,
            kp: 4.0,
            dst_nt: Some(-35.0),
            ts_utc: String::new(),
            source: "test".to_owned(),
        },
    });
    assert_eq!(env_nvis.expected_regime, ChannelPreset::Nvis);
    assert!(env_nvis.snr_10_db < env_nvis.snr_50_db && env_nvis.snr_50_db < env_nvis.snr_90_db);

    let env_aur = predict_propagation_envelope(&PropagationQuery {
        grid_tx: "BP51".to_owned(), // Anchorage, AK
        grid_rx: "JO59".to_owned(), // Oslo, Norway
        freq_mhz: 14.105,
        tx_power_w: 100.0,
        tx_ant_gain_dbi: 3.0,
        rx_ant_gain_dbi: 3.0,
        rx_noise_env: NoiseEnvironment::Rural,
        utc_hour: 22.0,
        utc_year_month: None,
        space_weather: SpaceWeatherSnapshot {
            sfi: 150.0,
            ssn: 105.0,
            kp: 6.3,
            dst_nt: Some(-110.0),
            ts_utc: String::new(),
            source: "test".to_owned(),
        },
    });
    assert_eq!(env_aur.expected_regime, ChannelPreset::Auroral);

    // SWPC JSON array-of-arrays parser
    let sw_raw = r#"[["time_tag","Kp","a_running"],["2026-12-10 18:00:00","4.67","39"]]"#;
    let sw = parse_space_weather_str(sw_raw).unwrap();
    assert!((sw.kp - 4.67).abs() < 1e-6);
}

#[test]
fn if_passband_filter_and_cw_qrm_behave_physically() {
    let fs = 6000.0;
    let cfg = IfFilterConfig {
        passband_bw_hz: 2000.0,
        center_offset_hz: 0.0,
    };
    let n = 4096;
    let tone = |f_hz: f64| -> Vec<Complex64> {
        (0..n)
            .map(|i| {
                let ph = std::f64::consts::TAU * f_hz * (i as f64) / fs;
                Complex64::new(ph.cos(), ph.sin())
            })
            .collect()
    };
    let y_pass = apply_if_passband_filter(&tone(200.0), fs, &cfg);
    let y_stop = apply_if_passband_filter(&tone(1800.0), fs, &cfg);
    let p_pass: f64 = y_pass[512..].iter().map(|c| c.norm_sqr()).sum::<f64>() / ((n - 512) as f64);
    let p_stop: f64 = y_stop[512..].iter().map(|c| c.norm_sqr()).sum::<f64>() / ((n - 512) as f64);
    assert!(p_pass > 0.95, "in-band tone attenuated too much: {p_pass}");
    assert!(p_stop < 0.02, "stopband tone not attenuated enough: {p_stop}");

    let resp = if_filter_power_response(&cfg, 2400.0, 16);
    assert_eq!(resp.len(), 16);
    assert!(resp[8] > 0.99 && resp[0] < 0.5 && resp[15] < 0.5);

    let mut rx = vec![Complex64::new(0.0, 0.0); 12000];
    add_cw_qrm(
        &mut rx,
        fs,
        0.0,
        1.0,
        &CwQrmConfig {
            offset_hz: 400.0,
            sir_pep_db: 10.0,
            wpm: 18.0,
        },
    );
    let mean_p = rx.iter().map(|c| c.norm_sqr()).sum::<f64>() / (rx.len() as f64);
    assert!(mean_p > 0.01 && mean_p < 0.12, "unexpected CW QRM power: {mean_p}");
}
