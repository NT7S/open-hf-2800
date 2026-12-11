//! Maidenhead path geometry, geomagnetic latitude, Kp -> ITU-R F.1487 fading regime mapping,
//! and offline climatological SNR decile envelope estimator.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use crate::capacity::REF_NOISE_BW_HZ;
use crate::channel::ChannelPreset;
use crate::prop::itu_p372::{noise_floor_dbm, NoiseEnvironment};
use crate::prop::swpc::SpaceWeatherSnapshot;

const EARTH_RADIUS_KM: f64 = 6371.0;

/// Decode a 4- or 6-character Maidenhead grid locator (e.g. `"CN85"`, `"CN85ic"`) to `(lat_deg, lon_deg)`.
pub fn parse_maidenhead(grid: &str) -> Option<(f64, f64)> {
    let g = grid.trim();
    if g.len() < 4 {
        return None;
    }
    let b = g.as_bytes();
    let f_lon = b[0].to_ascii_uppercase();
    let f_lat = b[1].to_ascii_uppercase();
    if !(b'A'..=b'R').contains(&f_lon) || !(b'A'..=b'R').contains(&f_lat) {
        return None;
    }
    if !b[2].is_ascii_digit() || !b[3].is_ascii_digit() {
        return None;
    }
    let mut lon = ((f_lon - b'A') as f64) * 20.0 - 180.0 + ((b[2] - b'0') as f64) * 2.0;
    let mut lat = ((f_lat - b'A') as f64) * 10.0 - 90.0 + ((b[3] - b'0') as f64) * 1.0;

    if g.len() >= 6 {
        let s_lon = b[4].to_ascii_lowercase();
        let s_lat = b[5].to_ascii_lowercase();
        if (b'a'..=b'x').contains(&s_lon) && (b'a'..=b'x').contains(&s_lat) {
            lon += ((s_lon - b'a') as f64 + 0.5) * (2.0 / 24.0);
            lat += ((s_lat - b'a') as f64 + 0.5) * (1.0 / 24.0);
            return Some((lat, lon));
        }
    }
    // 4-char center
    lon += 1.0;
    lat += 0.5;
    Some((lat, lon))
}

/// Great-circle distance (km) and midpoint `(lat_deg, lon_deg)` between two coordinates.
pub fn great_circle_km_and_midpoint(
    lat1_deg: f64,
    lon1_deg: f64,
    lat2_deg: f64,
    lon2_deg: f64,
) -> (f64, f64, f64) {
    let p1 = lat1_deg.to_radians();
    let p2 = lat2_deg.to_radians();
    let l1 = lon1_deg.to_radians();
    let l2 = lon2_deg.to_radians();
    let dp = p2 - p1;
    let dl = l2 - l1;

    let a = (dp * 0.5).sin().powi(2) + p1.cos() * p2.cos() * (dl * 0.5).sin().powi(2);
    let c = 2.0 * a.clamp(0.0, 1.0).sqrt().asin();
    let dist_km = EARTH_RADIUS_KM * c;

    let bx = p2.cos() * dl.cos();
    let by = p2.cos() * dl.sin();
    let mid_lat = (p1.sin() + p2.sin()).atan2(((p1.cos() + bx).powi(2) + by.powi(2)).sqrt());
    let mid_lon = l1 + by.atan2(p1.cos() + bx);
    (dist_km, mid_lat.to_degrees(), mid_lon.to_degrees())
}

/// Centered-dipole geomagnetic latitude `Phi_m` (degrees) for geographic `(lat_deg, lon_deg)`.
/// Uses IGRF-13 north geomagnetic pole (`80.65 deg N, -72.68 deg E`).
pub fn geomagnetic_latitude_deg(lat_deg: f64, lon_deg: f64) -> f64 {
    let phi = lat_deg.to_radians();
    let lam = lon_deg.to_radians();
    let phi_p = 80.65_f64.to_radians();
    let lam_p = (-72.68_f64).to_radians();
    let sin_m = phi.sin() * phi_p.sin() + phi.cos() * phi_p.cos() * (lam - lam_p).cos();
    sin_m.clamp(-1.0, 1.0).asin().to_degrees()
}

