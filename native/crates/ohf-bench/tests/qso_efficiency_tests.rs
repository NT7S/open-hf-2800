//! End-to-end closed-loop two-station virtual-time QSO efficiency tests, on-air JSONL grading,
//! Digital Twin replay, and passive ZC-UW WAV channel sounder + empirical replay tests.

use ohf_bench::channel::{ChannelPreset, PaPreset, PathProfile, Rng64, WattersonPath};
use ohf_bench::harness::{fast_smoke_scenarios, run_qso_scenario, scenario_by_name};
use ohf_bench::prop::SpaceWeatherSnapshot;
use ohf_bench::scorecard::{
    default_usb_carrier_hz, extract_empirical_trace_from_wav, format_terminal_table,
    grade_on_air_qso, grade_on_air_sessions, load_session_input, parse_session_jsonl_str,
    render_html_report, run_digital_twin, split_session_log, synthesize_metadata_from_hints,
    synthesize_peer_rx_from_tx_log, GradeOptions, QsoMetadata,
};
use ohf_l2::write_wav_mono_16bit;
use ohf_phy::filters::baseband_to_usb_audio;
use ohf_phy::HarqPhyModem;
use ohf_proto::{GearId, AUDIO_FS_HZ, BASEBAND_FS_HZ};

#[test]
fn closed_loop_fast_smoke_scenarios_complete_and_obey_shannon_bounds() {
    let scenarios = fast_smoke_scenarios();
    let mut cards = Vec::new();
    for sc in &scenarios {
        let res = run_qso_scenario(sc);
        let c = &res.scorecard;
        assert!(c.connected, "{}: failed to connect", c.scenario_name);
        assert!(
            c.completed && c.sha256_ok,
            "{}: incomplete transfer ({}/{} B, sha_ok={})",
            c.scenario_name,
            c.bytes_delivered,
            c.bytes_target,
            c.sha256_ok
        );
        assert!(c.actual_goodput_bps > 0.0);
        assert!(
            c.actual_goodput_bps <= c.shannon_rx_bps * 1.02,
            "{}: actual {:.0} exceeded Shannon RX {:.0}",
            c.scenario_name,
            c.actual_goodput_bps,
            c.shannon_rx_bps
        );
        // Sanity check that L2 achieves solid efficiency on clean/moderate paths
        if c.scenario_name == "awgn_high_28db" {
            assert!(
                c.eta_genie_l2 >= 0.40,
                "awgn_high_28db eta_genie_l2 too low: {:.1}% (actual {:.0} vs Genie-L2 {:.0})",
                c.eta_genie_l2 * 100.0,
                c.actual_goodput_bps,
                c.genie_l2_bps
            );
        }
        cards.push(res.scorecard);
    }

    let tbl = format_terminal_table(&cards);
    assert!(tbl.contains("awgn_high_28db"));
    let html = render_html_report("Smoke Test Report", &cards);
    assert!(html.contains("<svg") && html.contains("awgn_high_28db"));
}

#[test]
fn virtual_time_qso_harness_is_bit_for_bit_deterministic() {
    let mut sc = scenario_by_name("awgn_mid_18db").unwrap();
    sc.payload_bytes = 3_000;
    let r1 = run_qso_scenario(&sc);
    let r2 = run_qso_scenario(&sc);
    assert!(r1.scorecard.completed && r1.scorecard.sha256_ok);
    assert_eq!(r1.burst_truths.len(), r2.burst_truths.len());
    assert!(
        (r1.scorecard.actual_goodput_bps - r2.scorecard.actual_goodput_bps).abs() < 1e-6,
        "non-deterministic run: {} vs {}",
        r1.scorecard.actual_goodput_bps,
        r2.scorecard.actual_goodput_bps
    );
}

