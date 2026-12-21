//! Independent physics-grounded multi-mode HF ionospheric propagation simulator for
//! training and held-out benchmarking of `ohf-app::advisor` (`prop-gbdt-v1`).
//!
//! Models (independently of `advisor::extract_prop_features`):
//! - Multi-hop F2 skywave (`n = 1..=7` hops, selecting strongest propagating hop mode)
//! - Correlated day-to-day ionospheric `foF2` variability (`sigma ~ 14%`)
//! - Seasonal winter daytime F2 anomaly & low-latitude post-sunset enhancement
//! - D-layer non-deviative absorption across all `2*n` D-region crossings
//! - Grey-line terminator ducting enhancement
//! - Auroral oval / polar-cap geomagnetic storm absorption (`Kp >= 4`, `|lat| > 55 deg`)
//! - Summer mid-latitude Sporadic-E (`Es`) openings on `15m/12m/10m/6m` (`700..2300 km`)
//! - Short-range groundwave (`< 120 km`) on low bands (`160m/80m/40m`)
//! - ITU-R P.372 frequency-dependent atmospheric/man-made external noise floor `Fa(f)`

use std::f64::consts::PI;

use chrono::{DateTime, Datelike, TimeZone, Utc};
use ohf_app::advisor::{great_circle_path, slerp_latlon, solar_elevation_deg, SolarIndices};

use crate::channel::Rng64;

/// Standard HF + 6m amateur bands evaluated by the propagation datagen and held-out benchmark.
pub const PROP_BANDS: [(&str, f64); 11] = [
    ("160m", 1.845),
    ("80m", 3.581),
    ("60m", 5.357),
    ("40m", 7.078),
    ("30m", 10.130),
    ("20m", 14.115),
    ("17m", 18.105),
    ("15m", 21.115),
    ("12m", 24.925),
    ("10m", 28.115),
    ("6m", 50.313),
];

/// Day-specific stochastic ionospheric state shared across all bands evaluated on one path.
#[derive(Debug, Clone, Copy)]
pub struct IonosphereDraw {
    /// Multiplicative day-to-day foF2 variability (~N(1.0, 0.13), clamped 0.65..1.40).
    pub fof2_scale: f64,
    /// Additive QRN noise fluctuation (dB, ~N(0, 2.5)).
    pub qrn_jitter_db: f64,
    /// Stochastic Sporadic-E cloud critical frequency `foEs` (MHz, 0 if no Es cloud).
    pub foes_mhz: f64,
    /// Per-path slow fading / antenna polarization offset (dB).
    pub path_offset_db: f64,
}