/// Inputs describing a physical HF circuit & geomagnetic environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropagationQuery {
    pub grid_tx: String,
    pub grid_rx: String,
    pub freq_mhz: f64,
    /// Transmitter PEP power in Watts.
    pub tx_power_w: f64,
    /// Transmitter antenna gain (dBi) at takeoff angle.
    pub tx_ant_gain_dbi: f64,
    /// Receiver antenna gain (dBi).
    pub rx_ant_gain_dbi: f64,
    pub rx_noise_env: NoiseEnvironment,
    /// UTC hour `[0..24)` for day/night D-layer & atmospheric noise approximation.
    pub utc_hour: f64,
    /// UTC `(year, month)` of the QSO; selects the VOACAP monthly median (defaults to the
    /// current month when unknown).
    #[serde(default)]
    pub utc_year_month: Option<(i32, u32)>,
    pub space_weather: SpaceWeatherSnapshot,
}

/// Predicted climatological SNR envelope & expected ITU-R F.1487 fading regime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PropagationEnvelope {
    pub model_name: String,
    pub distance_km: f64,
    pub midpoint_geo_lat_deg: f64,
    pub midpoint_geomag_lat_deg: f64,
    pub estimated_hops: u32,
    pub expected_regime: ChannelPreset,
    pub expected_delay_spread_ms: f64,
    pub expected_doppler_hz: f64,
    /// Climatological 10th / 50th (median) / 90th percentile PEP-referenced SNR in 2500 Hz BW (dB).
    pub snr_10_db: f64,
    pub snr_50_db: f64,
    pub snr_90_db: f64,
    pub rx_noise_floor_dbm: f64,
    pub erp_dbm: f64,
    pub notes: Vec<String>,
}