#[test]
fn on_air_jsonl_scorecard_and_digital_twin_work_end_to_end() {
    // Realistic paired JSONL logs with P0 channel profile fields
    let log_a_txt = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false,"dial_freq_hz":14105000.0}
{"ts_utc":"2026-12-10T18:00:02.000Z","kind":"tx","ftype":"DATA_BURST","seq":10,"gear":"G3","rv":0,"wire_bytes":1840,"dur_sec":4.4}
{"ts_utc":"2026-12-10T18:00:08.000Z","kind":"tx","ftype":"DATA_BURST","seq":11,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:14.500Z","kind":"tx","ftype":"DATA_BURST","seq":12,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
"#;
    let log_b_txt = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW","narrow_only":false,"dial_freq_hz":14105000.0}
{"ts_utc":"2026-12-10T18:00:06.500Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G3","seq":10,"rv":0,"harq_rvs":1,"payload_bytes":1840,"snr_db":15.2,"evm_db":-22.5,"delay_spread_ms":0.6,"coherence":0.992,"doppler_hz":0.35,"blanked_frac":0.0,"h_profile_db":[-1.2,-0.5,0.2,0.8,1.0,0.4,-0.3,-1.1,-0.9,-0.2,0.5,0.9,0.6,0.0,-0.6,-1.0]}
{"ts_utc":"2026-12-10T18:00:13.100Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":11,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.1,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.994,"doppler_hz":0.30,"blanked_frac":0.0,"h_profile_db":[-0.8,-0.2,0.4,0.7,0.6,0.2,-0.1,-0.5,-0.4,0.0,0.4,0.6,0.3,-0.1,-0.4,-0.7]}
{"ts_utc":"2026-12-10T18:00:19.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":12,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":15.8,"evm_db":-22.8,"delay_spread_ms":0.55,"coherence":0.993,"doppler_hz":0.32,"blanked_frac":0.0,"h_profile_db":[-0.6,-0.1,0.3,0.5,0.5,0.1,-0.2,-0.4,-0.3,0.0,0.3,0.5,0.2,-0.1,-0.3,-0.5]}
"#;
    let la = parse_session_jsonl_str(log_a_txt).unwrap();
    let lb = parse_session_jsonl_str(log_b_txt).unwrap();
    let meta = QsoMetadata {
        grid_a: "CN85".to_owned(),
        grid_b: "CN87".to_owned(),
        freq_mhz: 14.105,
        tx_power_a_w: 100.0,
        tx_power_b_w: 100.0,
        ant_gain_a_dbi: 2.0,
        ant_gain_b_dbi: 2.0,
        rx_noise_env: "rural".to_owned(),
        utc_hour: Some(18.0),
        ptt_turnaround_sec: Some(0.30),
        payload_bytes: Some(8_000),
    };
    let sw = SpaceWeatherSnapshot {
        sfi: 155.0,
        ssn: 110.0,
        kp: 2.3,
        dst_nt: Some(-12.0),
        ts_utc: "2026-12-10T18:00:00Z".to_owned(),
        source: "test".to_owned(),
    };

    let rep = grade_on_air_qso("test_on_air", &la, Some(&lb), Some(&meta), Some(&sw), false).unwrap();
    assert!(rep.scorecard.actual_goodput_bps > 2500.0);
    assert!(rep.scorecard.shannon_rx_bps > rep.scorecard.genie_l2_bps);
    assert!(rep.propagation.is_some());
    assert!(rep.snr_vs_prop_median_db.is_some());

    let twin = run_digital_twin("test_on_air", &la, Some(&lb), Some(&meta), 4242).unwrap();
    assert!(twin.digital_twin.completed && twin.digital_twin.sha256_ok);
    assert!(twin.on_air_to_twin_ratio > 0.3 && twin.on_air_to_twin_ratio < 3.0);
    assert!(!twin.diagnosis.is_empty());
}

#[test]
fn passive_wav_sounder_extracts_cir_and_replays_in_two_station_qso() {
    // 1. Synthesize a realistic 48 kHz mono USB-DATA WAV of a G3 burst through Moderate multipath
    let modem = HarqPhyModem::default();
    let tx = modem
        .encode_harq_burst(&[0x5Au8; 400], GearId::G3, "NT7S", 1, 0, default_usb_carrier_hz(), -1.5)
        .unwrap();
    let mut rng = Rng64::from_seed(12345);
    let path = WattersonPath::new(ChannelPreset::Moderate.config(), &mut rng);
    let w_out = path.apply(&tx.baseband_iq, BASEBAND_FS_HZ as f64, 0.0, 2400.0, 32);

    // Add 0.4 s off-burst noise before and after + AWGN at ~+18 dB SNR
    let pad = (0.4 * BASEBAND_FS_HZ as f64) as usize;
    let sigma2 = 0.015;
    let mut rx_bb: Vec<_> = (0..(w_out.y.len() + 2 * pad))
        .map(|_| rng.complex_normal(sigma2))
        .collect();
    for (i, &s) in w_out.y.iter().enumerate() {
        rx_bb[pad + i] += s;
    }
    let usb_wav = baseband_to_usb_audio(&rx_bb, default_usb_carrier_hz(), -3.0);

    let wav_path = std::env::temp_dir().join(format!("ohf_sounder_test_{}.wav", std::process::id()));
    write_wav_mono_16bit(&wav_path, &usb_wav, AUDIO_FS_HZ).unwrap();

    // 2. Run passive ZC-UW channel sounder on the WAV
    let trace = extract_empirical_trace_from_wav(&wav_path, false, default_usb_carrier_hz(), 100.0)
        .expect("extract empirical trace");
    let _ = std::fs::remove_file(&wav_path);

    assert!(trace.snapshots.len() >= 10, "expected >=10 CIR snapshots, got {}", trace.snapshots.len());
    assert!(trace.noise_pool.len() >= 5000, "expected off-burst noise pool");
    assert!(trace.median_snr_db > 5.0);

    // 3. Replay a two-station QSO directly through the extracted EmpiricalChannelTrace!
    let mut sc = scenario_by_name("awgn_mid_18db").unwrap();
    sc.name = "empirical_replay_test".to_owned();
    sc.payload_bytes = 2_500;
    sc.a_to_b = PathProfile::new(20.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb);
    sc.b_to_a = PathProfile::new(20.0, ChannelPreset::Awgn, PaPreset::Tier1ClassAb);
    sc.empirical_a_to_b = Some(trace.clone());
    sc.empirical_b_to_a = Some(trace);

    let res = run_qso_scenario(&sc);
    assert!(
        res.scorecard.connected && res.scorecard.completed && res.scorecard.sha256_ok,
        "empirical replay QSO failed: {:?}",
        res.scorecard
    );
}

#[test]
fn weak_signal_overdriven_pa_and_moderate_fading_acm_regressions() {
    // 1. Weak signal (+5 dB PEP AWGN) must downshift from unproven G2 -> G1 on CONN_ACK and finish cleanly
    let sc_weak = scenario_by_name("awgn_weak_5db").unwrap();
    let r_weak = run_qso_scenario(&sc_weak);
    assert!(
        r_weak.scorecard.connected && r_weak.scorecard.completed && r_weak.scorecard.sha256_ok,
        "awgn_weak_5db failed: {:?}",
        r_weak.scorecard
    );
    assert!(
        r_weak.scorecard.actual_goodput_bps >= 220.0,
        "awgn_weak_5db too slow: {:.0} bps",
        r_weak.scorecard.actual_goodput_bps
    );

    // 2. ITU-R Moderate (+20 dB PEP) must not get pinned in G2 by multipath post-EQ EVM
    let mut sc_mod = scenario_by_name("itur_moderate_20db").unwrap();
    sc_mod.payload_bytes = 6_000;
    let r_mod = run_qso_scenario(&sc_mod);
    assert!(r_mod.scorecard.completed && r_mod.scorecard.sha256_ok);
    assert!(
        r_mod.scorecard.actual_goodput_bps >= 1_650.0,
        "itur_moderate_20db regressed: {:.0} bps (gears={:?})",
        r_mod.scorecard.actual_goodput_bps,
        r_mod.scorecard.gear_hist
    );

    // 3. Overdriven ALC PA (+28 dB PEP AWGN) must still complete cleanly and stay capped below G7
    let mut sc_ov = scenario_by_name("awgn_high_28db").unwrap();
    sc_ov.name = "overdriven_alc_pa_28db".to_owned();
    sc_ov.payload_bytes = 8_000;
    sc_ov.a_to_b = PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc);
    sc_ov.b_to_a = PathProfile::new(28.0, ChannelPreset::Awgn, PaPreset::OverdrivenAlc);
    let r_ov = run_qso_scenario(&sc_ov);
    assert!(
        r_ov.scorecard.completed && r_ov.scorecard.sha256_ok,
        "overdriven_alc_pa_28db failed: {:?}",
        r_ov.scorecard
    );
    assert!(
        !r_ov.scorecard.gear_hist.contains_key("G7"),
        "overdriven PA should not climb to G7: {:?}",
        r_ov.scorecard.gear_hist
    );
    assert!(
        r_ov.scorecard.eta_genie_l2 <= 1.02,
        "Genie-L2 bound exceeded on overdriven_alc_pa_28db: {:.1}%",
        r_ov.scorecard.eta_genie_l2 * 100.0
    );

    let r_qrn = run_qso_scenario(&scenario_by_name("severe_storm_80m_qrn").unwrap());
    assert!(
        r_qrn.scorecard.completed && r_qrn.scorecard.sha256_ok,
        "severe_storm_80m_qrn failed: {:?}",
        r_qrn.scorecard
    );
    assert!(
        r_qrn.scorecard.eta_genie_l2 <= 1.02,
        "Genie-L2 bound exceeded on severe_storm_80m_qrn: {:.1}%",
        r_qrn.scorecard.eta_genie_l2 * 100.0
    );

    // 4. QSB deep-fade survival, asymmetric ERP, and 3 Hz NVIS tightening regressions
    let r_qsb = run_qso_scenario(&scenario_by_name("qsb_deep_fade_survival").unwrap());
    assert!(r_qsb.scorecard.completed && r_qsb.scorecard.sha256_ok);
    assert!(
        r_qsb.scorecard.actual_goodput_bps >= 1_450.0,
        "qsb_deep_fade_survival regressed: {:.0} bps",
        r_qsb.scorecard.actual_goodput_bps
    );
    assert!(
        r_qsb.scorecard.eta_genie_l2 <= 1.02,
        "Genie-L2 bound exceeded on QSB: {:.1}%",
        r_qsb.scorecard.eta_genie_l2 * 100.0
    );

    let r_asym = run_qso_scenario(&scenario_by_name("asymmetric_100w_vs_qrp").unwrap());
    assert!(r_asym.scorecard.completed && r_asym.scorecard.sha256_ok);
    assert!(
        r_asym.scorecard.actual_goodput_bps >= 1_350.0,
        "asymmetric_100w_vs_qrp regressed: {:.0} bps",
        r_asym.scorecard.actual_goodput_bps
    );

    // Fast-Doppler NVIS goodput swings between a few discrete rate levels (~1.4 to ~2.4 kbps)
    // from one channel realization to the next, and any change to frame bytes (e.g. a new
    // CONNECT capability) reshuffles the draw. A single seeded run therefore passed or failed on
    // luck, so gate on the mean over 8 seeds instead (seeds 1007-1014 measured 1806 bps, every
    // seed >= 1384 bps). Every run must still complete with a good SHA, stay under the Genie-L2
    // bound and clear a per-seed floor, so a collapse on one or two seeds cannot hide in the mean.
    let nvis_base = scenario_by_name("nvis_40m_3hz_20db").unwrap();
    let mut nvis_bps = Vec::new();
    for seed in nvis_base.seed..nvis_base.seed + 8 {
        let mut sc = nvis_base.clone();
        sc.seed = seed;
        let r = run_qso_scenario(&sc);
        assert!(
            r.scorecard.completed && r.scorecard.sha256_ok,
            "nvis_40m_3hz_20db seed {seed} did not complete with a good SHA-256"
        );
        assert!(
            r.scorecard.eta_genie_l2 <= 1.02,
            "Genie-L2 bound exceeded on NVIS seed {seed}: {:.1}%",
            r.scorecard.eta_genie_l2 * 100.0
        );
        assert!(
            r.scorecard.actual_goodput_bps >= 1_300.0,
            "nvis_40m_3hz_20db seed {seed} collapsed: {:.0} bps",
            r.scorecard.actual_goodput_bps
        );
        nvis_bps.push(r.scorecard.actual_goodput_bps);
    }
    let nvis_mean = nvis_bps.iter().sum::<f64>() / nvis_bps.len() as f64;
    assert!(
        nvis_mean >= 1_700.0,
        "nvis_40m_3hz_20db regressed: mean {nvis_mean:.0} bps over 8 seeds ({nvis_bps:.0?})"
    );

    // 5. In-band CW QRM notcher regression: >= 900 bps PASS through 18 WPM CW interferer
    let r_cw = run_qso_scenario(&scenario_by_name("inband_cw_qrm").unwrap());
    assert!(r_cw.scorecard.completed && r_cw.scorecard.sha256_ok);
    assert!(
        r_cw.scorecard.actual_goodput_bps >= 900.0,
        "inband_cw_qrm regressed: {:.0} bps",
        r_cw.scorecard.actual_goodput_bps
    );

    // 6. Peak G6/G7 AWGN (+34 dB PEP) must reach G6 or G7 and exceed 5,000 bps raw incompressible
    let r_g7 = run_qso_scenario(&scenario_by_name("awgn_g7_34db").unwrap());
    assert!(r_g7.scorecard.completed && r_g7.scorecard.sha256_ok);
    assert!(
        r_g7.scorecard.gear_hist.contains_key("G6") || r_g7.scorecard.gear_hist.contains_key("G7"),
        "awgn_g7_34db failed to climb into G6/G7: {:?}",
        r_g7.scorecard.gear_hist
    );
    assert!(
        r_g7.scorecard.actual_goodput_bps >= 5_000.0,
        "awgn_g7_34db too slow: {:.0} bps (gears={:?})",
        r_g7.scorecard.actual_goodput_bps,
        r_g7.scorecard.gear_hist
    );
}

