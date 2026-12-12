//! End-to-end checks of the `ohf-app` narrow-IF-filter coaching detector against the real PHY
//! decoder on simulated rig filters and HF multipath.

use num_complex::Complex64;
use ohf_app::IfFilterDetector;
use ohf_bench::channel::{
    apply_if_passband_filter, apply_rapp_pa, ChannelConfig, IfFilterConfig, PaPreset, Rng64,
    WattersonPath,
};
use ohf_phy::{DecodeMode, HarqPhyModem};
use ohf_proto::{GearId, BASEBAND_FS_HZ};

/// Feed `n_bursts` G4 bursts (one every 3 s) through a Class AB PA, optional two-path Watterson
/// fading `(delay_ms, doppler_hz)` and optional rig IF filter into the detector, exactly as the
/// GUI sees them (`h_profile_db` rounded to 0.1 dB). Returns how many bursts left an alert up.
fn bursts_with_alert(
    iff: Option<IfFilterConfig>,
    multipath: Option<(f64, f64)>,
    snr_db: f64,
    seed: u64,
    n_bursts: u64,
) -> usize {
    let fs = BASEBAND_FS_HZ as f64;
    let mut rng = Rng64::from_seed(seed);
    let mut path = multipath.map(|(d, dop)| {
        let cfg = ChannelConfig {
            name: "two-path".into(),
            delays_ms: vec![0.0, d],
            doppler_spread_hz: dop,
            path_powers: vec![0.5, 0.5],
            fading: true,
            num_sinusoids: 64,
        };
        WattersonPath::new(cfg, &mut rng)
    });
    let pa = PaPreset::Tier1ClassAb;
    let mut modem = HarqPhyModem::default();
    let mut det = IfFilterDetector::default();
    let mut alerts = 0;
    for b in 0..n_bursts {
        let payload: Vec<u8> = (0..600u32)
            .map(|i| ((i + b as u32 * 7).wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let tx = modem
            .encode_harq_burst_default(&payload, GearId::G4, "NT7S", b as u16, 0)
            .unwrap();
        let p = tx.baseband_iq.iter().map(|c| c.norm_sqr()).sum::<f64>()
            / tx.baseband_iq.len() as f64;
        let x: Vec<Complex64> = tx.baseband_iq.iter().map(|c| c / p.sqrt()).collect();
        let mut y = apply_rapp_pa(&x, &pa.config(), pa.calibrated_ibo_db(Some(GearId::G4))).y;
        if let Some(w) = path.as_mut() {
            y = w.apply(&y, fs, b as f64 * 3.0, 2400.0, 64).y;
        }
        if let Some(cfg) = &iff {
            y = apply_if_passband_filter(&y, fs, cfg);
        }
        let py = y.iter().map(|c| c.norm_sqr()).sum::<f64>() / y.len() as f64;
        let nv = py / 10f64.powf(snr_db / 10.0) * (fs / 2500.0);
        let pad = 4000;
        let mut rx: Vec<Complex64> = (0..y.len() + 2 * pad).map(|_| rng.complex_normal(nv)).collect();
        for (i, s) in y.iter().enumerate() {
            rx[pad + i] += s;
        }
        let r = modem.decode_harq_baseband(&rx, DecodeMode::Wide, 250.0, None, 3, 1500.0);
        if !r.header_ok || r.ch_h_profile_db.len() != 16 {
            continue;
        }
        let prof: Vec<f32> = r
            .ch_h_profile_db
            .iter()
            .map(|&v| ((f64::from(v) * 10.0).round() / 10.0) as f32)
            .collect();
        if det
            .on_burst(&prof, true, Some(r.est_snr_db as f32), r.delay_spread_ms as f32)
            .is_some()
        {
            alerts += 1;
        }
    }
    alerts
}

fn filt(bw_hz: f64, offset_hz: f64) -> Option<IfFilterConfig> {
    Some(IfFilterConfig { passband_bw_hz: bw_hz, center_offset_hz: offset_hz })
}

#[test]
fn narrow_if_alert_catches_narrow_filters_and_spares_wide_ones() {
    for (name, cfg, expect) in [
        ("no filter", None, false),
        ("2.8 kHz", filt(2800.0, 0.0), false),
        ("2.4 kHz", filt(2400.0, 0.0), true),
        ("2.4 kHz shifted -200 Hz", filt(2400.0, -200.0), true),
    ] {
        let n = bursts_with_alert(cfg, None, 12.0, 10, 30);
        assert_eq!(n > 0, expect, "{name}: {n} bursts with NARROW IF FILTER alert");
    }
}

#[test]
fn narrow_if_alert_ignores_short_echo_multipath() {
    // Two-path echoes with no IF filter. The previous per-burst detector latched on all of these
    // (0.5 ms is close to the ITU "quiet" channel); 0.3 ms under slow fading is the hardest case.
    for (d, dop, seed) in [(0.5, 0.2, 77), (0.5, 0.05, 78), (0.3, 0.05, 78), (0.2, 1.0, 77)] {
        let n = bursts_with_alert(None, Some((d, dop)), 25.0, seed, 70);
        assert_eq!(n, 0, "{d} ms / {dop} Hz echo (seed {seed}) raised NARROW IF FILTER on {n} bursts");
    }
}