/// Map path geometry + space weather to expected ITU-R F.1487 fading regime and climatological SNR deciles.
pub fn predict_propagation_envelope(q: &PropagationQuery) -> PropagationEnvelope {
    let (lat1, lon1) = parse_maidenhead(&q.grid_tx).unwrap_or((45.1, -123.2)); // Amity, OR fallback
    let (lat2, lon2) = parse_maidenhead(&q.grid_rx).unwrap_or((47.6, -122.3)); // Seattle fallback
    let (dist_km, mid_lat, mid_lon) = great_circle_km_and_midpoint(lat1, lon1, lat2, lon2);
    let geomag_lat = geomagnetic_latitude_deg(mid_lat, mid_lon);
    let abs_glat = geomag_lat.abs();

    let kp = q.space_weather.kp.clamp(0.0, 9.0);
    let sfi = q.space_weather.sfi.clamp(65.0, 300.0);

    // Local solar time at path midpoint (approximate)
    let local_hour = (q.utc_hour + mid_lon / 15.0).rem_euclid(24.0);
    let is_night = !(6.5..=18.5).contains(&local_hour);
    let solar_zenith_cos = if is_night {
        0.0
    } else {
        ((local_hour - 6.5) / 12.0 * PI).sin().max(0.0)
    };

    // Map (geomag_lat, Kp, distance) -> ITU-R F.1487 regime
    let is_nvis = dist_km < 450.0 && q.freq_mhz <= 10.5;
    let expected_regime = if abs_glat >= 60.0 || (abs_glat >= 54.0 && kp >= 5.0) {
        ChannelPreset::Auroral
    } else if is_nvis && kp >= 3.0 {
        ChannelPreset::Nvis
    } else if kp >= 5.0 {
        ChannelPreset::Disturbed
    } else if kp >= 3.0 || is_nvis {
        ChannelPreset::Moderate
    } else {
        ChannelPreset::Quiet
    };
    let cfg = expected_regime.config();
    let expected_delay_spread_ms = if cfg.delays_ms.len() >= 2 {
        0.5 * (cfg.delays_ms[cfg.delays_ms.len() - 1] - cfg.delays_ms[0])
    } else {
        0.0
    };
    let expected_doppler_hz = cfg.doppler_spread_hz;

    // Physical HF skywave path-loss proxy (F2 height ~ 280 km):
    //   slant_km per hop -> FSPL + ground reflection + D-layer solar absorption + geomagnetic storm loss
    let hops = ((dist_km / 2800.0).ceil() as u32).max(1);
    let hop_ground_km = dist_km / (hops as f64);
    let f2_h_km: f64 = if is_night { 320.0 } else { 260.0 };
    let slant_hop_km = (hop_ground_km * hop_ground_km + (2.0_f64 * f2_h_km).powi(2)).sqrt();
    let total_slant_km = (slant_hop_km * (hops as f64)).max(50.0);

    let fspl_db = 32.44 + 20.0 * q.freq_mhz.max(1.5).log10() + 20.0 * total_slant_km.log10();
    // D-layer non-deviative absorption scales ~ (1 + 0.0037*SFI) * cos^0.75(chi) / (f_mhz + 1.4)^2
    let d_layer_loss_db = (hops as f64)
        * 180.0
        * (1.0 + 0.003 * (sfi - 70.0))
        * solar_zenith_cos.powf(0.75)
        / (q.freq_mhz.max(1.5) + 1.4).powi(2);
    // Ground reflection & ionospheric focusing/deviative overhead per hop (~4 dB/hop)
    let hop_misc_loss_db = 4.0 * (hops as f64) + 3.0 * ((hops.saturating_sub(1)) as f64);
    // Geomagnetic storm absorption (stronger at high geomagnetic latitudes and elevated Kp)
    let auroral_weight = ((abs_glat - 42.0) / 20.0).clamp(0.15, 2.0);
    let storm_loss_db = (kp - 2.0).max(0.0) * 2.2 * auroral_weight;

    let erp_dbm = 10.0 * q.tx_power_w.max(0.1).log10() + 30.0 + q.tx_ant_gain_dbi;
    let rx_sig_dbm = erp_dbm + q.rx_ant_gain_dbi - (fspl_db + d_layer_loss_db + hop_misc_loss_db + storm_loss_db);
    let rx_noise_dbm = noise_floor_dbm(q.freq_mhz, REF_NOISE_BW_HZ, q.rx_noise_env, is_night);
    let snr_50_db = rx_sig_dbm - rx_noise_dbm;

    // ITU-R P.533 climatological decile spread widens during disturbed geomagnetic conditions
    let decile_half_width = 10.5 + (kp - 2.0).max(0.0) * 1.2;

    let mut notes = vec![format!(
        "Built-in offline ITU-R P.372 + skywave proxy (decile half-width +/-{decile_half_width:.1} dB; climatological envelope only)"
    )];
    if is_nvis {
        notes.push("Short-range NVIS path (<450 km): high takeoff angle; VOACAP often under-predicts NVIS.".to_owned());
    }
    if kp >= 5.0 {
        notes.push(format!(
            "Geomagnetic storm (Kp={kp:.1}): expect elevated Doppler spread & absorption."
        ));
    }

    PropagationEnvelope {
        model_name: "ohf-offline-itu-p372-skywave".to_owned(),
        distance_km: dist_km,
        midpoint_geo_lat_deg: mid_lat,
        midpoint_geomag_lat_deg: geomag_lat,
        estimated_hops: hops,
        expected_regime,
        expected_delay_spread_ms,
        expected_doppler_hz,
        snr_10_db: snr_50_db - decile_half_width,
        snr_50_db,
        snr_90_db: snr_50_db + decile_half_width,
        rx_noise_floor_dbm: rx_noise_dbm,
        erp_dbm,
        notes,
    }
}