#[test]
fn scorecard_loads_and_grades_ohf_report_zip_bundles_directly() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let make_zip = |fname: &str, report_json: &str, jsonl_name: &str, jsonl_body: &str| {
        let p = std::env::temp_dir().join(format!("ohf_zip_test_{}_{fname}", std::process::id()));
        let f = std::fs::File::create(&p).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        zw.start_file("report.json", opts).unwrap();
        zw.write_all(report_json.as_bytes()).unwrap();
        zw.start_file(format!("logs/{jsonl_name}"), opts).unwrap();
        zw.write_all(jsonl_body.as_bytes()).unwrap();
        zw.finish().unwrap();
        p
    };

    let zip_a = make_zip(
        "nt7s.zip",
        r#"{"rig_model":"IC-7300","band_power":"20m 100W","station":{"callsign":"NT7S","grid":"CN85ic","narrow_only":false}}"#,
        "ohf_session_20261210_180000Z.jsonl",
        "{\"ts_utc\":\"2026-12-10T18:00:00.000Z\",\"kind\":\"startup\",\"callsign\":\"NT7S\",\"narrow_only\":false,\"dial_freq_hz\":14105000.0}\n\
{\"ts_utc\":\"2026-12-10T18:00:02.000Z\",\"kind\":\"tx\",\"ftype\":\"DATA_BURST\",\"seq\":10,\"gear\":\"G4\",\"rv\":0,\"wire_bytes\":3240,\"dur_sec\":5.0}\n",
    );
    let zip_b = make_zip(
        "w7aw.zip",
        r#"{"rig_model":"","cat_rig_name":"Yaesu FT-710","band_power":"20m 10W","station":{"callsign":"W7AW","grid":"CN87uq","narrow_only":false}}"#,
        "ohf_session_20261210_180000Z.jsonl",
        "{\"ts_utc\":\"2026-12-10T18:00:00.000Z\",\"kind\":\"startup\",\"callsign\":\"W7AW\",\"narrow_only\":false,\"dial_freq_hz\":14105000.0}\n\
{\"ts_utc\":\"2026-12-10T18:00:07.500Z\",\"kind\":\"rx\",\"detected\":true,\"hdr_ok\":true,\"pay_ok\":true,\"ftype\":\"DATA_BURST\",\"src\":\"NT7S\",\"dst\":\"W7AW\",\"gear\":\"G4\",\"seq\":10,\"rv\":0,\"harq_rvs\":1,\"payload_bytes\":3240,\"snr_db\":16.0,\"evm_db\":-22.0,\"delay_spread_ms\":0.5,\"coherence\":0.992,\"doppler_hz\":0.3,\"blanked_frac\":0.0,\"h_profile_db\":[0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0]}\n",
    );

    let (la, ha) = load_session_input(&zip_a).expect("load zip_a");
    let (lb, hb) = load_session_input(&zip_b).expect("load zip_b");
    let _ = std::fs::remove_file(&zip_a);
    let _ = std::fs::remove_file(&zip_b);

    assert_eq!(la.callsign, "NT7S");
    assert_eq!(lb.callsign, "W7AW");
    assert_eq!(ha.as_ref().and_then(|h| h.grid.as_deref()), Some("CN85ic"));
    assert_eq!(hb.as_ref().and_then(|h| h.grid.as_deref()), Some("CN87uq"));
    assert_eq!(ha.as_ref().and_then(|h| h.rig_model.as_deref()), Some("IC-7300"));
    assert_eq!(hb.as_ref().and_then(|h| h.rig_model.as_deref()), Some("Yaesu FT-710"));

    let auto_meta = synthesize_metadata_from_hints(&la, ha.as_ref(), Some(&lb), hb.as_ref())
        .expect("auto-synthesized QsoMetadata from report.json grids");
    assert!((auto_meta.freq_mhz - 14.105).abs() < 1e-4);

    let rep = grade_on_air_qso("zip_qso", &la, Some(&lb), Some(&auto_meta), None, false).unwrap();
    assert!(rep.scorecard.actual_goodput_bps > 1500.0);
    assert!(rep.propagation.is_some(), "expected auto propagation envelope from zip grids");
}

#[test]
fn single_log_grading_refuses_sender_log_and_grades_receiver_log() {
    // Sender's own log: its RX events are only the peer's SACKs.
    let sender = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-10T18:00:02.000Z","kind":"tx","ftype":"DATA_BURST","seq":10,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:07.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"SACK","src":"W7AW","dst":"NT7S","gear":"G2","seq":500,"rv":0,"harq_rvs":1,"payload_bytes":32,"snr_db":14.0,"evm_db":-20.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:08.000Z","kind":"tx","ftype":"DATA_BURST","seq":11,"gear":"G4","rv":0,"wire_bytes":3240,"dur_sec":5.0}
{"ts_utc":"2026-12-10T18:00:13.100Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":false,"src":"W7AW","gear":"G2","seq":501,"rv":0,"snr_db":3.0,"evm_db":-8.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:13.600Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"SACK","src":"W7AW","dst":"NT7S","gear":"G2","seq":502,"rv":0,"harq_rvs":1,"payload_bytes":32,"snr_db":14.0,"evm_db":-20.0,"delay_spread_ms":0.5,"coherence":0.99}
"#;
    let la = parse_session_jsonl_str(sender).unwrap();
    let err = grade_on_air_qso("sender_only", &la, None, None, None, false).unwrap_err();
    assert!(err.contains("sending station"), "{err}");
    assert!(run_digital_twin("sender_only", &la, None, None, 1).is_err());

    // Receiver's own log on its own grades the forward data bursts it decoded.
    let receiver = r#"
{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW","narrow_only":false}
{"ts_utc":"2026-12-10T18:00:07.000Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":10,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.0,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.99}
{"ts_utc":"2026-12-10T18:00:07.300Z","kind":"tx","ftype":"SACK","seq":500,"gear":"G2","rv":0,"wire_bytes":32,"dur_sec":0.61}
{"ts_utc":"2026-12-10T18:00:13.000Z","kind":"rx","detected":true,"hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":11,"rv":0,"harq_rvs":1,"payload_bytes":3240,"snr_db":16.0,"evm_db":-23.0,"delay_spread_ms":0.5,"coherence":0.99}
"#;
    let lb = parse_session_jsonl_str(receiver).unwrap();
    let rep = grade_on_air_qso("receiver_only", &lb, None, None, None, false).unwrap();
    assert_eq!(rep.scorecard.rx_ok_fwd, 2);
    assert_eq!(rep.scorecard.gear_hist.get("G4"), Some(&2));
    assert!(!rep.scorecard.gear_hist.contains_key("G2"), "SACKs must not be graded as data");

    // Swapped two-log order (receiver as A, sender as B) is refused too.
    assert!(grade_on_air_qso("swapped", &lb, Some(&la), None, None, false).is_err());

    // A log with no received data bursts at all is refused rather than scored as zero.
    let idle = parse_session_jsonl_str(
        r#"{"ts_utc":"2026-12-10T18:00:00.000Z","kind":"startup","callsign":"W7AW"}"#,
    )
    .unwrap();
    assert!(grade_on_air_qso("idle", &idle, None, None, None, false).is_err());
}

#[test]
fn sounder_rejects_pure_noise_wav_without_false_cir_snapshots() {
    // 14 s of pure Gaussian noise (no open-hf-2800 bursts) must NOT produce false CIR snapshots.
    let mut rng = Rng64::from_seed(999111);
    let n_samples = 14 * (AUDIO_FS_HZ as usize);
    let mut noise = Vec::with_capacity(n_samples);
    for _ in 0..n_samples {
        noise.push(rng.complex_normal(0.02).re.clamp(-0.95, 0.95));
    }
    let wav_path = std::env::temp_dir().join(format!(
        "ohf_sounder_pure_noise_{}.wav",
        std::process::id()
    ));
    write_wav_mono_16bit(&wav_path, &noise, AUDIO_FS_HZ).unwrap();

    let res = extract_empirical_trace_from_wav(&wav_path, false, default_usb_carrier_hz(), 250.0);
    let _ = std::fs::remove_file(&wav_path);
    assert!(
        res.is_err(),
        "pure noise WAV must be rejected (header_ok gate), got {} snapshots",
        res.map(|t| t.snapshots.len()).unwrap_or(0)
    );
}

#[test]
fn debiased_doppler_coherence_avoids_low_snr_thermal_inflation() {
    let mut modem = HarqPhyModem::default();
    let tx = modem
        .encode_harq_burst(&[0x3Cu8; 220], GearId::G1, "NT7S", 7, 0, default_usb_carrier_hz(), -1.5)
        .unwrap();
    let mut rng = Rng64::from_seed(20261212);
    // Target ~+3.5 dB SNR in 2500 Hz BW (signal RMS ~1.0 in baseband)
    let sig_p = tx.baseband_iq.iter().map(|c| c.norm_sqr()).sum::<f64>()
        / (tx.baseband_iq.len() as f64);
    let snr_lin = 10.0_f64.powf(3.5 / 10.0);
    let noise_var = (sig_p / snr_lin) * (BASEBAND_FS_HZ as f64 / 2500.0);

    let pad = (0.2 * BASEBAND_FS_HZ as f64) as usize;
    let mut rx_bb: Vec<_> = (0..(tx.baseband_iq.len() + 2 * pad))
        .map(|_| rng.complex_normal(noise_var))
        .collect();
    for (i, &s) in tx.baseband_iq.iter().enumerate() {
        rx_bb[pad + i] += s;
    }

    let rx = modem.decode_harq_baseband(
        &rx_bb,
        ohf_phy::DecodeMode::Wide,
        250.0,
        None,
        1,
        default_usb_carrier_hz(),
    );
    assert!(rx.header_ok && rx.payload_ok, "G1 +3.5 dB static burst should decode");
    assert!(
        rx.est_doppler_hz < 2.0,
        "debiased static +3.5 dB G1 Doppler should be < 2.0 Hz (got {:.2} Hz, coh={:.3})",
        rx.est_doppler_hz,
        rx.doppler_coherence
    );
}