fn next_normal(rng: &mut Rng64) -> f64 {
    let u1 = rng.next_f64().max(1e-12);
    let u2 = rng.next_f64();
    (-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()
}

pub fn draw_ionosphere(
    mid_lat: f64,
    doy: u32,
    solar: &SolarIndices,
    rng: &mut Rng64,
) -> IonosphereDraw {
    let fof2_scale = (1.0 + 0.13 * next_normal(rng)).clamp(0.65, 1.40);
    let qrn_jitter_db = (2.5 * next_normal(rng)).clamp(-6.0, 8.0);
    let path_offset_db = (2.2 * next_normal(rng)).clamp(-6.0, 6.0);

    // Mid-latitude summer Sporadic-E cloud draw
    let nh_season = (2.0 * PI * ((doy as f64) - 172.0) / 365.25).cos();
    let hemi_season = if mid_lat >= 0.0 { nh_season } else { -nh_season };
    let mid_lat_ok = (18.0..=62.0).contains(&mid_lat.abs());
    let es_prob = if mid_lat_ok && hemi_season > 0.25 {
        0.10 + 0.30 * ((hemi_season - 0.25) / 0.75)
    } else if mid_lat_ok {
        0.04
    } else {
        0.02
    };
    let foes_mhz = if rng.next_f64() < es_prob {
        let base = 4.5 + 4.8 * rng.next_f64() + 0.008 * (solar.sfi as f64 - 100.0);
        base.clamp(3.0, 12.5)
    } else {
        0.0
    };

    IonosphereDraw {
        fof2_scale,
        qrn_jitter_db,
        foes_mhz,
        path_offset_db,
    }
}

/// Independent ground-truth F2 critical frequency model (includes local-time equatorial
/// pre-reversal enhancement, storm-time negative/positive phases, and day-to-day variability).
fn true_fof2_mhz(
    lat_deg: f64,
    lon_deg: f64,
    utc: DateTime<Utc>,
    sfi: f64,
    kp: f64,
    draw: &IonosphereDraw,
) -> f64 {
    let elev = solar_elevation_deg(lat_deg, lon_deg, utc);
    let doy = utc.ordinal() as f64;
    let nh_season = (2.0 * PI * (doy - 172.0) / 365.25).cos();
    let hemi_s = if lat_deg >= 0.0 { nh_season } else { -nh_season };
    let lat_abs = lat_deg.abs();

    let sfi_eff = sfi.clamp(65.0, 260.0);
    let r_sun = ((sfi_eff - 52.0) / 105.0).max(0.14).powf(0.58);
    let cos_chi = elev.to_radians().sin().max(0.0);

    // Local solar hour for post-sunset F2 persistence & equatorial pre-reversal enhancement
    let utc_h = (utc.timestamp() % 86400) as f64 / 3600.0;
    let local_h = (utc_h + lon_deg / 15.0).rem_euclid(24.0);
    let eq_pre_rev = if lat_abs < 28.0 && (18.5..=22.5).contains(&local_h) {
        1.14
    } else {
        1.0
    };
    // Equatorial Appleton crests near +/-16 deg magnetic/geographic latitude
    let crest = 1.0 + 0.20 * (-((lat_abs - 16.0) / 14.0).powi(2)).exp();
    let high_lat_trough = 1.0 - 0.26 * ((lat_abs - 56.0) / 30.0).clamp(0.0, 1.0);

    // Winter daytime F2 anomaly (+12% in winter noon at mid latitudes) vs summer night maintenance
    let winter_anom = if elev > 10.0 && (25.0..=60.0).contains(&lat_abs) {
        1.0 - 0.11 * hemi_s
    } else {
        1.0
    };

    let day_f = 3.1 + 5.9 * cos_chi.powf(0.42) * winter_anom;
    let night_decay = if elev < 0.0 {
        let dark = ((-elev) / 42.0).clamp(0.0, 1.0);
        // Pre-dawn trough near 04:00-06:00 local time
        let predawn = if (3.0..=6.5).contains(&local_h) { 0.45 } else { 0.0 };
        -(0.85 * dark * (1.0 - 0.38 * hemi_s) + predawn)
    } else {
        0.0
    };

    let storm = 1.0
        - 0.065 * (kp - 2.5).max(0.0) * (0.35 + 0.65 * ((lat_abs - 28.0) / 34.0).clamp(0.0, 1.0));
    ((day_f + night_decay).max(1.5)
        * r_sun
        * crest
        * high_lat_trough
        * eq_pre_rev
        * storm.clamp(0.40, 1.05)
        * draw.fof2_scale)
        .clamp(1.4, 18.0)
}

/// ITU-R P.372 external atmospheric + man-made noise floor relative to 20m (dB).
fn external_noise_penalty_db(band_mhz: f64, is_night: bool, hemi_season: f64) -> f64 {
    // Low HF bands carry much higher atmospheric QRN + urban noise floor, especially summer nights
    let base = 24.0 * (14.0 / band_mhz.max(1.8)).log10().max(0.0).powf(1.35);
    let night_qrn = if is_night && band_mhz < 10.0 {
        (3.5 + 3.0 * hemi_season.max(0.0)) * (10.0 - band_mhz) / 8.0
    } else {
        0.0
    };
    base + night_qrn
}

/// Simulate realistic received `SNR_2500` (dB) on one HF path & band across F2, Es, and groundwave.
#[allow(clippy::too_many_arguments)]
pub fn simulate_hf_path_snr_db(
    tx: (f64, f64),
    rx: (f64, f64),
    utc: DateTime<Utc>,
    band_mhz: f64,
    solar: &SolarIndices,
    tx_pwr_dbm: f64,
    draw: &IonosphereDraw,
    rng: &mut Rng64,
) -> f64 {
    let (dist_km, _) = great_circle_path(tx, rx);
    let sfi = (solar.sfi as f64).clamp(65.0, 260.0);
    let kp = (solar.kp as f64).clamp(0.0, 9.0);
    let mid = slerp_latlon(tx, rx, 0.5);
    let doy = utc.ordinal() as f64;
    let nh_season = (2.0 * PI * (doy - 172.0) / 365.25).cos();
    let hemi_s = if mid.0 >= 0.0 { nh_season } else { -nh_season };
    let rx_elev = solar_elevation_deg(rx.0, rx.1, utc);
    let tx_elev = solar_elevation_deg(tx.0, tx.1, utc);

    // Typical ham antenna efficiency penalty on 160m/80m (compromise dipoles/verticals)
    let ant_eff_db = if band_mhz < 2.2 {
        -6.5
    } else if band_mhz < 4.5 {
        -3.0
    } else if band_mhz < 6.5 {
        -1.5
    } else {
        0.0
    };
    let noise_pen_db = external_noise_penalty_db(band_mhz, rx_elev < -4.0, hemi_s);
    let pwr_rel_db = (tx_pwr_dbm - 40.0).clamp(-20.0, 20.0); // 40 dBm = 10 W reference

    let mut best_snr_db = -38.0_f64;

    // 1. Short-range groundwave (< 140 km, mainly 160m/80m/40m)
    if dist_km < 160.0 {
        let gw_loss = 0.08 * dist_km * (band_mhz / 3.5).powf(0.85) + 18.0 * (dist_km.max(5.0) / 20.0).log10();
        let gw_snr = 26.0 + pwr_rel_db + ant_eff_db - gw_loss - 0.5 * noise_pen_db;
        best_snr_db = best_snr_db.max(gw_snr);
    }

    // 2. Multi-hop F2 skywave (`n = 1..=7` hops, pick strongest feasible mode)
    let min_hops = ((dist_km / 3800.0).ceil() as usize).clamp(1, 7);
    let max_hops = (min_hops + 2).min(7);
    for n_hops in min_hops..=max_hops {
        let hop_km = dist_km / (n_hops as f64);
        if hop_km > 3900.0 {
            continue;
        }
        // Obliquity M factor at F2 height 310 km
        let h_f2 = 310.0;
        let r_e = 6371.0;
        let half = (hop_km * 0.5) / r_e;
        let sin_i = (r_e * half.sin())
            / (r_e * r_e + (r_e + h_f2).powi(2) - 2.0 * r_e * (r_e + h_f2) * half.cos())
                .sqrt()
                .max(1.0);
        let sec_i = 1.0 / (1.0 - sin_i * sin_i).max(0.055).sqrt();
        let m_fac = (1.0 + 0.90 * (sec_i - 1.0)).clamp(1.0, 3.55);

        // Evaluate all `n_hops` reflection control points
        let mut path_muf = f64::INFINITY;
        let mut sum_d_abs = 0.0_f64;
        let mut sum_auroral = 0.0_f64;
        let mut min_abs_elev = tx_elev.abs().min(rx_elev.abs());

        for k in 0..n_hops {
            let frac = ((k as f64) + 0.5) / (n_hops as f64);
            let pt = slerp_latlon(tx, rx, frac);
            let elev = solar_elevation_deg(pt.0, pt.1, utc);
            min_abs_elev = min_abs_elev.min(elev.abs());
            let fof2 = true_fof2_mhz(pt.0, pt.1, utc, sfi, kp, draw);
            path_muf = path_muf.min(fof2 * m_fac);

            let cos_chi = elev.to_radians().sin().max(0.0);
            // Two D-region crossings per hop
            let hop_d_abs = (1.0 + 0.0045 * sfi) * cos_chi.powf(0.85) * 42.0
                / (band_mhz + 1.3).powi(2);
            sum_d_abs += hop_d_abs;

            if pt.0.abs() > 52.0 && kp > 1.8 {
                let lat_w = ((pt.0.abs() - 52.0) / 18.0).clamp(0.0, 1.6);
                sum_auroral += lat_w * (kp - 1.8).powf(1.4) * (13.0 / (band_mhz + 2.8));
            }
        }

        // Above-MUF sharp cliff (F2 ray penetrates ionosphere into space!)
        let ratio = band_mhz / path_muf.max(1.4);
        let muf_loss_db = if ratio <= 0.96 {
            0.0
        } else if ratio <= 1.05 {
            // Near MUF focusing/edge transition
            25.0 * (ratio - 0.96)
        } else {
            // Sharp above-MUF penetration cliff
            2.25 + 48.0 * (ratio - 1.05).powf(1.25)
        };

        // High-angle NVIS radiation geometry loss when hop_km < 300 km on higher bands
        let nvis_pen_db = if hop_km < 400.0 && band_mhz > 10.5 {
            6.0 * ((400.0 - hop_km) / 400.0)
        } else {
            0.0
        };

        // Path geometric spreading + ground reflection losses + fading margin
        let slant_km = (n_hops as f64) * ((hop_km * hop_km) + (2.0 * h_f2).powi(2)).sqrt();
        let spread_loss_db = 20.0 * (slant_km / 800.0).max(0.4).log10() + 8.0 * (band_mhz / 14.0).log10();
        let ground_loss_db = 2.4 * ((n_hops - 1) as f64);
        let greyline_gain_db = 4.5 * (-(min_abs_elev / 7.5).powi(2)).exp();
        let fading_pen_db = 1.5 * ((n_hops - 1) as f64) + 0.5 * (kp - 3.0).max(0.0);

        let f2_snr = 22.0 + pwr_rel_db + ant_eff_db + greyline_gain_db
            - spread_loss_db
            - ground_loss_db
            - sum_d_abs
            - sum_auroral
            - muf_loss_db
            - nvis_pen_db
            - fading_pen_db
            - 0.65 * noise_pen_db;
        best_snr_db = best_snr_db.max(f2_snr);
    }

    // 3. Single-hop Sporadic-E (`Es`) mode for 700..2300 km on higher bands (15m/12m/10m/6m)
    if draw.foes_mhz > 0.0 && (650.0..=2350.0).contains(&dist_km) && band_mhz >= 14.0 {
        // Es layer at ~110 km -> obliquity M ~ 4.8..5.3
        let es_muf = draw.foes_mhz * 5.0;
        let es_ratio = band_mhz / es_muf;
        let es_cliff = if es_ratio <= 1.0 {
            0.0
        } else {
            55.0 * (es_ratio - 1.0).powf(1.3)
        };
        let es_snr = 17.0 + pwr_rel_db - es_cliff - 4.0 * ((dist_km - 1400.0).abs() / 900.0);
        best_snr_db = best_snr_db.max(es_snr);
    }

    // Add realistic per-band multipath/QRM residual noise
    let band_noise = (2.2 * next_normal(rng)).clamp(-6.5, 6.5);
    (best_snr_db + draw.path_offset_db - 0.35 * draw.qrn_jitter_db + band_noise).clamp(-34.0, 32.0)
}

pub type PropScenarioTuple = ((f64, f64), (f64, f64), DateTime<Utc>, SolarIndices, f64);

/// Generate a randomized realistic global HF path scenario (`tx, rx, utc, solar, tx_pwr_dbm`).
pub fn random_hf_scenario(rng: &mut Rng64) -> PropScenarioTuple {
    // Realistic ham population latitude distribution (-50..+68 deg, concentrated mid-latitudes)
    let rand_lat = |r: &mut Rng64| -> f64 {
        let u = r.next_f64();
        if u < 0.72 {
            // Northern mid-latitudes (24..62 N)
            24.0 + 38.0 * r.next_f64()
        } else if u < 0.88 {
            // Southern mid-latitudes (-46..-15 S)
            -46.0 + 31.0 * r.next_f64()
        } else if u < 0.95 {
            // Tropics (-15..+24)
            -15.0 + 39.0 * r.next_f64()
        } else {
            // High-latitude / auroral (60..72 N)
            60.0 + 12.0 * r.next_f64()
        }
    };
    let tx = (rand_lat(rng), -180.0 + 360.0 * rng.next_f64());

    // Sample realistic distance buckets: 20% NVIS/local (80-500 km), 35% regional (500-2200 km),
    // 30% continental/trans-oceanic (2200-7500 km), 15% long-haul DX (7500-17000 km)
    let du = rng.next_f64();
    let dist_km = if du < 0.20 {
        80.0 + 420.0 * rng.next_f64()
    } else if du < 0.55 {
        500.0 + 1700.0 * rng.next_f64()
    } else if du < 0.85 {
        2200.0 + 5300.0 * rng.next_f64()
    } else {
        7500.0 + 9500.0 * rng.next_f64()
    };
    let brg = 360.0 * rng.next_f64();
    let rx = ohf_app::advisor::destination_latlon(tx, brg, dist_km);

    let doy = (rng.next_u64() % 365) as i64;
    let sec = (rng.next_u64() % 86400) as i64;
    let base = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let utc = base + chrono::Duration::days(doy) + chrono::Duration::seconds(sec);

    // Solar cycle span: SFI 68..245, Kp 0..8 (skewed realistic quiet/unsettled + storm tail)
    let sfi = (68.0 + 177.0 * rng.next_f64()) as f32;
    let kp_u = rng.next_f64();
    let kp = if kp_u < 0.65 {
        (3.0 * rng.next_f64()) as f32
    } else if kp_u < 0.90 {
        (3.0 + 2.5 * rng.next_f64()) as f32
    } else {
        (5.5 + 3.0 * rng.next_f64()) as f32
    };
    let solar = SolarIndices {
        sfi,
        kp,
        a_index: ohf_app::advisor::kp_to_approx_a(kp),
        source: ohf_app::advisor::SolarSource::NoaaLive,
        updated_utc: Some(utc),
    };
    let tx_pwr_dbm = 27.0 + 23.0 * rng.next_f64(); // 0.5 W to 100 W
    (tx, rx, utc, solar, tx_pwr_dbm)
}