#[test]
fn multi_session_auto_split_single_sided_tx_and_idle_gap_exclusion() {
    // One daemon JSONL containing 3 separate sessions with 5-minute idle gaps between them:
    //  - Session 1 (09:40Z): handshake-only connect/disconnect (no DATA) -> skipped by split
    //  - Session 2 (09:45Z): OHF500 Narrow TX transfer (907 B + 363 B with RV0->RV1 HARQ) + 184 B Winlink RX banners
    //  - Session 3 (09:52Z): Wide G2 RX download (2x 900 B) with 2 reverse-direction TX prompts
    let multi = r#"
{"ts_utc":"2026-12-23T09:39:02.000Z","kind":"startup","callsign":"HB9BRJ","narrow_only":false,"dial_freq_hz":28311000}
{"ts_utc":"2026-12-23T09:40:00.000Z","kind":"tx","ftype":"CONNECT","dst":"HB9AK-1","gear":"G1","seq":10,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T09:40:06.000Z","kind":"tx","ftype":"CONNECT","dst":"HB9AK-1","gear":"G1","seq":10,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T09:40:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONN_ACK","src":"HB9AK-1","dst":"HB9BRJ","gear":"G1","seq":20,"rv":0,"payload_bytes":100,"snr_db":6.0,"evm_db":-5.0}
{"ts_utc":"2026-12-23T09:40:18.000Z","kind":"tx","ftype":"DISCONNECT","dst":"HB9AK-1","gear":"G1","seq":11,"rv":0,"wire_bytes":41,"dur_sec":1.1}
{"ts_utc":"2026-12-23T09:45:00.000Z","kind":"tx","ftype":"CONNECT","dst":"HB9AK-1","gear":"N1","seq":100,"rv":0,"wire_bytes":99,"dur_sec":6.74}
{"ts_utc":"2026-12-23T09:45:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONN_ACK","src":"HB9AK-1","dst":"HB9BRJ","gear":"N1","seq":200,"rv":0,"payload_bytes":103,"snr_db":6.1,"evm_db":-6.1}
{"ts_utc":"2026-12-23T09:45:16.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","src":"HB9AK-1","dst":"HB9BRJ","gear":"N1","seq":201,"rv":0,"payload_bytes":184,"snr_db":5.8,"evm_db":-5.5}
{"ts_utc":"2026-12-23T09:45:20.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":101,"rv":0,"wire_bytes":907,"dur_sec":19.46}
{"ts_utc":"2026-12-23T09:45:42.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"SHORT_SACK","src":"HB9AK-1","dst":"HB9BRJ","gear":"N0","seq":101,"rv":0,"snr_db":7.6,"evm_db":-6.4}
{"ts_utc":"2026-12-23T09:45:42.000Z","kind":"acm_step","trigger":"sack_ack","peer":"HB9AK-1","seq":101,"tx_gear":"N1H","acked":true,"rv_used":0,"rx_snr_db":10.5,"rx_evm_db":-9.0,"narrow_only":true}
{"ts_utc":"2026-12-23T09:45:43.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":102,"rv":0,"wire_bytes":363,"dur_sec":9.86}
{"ts_utc":"2026-12-23T09:45:56.000Z","kind":"acm_step","trigger":"sack_nack","peer":"HB9AK-1","seq":102,"tx_gear":"N1H","acked":false,"rv_used":0,"rx_snr_db":9.5,"rx_evm_db":null,"narrow_only":true}
{"ts_utc":"2026-12-23T09:45:57.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":102,"rv":1,"wire_bytes":363,"dur_sec":6.50}
{"ts_utc":"2026-12-23T09:46:06.000Z","kind":"acm_step","trigger":"sack_ack","peer":"HB9AK-1","seq":102,"tx_gear":"N1H","acked":true,"rv_used":1,"rx_snr_db":11.0,"rx_evm_db":-9.5,"narrow_only":true}
{"ts_utc":"2026-12-23T09:46:10.000Z","kind":"tx","ftype":"DISCONNECT","dst":"HB9AK-1","gear":"N1","seq":103,"rv":0,"wire_bytes":41,"dur_sec":5.54}
{"ts_utc":"2026-12-23T09:52:00.000Z","kind":"tx","ftype":"CONNECT","dst":"HB9AK-1","gear":"G1","seq":300,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T09:52:05.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONN_ACK","src":"HB9AK-1","dst":"HB9BRJ","gear":"G1","seq":400,"rv":0,"payload_bytes":102,"snr_db":7.0,"evm_db":-6.0}
{"ts_utc":"2026-12-23T09:52:08.000Z","kind":"tx","ftype":"DATA","dst":"HB9AK-1","gear":"G1","seq":301,"rv":0,"wire_bytes":60,"dur_sec":1.5}
{"ts_utc":"2026-12-23T09:52:15.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"HB9AK-1","dst":"HB9BRJ","gear":"G2","seq":401,"rv":0,"payload_bytes":900,"snr_db":7.5,"evm_db":-6.5}
{"ts_utc":"2026-12-23T09:52:24.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"HB9AK-1","dst":"HB9BRJ","gear":"G2","seq":402,"rv":0,"payload_bytes":900,"snr_db":7.8,"evm_db":-7.0}
{"ts_utc":"2026-12-23T09:52:28.000Z","kind":"tx","ftype":"DATA","dst":"HB9AK-1","gear":"G1","seq":302,"rv":0,"wire_bytes":32,"dur_sec":1.1}
{"ts_utc":"2026-12-23T09:52:31.000Z","kind":"tx","ftype":"DISCONNECT","dst":"HB9AK-1","gear":"G1","seq":303,"rv":0,"wire_bytes":41,"dur_sec":1.1}
"#;
    let parsed = parse_session_jsonl_str(multi).unwrap();
    let slices = split_session_log(&parsed);
    assert_eq!(slices.len(), 2, "handshake-only S1 (no DATA) must be skipped by split");

    let reports = grade_on_air_sessions(
        "hb9brj",
        &parsed,
        None,
        None,
        None,
        false,
        GradeOptions::default(),
    )
    .unwrap();
    assert_eq!(reports.len(), 2, "handshake-only S1 should be filtered when data QSOs exist");

    // Session 2: Single-sided OHF500 TX transfer graded via peer SACK reports (not the 184 B RX banner!)
    let s2 = &reports[0].scorecard;
    assert_eq!(s2.mode, "OHF500");
    assert_eq!(s2.data_direction, "HB9BRJ -> HB9AK-1 (SACK)");
    assert!(s2.bytes_delivered > 1100, "must grade TX payload (~1222 B), got {}", s2.bytes_delivered);
    assert!(s2.transfer_time_sec < 60.0, "must not include 5-min inter-QSO gaps, got {:.1}s", s2.transfer_time_sec);
    assert!((s2.mean_rx_snr_db - 10.33).abs() < 0.5, "peer SACK SNR should average ~10.3 dB, got {}", s2.mean_rx_snr_db);

    // Session 3: Wide RX transfer inferred as HB9AK-1 -> HB9BRJ, ignoring reverse TX prompt span
    let s3 = &reports[1].scorecard;
    assert_eq!(s3.mode, "OHF2800");
    assert_eq!(s3.data_direction, "HB9AK-1 -> HB9BRJ");
    assert!(s3.bytes_delivered > 1700, "got {}", s3.bytes_delivered);
    assert!(s3.transfer_time_sec < 20.0, "RX transfer span should be ~14s, got {:.1}s", s3.transfer_time_sec);
}

#[test]
fn idle_gap_excludes_silent_chat_pauses_but_preserves_harq_timeout_stalls() {
    // 1. A 120 s silent operator typing pause between two RX bursts is excluded by default,
    //    and included when max_idle_gap_sec = 0.0.
    let chat_with_pause = r#"
{"ts_utc":"2026-12-23T10:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T10:00:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"K5PO","dst":"NT7S","gear":"G4","seq":1,"rv":0,"payload_bytes":1200,"snr_db":18.0,"evm_db":-22.0}
{"ts_utc":"2026-12-23T10:02:15.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"K5PO","dst":"NT7S","gear":"G4","seq":2,"rv":0,"payload_bytes":1200,"snr_db":18.0,"evm_db":-22.0}
"#;
    let p = parse_session_jsonl_str(chat_with_pause).unwrap();
    let active = grade_on_air_sessions("chat", &p, None, None, None, false, GradeOptions::default()).unwrap();
    let raw = grade_on_air_sessions(
        "chat",
        &p,
        None,
        None,
        None,
        false,
        GradeOptions {
            max_idle_gap_sec: 0.0,
            split_sessions: true,
        },
    )
    .unwrap();
    assert!(active[0].idle_pause_sec > 110.0, "expected ~120s silent pause excluded, got {}", active[0].idle_pause_sec);
    assert_eq!(raw[0].idle_pause_sec, 0.0);
    assert!(
        active[0].scorecard.actual_goodput_bps > raw[0].scorecard.actual_goodput_bps * 5.0,
        "excluding 120s typing pause should restore active goodput ({:.1} vs {:.1})",
        active[0].scorecard.actual_goodput_bps,
        raw[0].scorecard.actual_goodput_bps
    );

    // 2. A 34 s protocol stall with active HDR_ONLY failures every 15 s (like issue #124's
    //    MYCALL timeout) has NO silent stretch > 30 s, so zero time is excused.
    let harq_stall = r#"
{"ts_utc":"2026-12-23T10:00:00.000Z","kind":"startup","callsign":"HB9BRJ","narrow_only":false}
{"ts_utc":"2026-12-23T10:00:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"HB9AK-1","dst":"HB9BRJ","gear":"G2","seq":1,"rv":0,"payload_bytes":900,"snr_db":6.5,"evm_db":-5.0}
{"ts_utc":"2026-12-23T10:00:25.000Z","kind":"rx","hdr_ok":true,"pay_ok":false,"src":"HB9AK-13","gear":"G2","seq":2,"rv":0,"payload_bytes":900,"snr_db":3.1,"evm_db":0.0}
{"ts_utc":"2026-12-23T10:00:40.000Z","kind":"rx","hdr_ok":true,"pay_ok":false,"src":"HB9AK-13","gear":"G2","seq":2,"rv":3,"payload_bytes":900,"snr_db":3.8,"evm_db":0.0}
{"ts_utc":"2026-12-23T10:00:49.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"HB9AK-1","dst":"HB9BRJ","gear":"G2","seq":2,"rv":0,"payload_bytes":900,"snr_db":7.2,"evm_db":-5.5}
"#;
    let ph = parse_session_jsonl_str(harq_stall).unwrap();
    let rep_h = grade_on_air_sessions("stall", &ph, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(rep_h[0].idle_pause_sec, 0.0, "real HARQ timeout stalls must NOT be excused as idle");
    assert!(rep_h[0].scorecard.transfer_time_sec >= 39.0, "got {:.1}s", rep_h[0].scorecard.transfer_time_sec);
}

#[test]
fn single_rebased_rx_burst_preserves_exact_duration_and_nan_idle_gap_is_safe() {
    // A single RX burst rebased to ts_sec = 0.0 must retain its full PHY airtime (~6.1s for G2 900B),
    // never clamping its start to 0.0 and collapsing duration to 1.0 s.
    let single_rx = r#"
{"ts_utc":"2026-12-23T12:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T12:00:06.100Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"K5PO","dst":"NT7S","gear":"G2","seq":1,"rv":0,"payload_bytes":900,"snr_db":10.0,"evm_db":-12.0}
"#;
    let p = parse_session_jsonl_str(single_rx).unwrap();
    let reps = grade_on_air_sessions("single", &p, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 1);
    assert!(
        reps[0].scorecard.transfer_time_sec > 4.0 && reps[0].scorecard.transfer_time_sec < 10.0,
        "rebased single RX burst must keep exact burst duration, got {:.2}s",
        reps[0].scorecard.transfer_time_sec
    );

    // Non-finite or negative max_idle_gap_sec must never panic or produce NaN.
    for bad_gap in [f64::NAN, f64::INFINITY, -10.0] {
        let r = grade_on_air_sessions(
            "nan_guard",
            &p,
            None,
            None,
            None,
            false,
            GradeOptions {
                max_idle_gap_sec: bad_gap,
                split_sessions: true,
            },
        )
        .unwrap();
        assert!(r[0].scorecard.transfer_time_sec.is_finite());
        assert_eq!(r[0].idle_pause_sec, 0.0);
    }
}

#[test]
fn sack_synthesis_handles_partial_late_rechunk_repeated_seq_rv3_and_wide_g0_scale() {
    // 1. Chronological matching across repeated seq=5 and RV3 (where acm_step logs rv_used=1
    //    even though the actual TX burst was rv=3), plus exact HARQ retry airtime & zero timeouts.
    let tx_log = r#"
{"ts_utc":"2026-12-23T13:00:00.000Z","kind":"startup","callsign":"HB9BRJ","narrow_only":true}
{"ts_utc":"2026-12-23T13:00:02.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":5,"rv":0,"wire_bytes":907,"dur_sec":19.46}
{"ts_utc":"2026-12-23T13:00:23.000Z","kind":"acm_step","trigger":"sack_nack","peer":"HB9AK-1","seq":5,"tx_gear":"N1H","acked":false,"rv_used":0,"rx_snr_db":9.0,"rx_evm_db":null,"narrow_only":true}
{"ts_utc":"2026-12-23T13:00:24.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":5,"rv":3,"wire_bytes":907,"dur_sec":11.20}
{"ts_utc":"2026-12-23T13:00:37.000Z","kind":"acm_step","trigger":"sack_ack","peer":"HB9AK-1","seq":5,"tx_gear":"N1H","acked":true,"rv_used":1,"rx_snr_db":10.5,"rx_evm_db":-9.0,"narrow_only":true}
{"ts_utc":"2026-12-23T13:00:39.000Z","kind":"tx","ftype":"DATA_BURST","dst":"HB9AK-1","gear":"N1H","seq":5,"rv":0,"wire_bytes":400,"dur_sec":9.50}
{"ts_utc":"2026-12-23T13:00:50.000Z","kind":"acm_step","trigger":"sack_ack","peer":"HB9AK-1","seq":5,"tx_gear":"N1H","acked":true,"rv_used":0,"rx_snr_db":11.0,"rx_evm_db":-10.0,"narrow_only":true}
"#;
    let parsed = parse_session_jsonl_str(tx_log).unwrap();
    let synth = synthesize_peer_rx_from_tx_log(&parsed).expect("synthesize peer rx");
    assert!(synth.is_sack_synthesized);
    assert_eq!(synth.rx_events.len(), 3, "expected 1 NACK + 2 ACK synthesized RX events");
    assert_eq!(synth.rx_events[0].rv, 0);
    assert!(!synth.rx_events[0].pay_ok);
    assert_eq!(synth.rx_events[1].rv, 3, "must take actual TX rv=3, not acm_step rv_used=1");
    assert!(synth.rx_events[1].pay_ok);
    assert_eq!(synth.rx_events[1].payload_bytes, 907);
    assert_eq!(synth.rx_events[2].rv, 0);
    assert!(synth.rx_events[2].pay_ok);
    assert_eq!(synth.rx_events[2].payload_bytes, 400, "chronological match must bind second seq=5");

    let reps = grade_on_air_sessions("harq_check", &parsed, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 1);
    assert_eq!(reps[0].scorecard.timeout_count, 0, "immediate HARQ NACK->RV3 must not count as timeout");
    assert_eq!(reps[0].scorecard.loss_budget.timeout_and_lost_sack_loss_bps, 0.0);
    assert!(
        reps[0].scorecard.loss_budget.harq_repair_and_retry_loss_bps > 0.0,
        "RV3 repair should attribute non-zero HARQ repair loss"
    );
    let max_expected_harq_loss =
        reps[0].scorecard.genie_l2_bps * (11.20 / reps[0].scorecard.transfer_time_sec) + 1.0;
    assert!(
        reps[0].scorecard.loss_budget.harq_repair_and_retry_loss_bps <= max_expected_harq_loss,
        "HARQ retry loss ({:.1} bps) exceeded single RV3 repair bound ({:.1} bps)",
        reps[0].scorecard.loss_budget.harq_repair_and_retry_loss_bps,
        max_expected_harq_loss
    );

    // 2. Wide session that fell back to G0/N1 (2500 Hz reference SNR scale) must stay OHF2800.
    let wide_g0 = r#"
{"ts_utc":"2026-12-23T13:10:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T13:10:02.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G0","seq":1,"rv":0,"wire_bytes":400,"dur_sec":12.0}
{"ts_utc":"2026-12-23T13:10:15.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":1,"tx_gear":"G0","acked":true,"rv_used":0,"rx_snr_db":-1.5,"rx_evm_db":-5.0,"narrow_only":false}
"#;
    let pw = parse_session_jsonl_str(wide_g0).unwrap();
    let rw = grade_on_air_sessions("wide_g0", &pw, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(rw[0].scorecard.mode, "OHF2800", "wide G0 fallback must remain OHF2800 (2500 Hz scale)");
}

#[test]
fn split_session_handles_dgrams_third_party_connects_qsy_and_bidirectional_single_session() {
    let log = r#"
{"ts_utc":"2026-12-23T14:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false,"dial_freq_hz":7058000}
{"ts_utc":"2026-12-23T14:00:05.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DGRAM","src":"K5PO","dst":"NT7S","gear":"G1","seq":1,"rv":0,"payload_bytes":320,"snr_db":8.0,"evm_db":-10.0}
{"ts_utc":"2026-12-23T14:05:00.000Z","kind":"qsy","dial_freq_hz":14105000}
{"ts_utc":"2026-12-23T14:05:10.000Z","kind":"tx","ftype":"CONNECT","dst":"W7AW","gear":"G1","seq":10,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T14:05:14.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONN_ACK","src":"W7AW","dst":"NT7S","gear":"G1","seq":20,"rv":0,"payload_bytes":100,"snr_db":14.0,"evm_db":-18.0}
{"ts_utc":"2026-12-23T14:05:18.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONNECT","src":"K1ABC","dst":"W2XYZ","gear":"G1","seq":99,"rv":0,"payload_bytes":99,"snr_db":5.0,"evm_db":-6.0}
{"ts_utc":"2026-12-23T14:05:20.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":11,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T14:05:25.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":11,"tx_gear":"G4","acked":true,"rv_used":0,"rx_snr_db":16.0,"rx_evm_db":-20.0,"narrow_only":false}
{"ts_utc":"2026-12-23T14:05:30.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"W7AW","dst":"NT7S","gear":"G4","seq":21,"rv":0,"payload_bytes":1600,"snr_db":15.0,"evm_db":-19.0}
{"ts_utc":"2026-12-23T14:05:36.000Z","kind":"tx","ftype":"DISCONNECT","dst":"W7AW","gear":"G1","seq":12,"rv":0,"wire_bytes":41,"dur_sec":1.1}
{"ts_utc":"2026-12-23T14:06:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"BEACON","src":"K1ABC","dst":"CQ","gear":"G1","seq":100,"rv":0,"payload_bytes":40,"snr_db":4.0,"evm_db":-5.0}
"#;
    let parsed = parse_session_jsonl_str(log).unwrap();
    let slices = split_session_log(&parsed);
    // Slice 0: pre-CONNECT DGRAM on 7.058 MHz; Slice 1: NT7S<->W7AW QSO on 14.105 MHz
    // (overheard K1ABC->W2XYZ CONNECT did NOT split Slice 1; trailing +34s BEACON is outside the +15s DISCONNECT cap)
    assert_eq!(slices.len(), 2, "expected 2 slices (DGRAM + QSO), got {}", slices.len());
    assert_eq!(slices[0].dial_freq_hz, Some(7_058_000.0));
    assert_eq!(slices[1].dial_freq_hz, Some(14_105_000.0));
    assert!(
        slices[1].rx_events.iter().all(|r| r.ftype != "BEACON"),
        "post-DISCONNECT beacon >15s later should be excluded from QSO slice"
    );

    // Single-session bidirectional log emits both _tx and _rx legs!
    let bidir_reports = grade_on_air_sessions(
        "bidir",
        &slices[1],
        None,
        None,
        None,
        false,
        GradeOptions::default(),
    )
    .unwrap();
    assert_eq!(bidir_reports.len(), 2, "bidirectional single session should emit both _tx and _rx");
    assert!(bidir_reports.iter().any(|r| r.scorecard.scenario_name.ends_with("_tx")));
    assert!(bidir_reports.iter().any(|r| r.scorecard.scenario_name.ends_with("_rx")));
}

#[test]
fn idle_gap_ignores_qrn_beacons_and_third_party_rx_and_rx_ok_rev_counts_only_sacks() {
    let clean_noisy_pause = r#"
{"ts_utc":"2026-12-23T15:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T15:00:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"K5PO","dst":"NT7S","gear":"G4","seq":1,"rv":0,"payload_bytes":1200,"snr_db":18.0,"evm_db":-22.0}
{"ts_utc":"2026-12-23T15:00:25.000Z","kind":"rx","hdr_ok":false,"pay_ok":false,"ftype":"","src":"","dst":"","gear":"G1","seq":0,"rv":0,"payload_bytes":0,"snr_db":-4.0}
{"ts_utc":"2026-12-23T15:00:45.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"BEACON","src":"K9ZZZ","dst":"CQ","gear":"G1","seq":2,"rv":0,"payload_bytes":40,"snr_db":5.0}
{"ts_utc":"2026-12-23T15:01:05.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"CONN_ACK","src":"K1ABC","dst":"W2XYZ","gear":"G1","seq":3,"rv":0,"payload_bytes":100,"snr_db":7.0}
{"ts_utc":"2026-12-23T15:01:25.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"SACK","src":"K1ABC","dst":"W2XYZ","gear":"G1","seq":4,"rv":0,"payload_bytes":32,"snr_db":7.0}
{"ts_utc":"2026-12-23T15:01:45.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"K5PO","dst":"NT7S","gear":"G4","seq":2,"rv":0,"payload_bytes":1200,"snr_db":18.0,"evm_db":-22.0}
"#;
    let pc = parse_session_jsonl_str(clean_noisy_pause).unwrap();
    let r = grade_on_air_sessions("noisy_pause", &pc, None, None, None, false, GradeOptions::default()).unwrap();
    assert!(
        r[0].idle_pause_sec > 80.0,
        "QRN/BEACON/third-party frames must not mask a 95s silent pause (got {:.1}s)",
        r[0].idle_pause_sec
    );
    // rx_ok_rev counts only SACK/SHORT_SACK (1 in this log), not DATA_BURST/BEACON/CONN_ACK
    assert_eq!(r[0].scorecard.rx_ok_rev, 1);
}

#[test]
fn zip_loader_skips_ohfd_decodes_and_empty_startup_logs() {
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    let p = std::env::temp_dir().join(format!("ohf_zip_rank_test_{}.zip", std::process::id()));
    {
        let f = std::fs::File::create(&p).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        // report.json says narrow_only: true, but the real session has wide G3 traffic
        zw.start_file("report.json", opts).unwrap();
        zw.write_all(br#"{"station":{"callsign":"HB9BRJ","grid":"JN47","narrow_only":true}}"#).unwrap();
        // Alphabetically greater than ohf_session_*, must be ignored
        zw.start_file("logs/ohfd_decodes_20261223_151000Z.jsonl", opts).unwrap();
        zw.write_all(br#"{"ts_utc":"2026-12-23T15:10:00Z","mode":"OHFD-S1","callsign":"NT7S"}"#).unwrap();
        // Newer startup-only empty session log, must be skipped in favor of traffic log
        zw.start_file("logs/ohf_session_20261223_150900Z.jsonl", opts).unwrap();
        zw.write_all(br#"{"ts_utc":"2026-12-23T15:09:00.000Z","kind":"startup","callsign":"HB9BRJ","narrow_only":true}"#).unwrap();
        // Older session log with real Wide G3 traffic
        zw.start_file("logs/ohf_session_20261223_150420Z.jsonl", opts).unwrap();
        zw.write_all(
            b"{\"ts_utc\":\"2026-12-23T15:04:20.000Z\",\"kind\":\"startup\",\"callsign\":\"HB9BRJ\",\"narrow_only\":false}\n\
{\"ts_utc\":\"2026-12-23T15:04:30.000Z\",\"kind\":\"rx\",\"hdr_ok\":true,\"pay_ok\":true,\"ftype\":\"DATA_BURST\",\"src\":\"HB9AK-1\",\"dst\":\"HB9BRJ\",\"gear\":\"G3\",\"seq\":1,\"rv\":0,\"payload_bytes\":1500,\"snr_db\":14.0,\"evm_db\":-18.0}\n",
        )
        .unwrap();
        zw.finish().unwrap();
    }

    let (log, _hints) = load_session_input(&p).expect("load ranked zip");
    let _ = std::fs::remove_file(&p);

    assert_eq!(log.rx_events.len(), 1, "must pick the traffic-bearing ohf_session log");
    assert!(!log.narrow_only, "report.json narrow_only=true must not override wide G3 bursts");
}

#[test]
fn mixed_chat_and_bulk_file_qso_emits_isolated_file_transfer_row() {
    // One QSO mixing 3 small stream_id=1 chat turns + 4 bulk stream_id=2 G4 file bursts
    let mixed = r#"
{"ts_utc":"2026-12-23T16:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T16:00:05.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","stream_id":1,"src":"K5PO","dst":"NT7S","gear":"G2","seq":1,"rv":0,"payload_bytes":80,"snr_db":16.0,"evm_db":-20.0}
{"ts_utc":"2026-12-23T16:00:25.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","stream_id":1,"src":"K5PO","dst":"NT7S","gear":"G2","seq":2,"rv":0,"payload_bytes":80,"snr_db":16.0,"evm_db":-20.0}
{"ts_utc":"2026-12-23T16:00:40.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","stream_id":2,"src":"K5PO","dst":"NT7S","gear":"G4","seq":3,"rv":0,"payload_bytes":1600,"snr_db":16.5,"evm_db":-21.0}
{"ts_utc":"2026-12-23T16:00:45.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","stream_id":2,"src":"K5PO","dst":"NT7S","gear":"G4","seq":4,"rv":0,"payload_bytes":1600,"snr_db":16.5,"evm_db":-21.0}
{"ts_utc":"2026-12-23T16:00:50.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","stream_id":2,"src":"K5PO","dst":"NT7S","gear":"G4","seq":5,"rv":0,"payload_bytes":1600,"snr_db":16.5,"evm_db":-21.0}
{"ts_utc":"2026-12-23T16:00:55.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","stream_id":2,"src":"K5PO","dst":"NT7S","gear":"G4","seq":6,"rv":0,"payload_bytes":1600,"snr_db":16.5,"evm_db":-21.0}
{"ts_utc":"2026-12-23T16:01:15.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","stream_id":1,"src":"K5PO","dst":"NT7S","gear":"G2","seq":7,"rv":0,"payload_bytes":80,"snr_db":16.0,"evm_db":-20.0}
"#;
    let p = parse_session_jsonl_str(mixed).unwrap();
    let reps = grade_on_air_sessions("k5po", &p, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 2, "mixed chat+file QSO should emit full QSO + isolated _file row");
    assert_eq!(reps[0].scorecard.scenario_name, "k5po");
    assert_eq!(reps[1].scorecard.scenario_name, "k5po_file");
    assert!(
        reps[1].scorecard.actual_goodput_bps > reps[0].scorecard.actual_goodput_bps * 2.0,
        "isolated _file row ({:.0} bps) should be much faster than mixed chat+file ({:.0} bps)",
        reps[1].scorecard.actual_goodput_bps,
        reps[0].scorecard.actual_goodput_bps
    );
}

#[test]
fn partial_sack_and_late_rechunk_do_not_double_count_delivered_bytes() {
    // 1. A 1600 B burst with sack_partial followed by a 400 B selective retry (new seq) with
    //    sack_ack must deliver 1576 B (the original burst's app payload), NEVER 1952 B.
    let partial_and_retry = r#"
{"ts_utc":"2026-12-23T17:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T17:00:02.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":10,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T17:00:06.000Z","kind":"acm_step","trigger":"sack_partial","peer":"W7AW","seq":10,"tx_gear":"G4","acked":true,"rv_used":1,"rx_snr_db":16.0,"rx_evm_db":-20.0,"narrow_only":false}
{"ts_utc":"2026-12-23T17:00:07.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":11,"rv":0,"wire_bytes":400,"dur_sec":1.1}
{"ts_utc":"2026-12-23T17:00:09.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":11,"tx_gear":"G4","acked":true,"rv_used":0,"rx_snr_db":16.2,"rx_evm_db":-20.5,"narrow_only":false}
"#;
    let p1 = parse_session_jsonl_str(partial_and_retry).unwrap();
    let r1 = grade_on_air_sessions("partial", &p1, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(
        r1[0].scorecard.bytes_delivered, 1576,
        "1600 B partial + 400 B retry must equal 1576 B, not double-count"
    );

    // 2. When a partial SACK is followed by an equally large burst (retry + new data), we cannot
    //    prove the non-overlapping split without acked_bytes, so we never over-count.
    let partial_same_size = r#"
{"ts_utc":"2026-12-23T17:05:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T17:05:02.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":10,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T17:05:06.000Z","kind":"acm_step","trigger":"sack_partial","peer":"W7AW","seq":10,"tx_gear":"G4","acked":true,"rv_used":1,"rx_snr_db":16.0,"rx_evm_db":-20.0,"narrow_only":false}
{"ts_utc":"2026-12-23T17:05:07.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":11,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T17:05:11.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":11,"tx_gear":"G4","acked":true,"rv_used":0,"rx_snr_db":16.2,"rx_evm_db":-20.5,"narrow_only":false}
"#;
    let p2 = parse_session_jsonl_str(partial_same_size).unwrap();
    let r2 = grade_on_air_sessions("partial_same", &p2, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(r2[0].scorecard.bytes_delivered, 1576);

    // 3. A timed-out 1600 B burst whose 800 B rechunk already got sack_ack, followed by a late
    //    sack_late_rechunk for the original seq, must deliver 1576 B, not 2352 B.
    let late_rechunk = r#"
{"ts_utc":"2026-12-23T17:10:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T17:10:02.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":20,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T17:10:12.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G3","seq":21,"rv":0,"wire_bytes":800,"dur_sec":2.4}
{"ts_utc":"2026-12-23T17:10:15.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":21,"tx_gear":"G3","acked":true,"rv_used":0,"rx_snr_db":14.0,"rx_evm_db":-18.0,"narrow_only":false}
{"ts_utc":"2026-12-23T17:10:16.000Z","kind":"acm_step","trigger":"sack_late_rechunk","peer":"W7AW","seq":20,"tx_gear":"G4","acked":true,"rv_used":1,"rx_snr_db":14.5,"rx_evm_db":-18.5,"narrow_only":false}
"#;
    let p3 = parse_session_jsonl_str(late_rechunk).unwrap();
    let r3 = grade_on_air_sessions("late_rechunk", &p3, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(r3[0].scorecard.bytes_delivered, 1576);
}

#[test]
fn short_qso_is_preserved_alongside_large_transfer_and_post_disconnect_dgram_opens_new_slice() {
    // Session 1: genuine 180 B short QSO (156 B app payload)
    // Session 2: 1600 B QSO ending with DISCONNECT
    // Session 3: 320 B connectionless DGRAM arriving 30 s after DISCONNECT
    let log = r#"
{"ts_utc":"2026-12-23T18:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T18:00:05.000Z","kind":"tx","ftype":"CONNECT","dst":"W7AW","gear":"G1","seq":1,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T18:00:10.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","src":"W7AW","dst":"NT7S","gear":"G2","seq":2,"rv":0,"payload_bytes":180,"snr_db":12.0,"evm_db":-15.0}
{"ts_utc":"2026-12-23T18:00:15.000Z","kind":"tx","ftype":"DISCONNECT","dst":"W7AW","gear":"G1","seq":3,"rv":0,"wire_bytes":41,"dur_sec":1.1}
{"ts_utc":"2026-12-23T18:05:00.000Z","kind":"tx","ftype":"CONNECT","dst":"W7AW","gear":"G1","seq":10,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T18:05:08.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"W7AW","dst":"NT7S","gear":"G4","seq":11,"rv":0,"payload_bytes":1600,"snr_db":16.0,"evm_db":-20.0}
{"ts_utc":"2026-12-23T18:05:14.000Z","kind":"tx","ftype":"DISCONNECT","dst":"W7AW","gear":"G1","seq":12,"rv":0,"wire_bytes":41,"dur_sec":1.1}
{"ts_utc":"2026-12-23T18:05:44.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DGRAM","src":"K5PO","dst":"NT7S","gear":"G1","seq":20,"rv":0,"payload_bytes":320,"snr_db":9.0,"evm_db":-11.0}
"#;
    let parsed = parse_session_jsonl_str(log).unwrap();
    let slices = split_session_log(&parsed);
    assert_eq!(slices.len(), 3, "short QSO + large QSO + post-DISCONNECT DGRAM must yield 3 slices");

    let reps = grade_on_air_sessions("all3", &parsed, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 3, "real 180 B short QSO and post-DISCONNECT DGRAM must both be graded");
    assert_eq!(reps[0].scorecard.bytes_delivered, 156);
    assert_eq!(reps[1].scorecard.bytes_delivered, 1576);
    assert_eq!(reps[2].scorecard.bytes_delivered, 296);
}

#[test]
fn paired_multi_qso_logs_split_and_no_split_bidirectional_grades_both_legs() {
    // 1. Paired multi-QSO logs (180 B QSO + 1600 B QSO separated by 5 minutes) must split into 2
    //    separate reports when split_sessions=true.
    let log_a = r#"
{"ts_utc":"2026-12-23T19:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T19:00:05.000Z","kind":"tx","ftype":"CONNECT","dst":"W7AW","gear":"G1","seq":1,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T19:00:10.000Z","kind":"tx","ftype":"DATA","dst":"W7AW","gear":"G2","seq":2,"rv":0,"wire_bytes":180,"dur_sec":1.5}
{"ts_utc":"2026-12-23T19:00:15.000Z","kind":"tx","ftype":"DISCONNECT","dst":"W7AW","gear":"G1","seq":3,"rv":0,"wire_bytes":41,"dur_sec":1.1}
{"ts_utc":"2026-12-23T19:05:00.000Z","kind":"tx","ftype":"CONNECT","dst":"W7AW","gear":"G1","seq":10,"rv":0,"wire_bytes":99,"dur_sec":2.0}
{"ts_utc":"2026-12-23T19:05:06.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":11,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T19:05:14.000Z","kind":"tx","ftype":"DISCONNECT","dst":"W7AW","gear":"G1","seq":12,"rv":0,"wire_bytes":41,"dur_sec":1.1}
"#;
    let log_b = r#"
{"ts_utc":"2026-12-23T19:00:00.000Z","kind":"startup","callsign":"W7AW","narrow_only":false}
{"ts_utc":"2026-12-23T19:00:12.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","src":"NT7S","dst":"W7AW","gear":"G2","seq":2,"rv":0,"payload_bytes":180,"snr_db":12.0,"evm_db":-15.0}
{"ts_utc":"2026-12-23T19:05:09.500Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S","dst":"W7AW","gear":"G4","seq":11,"rv":0,"payload_bytes":1600,"snr_db":16.0,"evm_db":-20.0}
"#;
    let pa = parse_session_jsonl_str(log_a).unwrap();
    let pb = parse_session_jsonl_str(log_b).unwrap();
    let paired_split = grade_on_air_sessions("paired", &pa, Some(&pb), None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(paired_split.len(), 2, "paired multi-QSO logs must split into 2 reports");
    assert_eq!(paired_split[0].scorecard.bytes_delivered, 156);
    assert_eq!(paired_split[1].scorecard.bytes_delivered, 1576);

    // 2. Single-station bidirectional session (1600 B TX + 1600 B RX) must emit BOTH _tx and _rx
    //    even when split_sessions = false (--no-split).
    let bidir_equal = r#"
{"ts_utc":"2026-12-23T19:20:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":false}
{"ts_utc":"2026-12-23T19:20:05.000Z","kind":"tx","ftype":"DATA_BURST","dst":"W7AW","gear":"G4","seq":1,"rv":0,"wire_bytes":1600,"dur_sec":3.2}
{"ts_utc":"2026-12-23T19:20:09.000Z","kind":"acm_step","trigger":"sack_ack","peer":"W7AW","seq":1,"tx_gear":"G4","acked":true,"rv_used":0,"rx_snr_db":16.0,"rx_evm_db":-20.0,"narrow_only":false}
{"ts_utc":"2026-12-23T19:20:15.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"W7AW","dst":"NT7S","gear":"G4","seq":2,"rv":0,"payload_bytes":1600,"snr_db":15.0,"evm_db":-19.0}
"#;
    let pb_eq = parse_session_jsonl_str(bidir_equal).unwrap();
    let no_split_reps = grade_on_air_sessions(
        "nosplit_bidir",
        &pb_eq,
        None,
        None,
        None,
        false,
        GradeOptions {
            max_idle_gap_sec: 30.0,
            split_sessions: false,
        },
    )
    .unwrap();
    assert_eq!(no_split_reps.len(), 2, "--no-split bidirectional QSO must emit both _tx and _rx");
    assert!(no_split_reps.iter().any(|r| r.scorecard.scenario_name == "nosplit_bidir_tx"));
    assert!(no_split_reps.iter().any(|r| r.scorecard.scenario_name == "nosplit_bidir_rx"));
}

#[test]
fn on_air_weak_narrow_uses_robust_bpsk_short_sack_without_double_bw_shift() {
    // On-air narrow `rx` logs already carry 400-baud `est_snr_db` (`snr_ref_bw_hz = 400.0`).
    // At 3.0 dB (< 6.5 dB), `bundle.rs` must pick `GearId::G0` (1.94 s Robust BPSK Short-SACK),
    // matching `runner.rs`, and must NOT add a spurious `+7.8 dB` shift.
    let weak_narrow = r#"
{"ts_utc":"2026-12-25T20:00:00.000Z","kind":"startup","callsign":"NT7S","narrow_only":true}
{"ts_utc":"2026-12-25T20:00:05.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"W7AW","dst":"NT7S","gear":"N1","seq":1,"rv":0,"payload_bytes":240,"snr_db":3.0,"evm_db":-8.0}
{"ts_utc":"2026-12-25T20:00:18.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"W7AW","dst":"NT7S","gear":"N1","seq":2,"rv":0,"payload_bytes":240,"snr_db":3.0,"evm_db":-8.0}
"#;
    let parsed = parse_session_jsonl_str(weak_narrow).unwrap();
    let reps = grade_on_air_sessions("weak_narrow", &parsed, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 1);
    let expected = ohf_bench::capacity::evaluate_genie_ceilings(
        3.0,
        None,
        0.0,
        0.0,
        true,
        0.30,
        0.015,
        ohf_proto::GearId::G0,
    );
    let wrong_n1 = ohf_bench::capacity::evaluate_genie_ceilings(
        3.0,
        None,
        0.0,
        0.0,
        true,
        0.30,
        0.015,
        ohf_proto::GearId::N1,
    );
    assert!(
        (reps[0].scorecard.genie_l2_bps - expected.genie_l2_bps).abs() < 1.0,
        "weak narrow on-air genie_l2 ({:.2}) must match G0 robust Short-SACK ({:.2}), not N1 ({:.2})",
        reps[0].scorecard.genie_l2_bps,
        expected.genie_l2_bps,
        wrong_n1.genie_l2_bps
    );
}

#[test]
fn on_air_scorecard_avoids_double_counting_thermal_noise_and_static_ssb_delay() {
    // Real IC-7300 -> IC-705 bench telemetry (v0.6.2-beta.1 T1): SNR +16.6 dB, total post-EQ EVM
    // -14.3 dB, static SSB DSP filter delay spread 0.35 ms, coherence 1.0 (0 Hz Doppler), flat
    // center passband [3..13]. Previously `bundle.rs` double-counted thermal noise + applied a
    // Rayleigh fade penalty, lowering Genie-L2 to ~2525 bps and inflating eta to 144%.
    let ssb_groundwave = r#"
{"ts_utc":"2026-12-25T23:33:30.000Z","kind":"startup","callsign":"NT7S-1","narrow_only":false}
{"ts_utc":"2026-12-25T23:33:48.000Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S-2","dst":"NT7S-1","gear":"G4","seq":1,"rv":0,"payload_bytes":4591,"snr_db":16.6,"evm_db":-14.3,"delay_spread_ms":0.35,"coherence":1.0,"doppler_hz":0.0,"h_profile_db":[-7.6,-3.0,-1.2,-0.7,-0.2,0.2,0.7,0.5,0.5,0.9,1.5,0.8,0.2,-0.4,-2.0,-5.6]}
{"ts_utc":"2026-12-25T23:33:57.400Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S-2","dst":"NT7S-1","gear":"G4","seq":2,"rv":0,"payload_bytes":4591,"snr_db":16.6,"evm_db":-14.3,"delay_spread_ms":0.35,"coherence":1.0,"doppler_hz":0.0,"h_profile_db":[-7.6,-3.0,-1.2,-0.7,-0.2,0.2,0.7,0.5,0.5,0.9,1.5,0.8,0.2,-0.4,-2.0,-5.6]}
"#;
    let parsed = parse_session_jsonl_str(ssb_groundwave).unwrap();
    let reps = grade_on_air_sessions("ic7300_bench", &parsed, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(reps.len(), 1);
    let g_l2 = reps[0].scorecard.genie_l2_bps;
    assert!(
        (3_800.0..=4_800.0).contains(&g_l2),
        "static SSB groundwave Genie-L2 should sit in 3800..4800 bps (no thermal double-count or fade penalty), got {g_l2:.1}"
    );
    assert!(
        reps[0].scorecard.eta_genie_l2 <= 1.02,
        "static SSB groundwave eta_genie_l2 must stay <= 102%, got {:.1}%",
        reps[0].scorecard.eta_genie_l2 * 100.0
    );

    // Real IC-705 -> IC-7300 OHF500 Phase B N5 bench telemetry: coherence=0.997..0.998 maps to
    // ~0.10-0.12 Hz finite-UW apparent Doppler, which must NOT trigger fading width=1.6 in Genie-L2.
    let narrow_static = r#"
{"ts_utc":"2026-12-25T23:56:47.000Z","kind":"startup","callsign":"NT7S-2","narrow_only":true}
{"ts_utc":"2026-12-25T23:58:27.850Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S-1","dst":"NT7S-2","gear":"N5","seq":1,"rv":0,"payload_bytes":2979,"snr_db":23.35,"evm_db":-20.86,"delay_spread_ms":0.0,"coherence":0.998}
{"ts_utc":"2026-12-25T23:58:27.971Z","kind":"tx","ftype":"SACK","dst":"NT7S-1","gear":"N0","seq":10,"rv":0,"wire_bytes":12,"dur_sec":1.54}
{"ts_utc":"2026-12-25T23:58:50.999Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA_BURST","src":"NT7S-1","dst":"NT7S-2","gear":"N5","seq":2,"rv":0,"payload_bytes":2979,"snr_db":23.14,"evm_db":-20.14,"delay_spread_ms":0.0,"coherence":0.997}
{"ts_utc":"2026-12-25T23:58:51.113Z","kind":"tx","ftype":"SACK","dst":"NT7S-1","gear":"N0","seq":11,"rv":0,"wire_bytes":12,"dur_sec":1.54}
{"ts_utc":"2026-12-25T23:58:59.363Z","kind":"rx","hdr_ok":true,"pay_ok":true,"ftype":"DATA","src":"NT7S-1","dst":"NT7S-2","gear":"N5","seq":3,"rv":0,"payload_bytes":373,"snr_db":23.75,"evm_db":-21.23,"delay_spread_ms":0.0,"coherence":0.998}
{"ts_utc":"2026-12-25T23:58:59.518Z","kind":"tx","ftype":"SACK","dst":"NT7S-1","gear":"N0","seq":12,"rv":0,"wire_bytes":12,"dur_sec":1.54}
"#;
    let pn = parse_session_jsonl_str(narrow_static).unwrap();
    let rn = grade_on_air_sessions("ic705_n5_bench", &pn, None, None, None, false, GradeOptions::default()).unwrap();
    assert_eq!(rn.len(), 1);
    assert!(
        (980.0..=1_120.0).contains(&rn[0].scorecard.genie_l2_bps),
        "static N5 bench Genie-L2 should sit in 980..1120 bps (no 0.1 Hz Doppler fading penalty), got {:.1}",
        rn[0].scorecard.genie_l2_bps
    );
    assert!(
        rn[0].scorecard.eta_genie_l2 <= 1.02,
        "static N5 bench eta_genie_l2 must stay <= 102%, got {:.1}%",
        rn[0].scorecard.eta_genie_l2 * 100.0
    );
}

#[test]
fn g1h_bridges_g1_to_g2_gap_in_virtual_time_qso() {
    // +9.5 dB PEP (~+3.0 dB average RX SNR on Class AB PA): dead center in the G1 (-3.8 dB) ->
    // G2 (+2.7 dB cliff, +6.5 dB upshift) gap where legacy v0.6.2 was trapped on 600 bps G1.
    let mut sc = scenario_by_name("awgn_weak_5db").unwrap();
    sc.name = "awgn_g1h_gap_9_5db".to_owned();
    sc.a_to_b.snr_pep_db = 9.5;
    sc.b_to_a.snr_pep_db = 9.5;
    sc.payload_bytes = 3_000;

    let res = run_qso_scenario(&sc);
    let c = &res.scorecard;
    eprintln!(
        "[G1H gap 9.5dB PEP] rx_snr={:+.1} dB actual={:.0} bps genie_l2={:.0} bps eta={:.1}% gears={:?}",
        c.mean_rx_snr_db,
        c.actual_goodput_bps,
        c.genie_l2_bps,
        c.eta_genie_l2 * 100.0,
        c.gear_hist
    );
    assert!(c.connected && c.completed && c.sha256_ok);
    let g1h_bursts = c.gear_hist.get("G1H").copied().unwrap_or(0);
    assert!(
        g1h_bursts >= 2,
        "expected v0.7 wide session at +9.5 dB PEP to transmit on G1H, got gear_hist={:?}",
        c.gear_hist
    );
    assert!(
        c.actual_goodput_bps >= 550.0,
        "G1H in the G1->G2 gap should exceed G1's ~350 bps ceiling (>= 550 bps), got {:.0} bps",
        c.actual_goodput_bps
    );
}
