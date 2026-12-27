//! Attended OHFD Band Hopping scheduler (`Round-Robin`, `Coordinated UTC`, and `ML Smart Hop`).
//!
//! Runs inside `ohf-app` (`AppController`) so `ohf-gui` and `ohf-tui` share the exact same
//! scheduler, bandplan resolution, solar-period logic, ML propagation scoring, and safety gates.
//!
//! Safety invariants:
//! - Defaults to **RX-only** (`tx_enabled = false`) with per-band TX opt-in checkboxes so an
//!   operator can monitor all bands while only transmitting on bands safe for their antenna/ATU.
//! - Requires live CAT frequency control (refuses to start without CAT).
//! - Any manual QSY (GUI/TUI preset or physical VFO spin >= `OHFD_HOP_MANUAL_QSY_TOL_HZ`)
//!   immediately stops hopping so the scheduler never fights the operator.
//! - Stops automatically on modem disconnect, active L2 link (`Connecting`/`Connected`),
//!   `OHFD_ABORT`, or (when TX is enabled) `TX Hold` / `unattended` mode.
//! - Inside a TX-enabled dwell, waits `settle_sec` + at least `OHFD_HOP_LISTEN_IN_MIN_SEC`
//!   (plus random stagger) so rig AGC and `ChannelBusyDetector` baseline the new band and
//!   Coordinated-UTC hoppers avoid simultaneous collisions, and never transmits a burst that
//!   would overrun the hop boundary.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ohf_proto::{BandplanProfile, CallingMode};
use serde::{Deserialize, Serialize};

use crate::advisor::{
    advise_bands, destination_latlon, maidenhead_to_latlon, solar_elevation_deg, ResolvedTarget,
    SolarIndices, SpotObservation,
};
use crate::ohfd_seq::{next_jitter_sec, ohfd_tier_duration_sec};

/// Minimum band dwell duration (seconds).
pub const OHFD_HOP_MIN_DWELL_SEC: u32 = 60;
/// Default band dwell duration (seconds — 3 min, enough for OHFD30/60 and async OHFD120).
pub const OHFD_HOP_DEFAULT_DWELL_SEC: u32 = 180;
/// Maximum band dwell duration (seconds — 30 min).
pub const OHFD_HOP_MAX_DWELL_SEC: u32 = 1800;
/// Minimum post-QSY settle window (seconds) for CAT/relay/ATU settling.
pub const OHFD_HOP_MIN_SETTLE_SEC: u32 = 2;
/// Default post-QSY settle window (seconds).
pub const OHFD_HOP_DEFAULT_SETTLE_SEC: u32 = 3;
/// Maximum post-QSY settle window (seconds).
pub const OHFD_HOP_MAX_SETTLE_SEC: u32 = 15;
/// Minimum RX listen-in after CAT settle before keying a TX burst on a new band.
pub const OHFD_HOP_LISTEN_IN_MIN_SEC: u32 = 12;
/// Minimum RX margin kept at the end of a dwell after a TX burst finishes.
pub const OHFD_HOP_POST_TX_GUARD_SEC: u32 = 15;
/// Dial shift (Hz) away from the hopper's target frequency that counts as a manual QSY.
pub const OHFD_HOP_MANUAL_QSY_TOL_HZ: f64 = 150.0;
/// Grace window (seconds) after issuing a hopper QSY before checking for manual VFO spins.
pub const OHFD_HOP_QSY_GRACE_SEC: f64 = 4.0;

/// Canonical 11-band HF+6m coordinated UTC ring (`160m..6m`). Every station whose own local
/// solar-period mask enables the canonical band for the current UTC slot lands on that exact band
/// together; bands disabled in a station's local solar mask fall back to its active bands.
pub const OHFD_HOP_CANONICAL_UTC_BANDS: [&str; 11] = [
    "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m", "10m", "6m",
];

/// Supported HF/6m band order for UI presentation.
pub const OHFD_HOP_ALL_BANDS: [&str; 11] = [
    "160m", "80m", "60m", "40m", "30m", "20m", "17m", "15m", "12m", "10m", "6m",
];

/// Band hopping scheduling strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OhfdHopMode {
    /// Step sequentially through enabled bands in band order.
    RoundRobin,
    /// Deterministic UTC-aligned slots (WSPR-style) filtered by automatic solar periods.
    #[default]
    CoordinatedUtc,
    /// `prop-gbdt-v1` Band Advisor 80/20 exploit/explore + optional sticky-on-activity dwell.
    MlSmart,
}

impl OhfdHopMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::RoundRobin => "Round-Robin",
            Self::CoordinatedUtc => "Coordinated UTC",
            Self::MlSmart => "ML Smart Hop",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::RoundRobin => "RR",
            Self::CoordinatedUtc => "UTC",
            Self::MlSmart => "ML",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "round" | "rr" | "round_robin" | "round-robin" | "seq" | "sequential" => {
                Some(Self::RoundRobin)
            }
            "utc" | "coord" | "coordinated" | "coordinated_utc" | "coordinated-utc" | "wspr" => {
                Some(Self::CoordinatedUtc)
            }
            "ml" | "smart" | "ml_smart" | "ml-smart" | "advisor" | "ai" => Some(Self::MlSmart),
            _ => None,
        }
    }
}

/// Local solar twilight/day/night phase computed from the station's Maidenhead grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SolarPeriod {
    Sunrise,
    Day,
    Sunset,
    Night,
}

impl SolarPeriod {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sunrise => "Sunrise",
            Self::Day => "Day",
            Self::Sunset => "Sunset",
            Self::Night => "Night",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Sunrise => "Sr",
            Self::Day => "Dy",
            Self::Sunset => "Ss",
            Self::Night => "Nt",
        }
    }
}

/// Classify the local solar period from a Maidenhead grid square and UTC timestamp.
///
/// Uses NOAA solar elevation (`advisor::solar_elevation_deg`):
/// - `>= +6°`: `Day`
/// - `<= -12°`: `Night`
/// - `-12° .. +6°`: `Sunrise` if elevation is rising, `Sunset` if falling.
pub fn classify_solar_period(my_grid: &str, utc: DateTime<Utc>) -> Option<SolarPeriod> {
    let (lat, lon) = maidenhead_to_latlon(my_grid)?;
    let elev_now = solar_elevation_deg(lat, lon, utc);
    if elev_now >= 6.0 {
        Some(SolarPeriod::Day)
    } else if elev_now <= -12.0 {
        Some(SolarPeriod::Night)
    } else {
        let elev_later = solar_elevation_deg(lat, lon, utc + chrono::Duration::minutes(10));
        if elev_later >= elev_now {
            Some(SolarPeriod::Sunrise)
        } else {
            Some(SolarPeriod::Sunset)
        }
    }
}

/// Per-band configuration persisted inside `OhfdHopConfig`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OhfdHopBandConfig {
    pub band: String,
    #[serde(default)]
    pub rx_enabled: bool,
    #[serde(default)]
    pub tx_enabled: bool,
    #[serde(default = "default_true")]
    pub sunrise: bool,
    #[serde(default = "default_true")]
    pub day: bool,
    #[serde(default = "default_true")]
    pub sunset: bool,
    #[serde(default = "default_true")]
    pub night: bool,
}

fn default_true() -> bool {
    true
}

impl OhfdHopBandConfig {
    /// Sensible HF propagation defaults for one amateur band.
    pub fn default_for_band(band: &str) -> Self {
        let b = band.trim().to_ascii_lowercase();
        let rx_enabled = matches!(b.as_str(), "40m" | "30m" | "20m" | "17m" | "15m" | "10m");
        let tx_enabled = matches!(b.as_str(), "40m" | "20m");
        let (sunrise, day, sunset, night) = match b.as_str() {
            "160m" | "80m" | "60m" => (true, false, true, true),
            "40m" | "30m" => (true, true, true, true),
            "20m" => (true, true, true, false),
            "17m" | "15m" | "12m" | "10m" | "6m" => (true, true, true, false),
            _ => (true, true, true, true),
        };
        Self {
            band: b,
            rx_enabled,
            tx_enabled,
            sunrise,
            day,
            sunset,
            night,
        }
    }

    pub const fn enabled_for_period(&self, period: SolarPeriod) -> bool {
        match period {
            SolarPeriod::Sunrise => self.sunrise,
            SolarPeriod::Day => self.day,
            SolarPeriod::Sunset => self.sunset,
            SolarPeriod::Night => self.night,
        }
    }
}

/// Persisted OHFD Band Hopping configuration (lives in `ClientConfig` and passed to `start_ohfd_hop`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OhfdHopConfig {
    #[serde(default)]
    pub mode: OhfdHopMode,
    /// Seconds spent on each band before hopping (default 180 s = 3 min, clamped 60..=1800 s).
    #[serde(default = "default_hop_dwell_sec")]
    pub dwell_sec: u32,
    /// Post-QSY CAT/relay/ATU settle delay (seconds, default 3 s, clamped 2..=15 s).
    #[serde(default = "default_hop_settle_sec")]
    pub settle_sec: u32,
    /// Global TX gate during hopping (default `false` = RX-only skimmer). When `true`, only
    /// bands with `tx_enabled = true` transmit once per dwell after listen-in.
    #[serde(default)]
    pub tx_enabled: bool,
    /// In `MlSmart` mode, extend a dwell by one extra slot (up to 2x) when fresh OHFD decodes
    /// arrive on the current band.
    #[serde(default = "default_true")]
    pub sticky_on_activity: bool,
    /// OHFD TX tier used when `tx_enabled` is true (`"OHFD30"`, `"OHFD60"`, `"OHFD120"`).
    #[serde(default = "default_hop_tx_tier")]
    pub tx_tier: String,
    /// When `true`, transmit schema 4 (`short_text`) instead of schema 0 (`beacon`) during TX hops.
    #[serde(default)]
    pub tx_is_short_text: bool,
    /// Optional beacon tag or short-text payload transmitted during TX hops (shared by GUI & TUI).
    #[serde(default)]
    pub tx_text: String,
    /// Per-band RX/TX/solar-period matrix (auto-filled from `BandplanProfile` if empty).
    #[serde(default)]
    pub bands: Vec<OhfdHopBandConfig>,
}

fn default_hop_dwell_sec() -> u32 {
    OHFD_HOP_DEFAULT_DWELL_SEC
}
fn default_hop_settle_sec() -> u32 {
    OHFD_HOP_DEFAULT_SETTLE_SEC
}
fn default_hop_tx_tier() -> String {
    "OHFD30".to_owned()
}

impl Default for OhfdHopConfig {
    fn default() -> Self {
        Self {
            mode: OhfdHopMode::CoordinatedUtc,
            dwell_sec: OHFD_HOP_DEFAULT_DWELL_SEC,
            settle_sec: OHFD_HOP_DEFAULT_SETTLE_SEC,
            tx_enabled: false,
            sticky_on_activity: true,
            tx_tier: "OHFD30".to_owned(),
            tx_is_short_text: false,
            tx_text: String::new(),
            bands: OHFD_HOP_ALL_BANDS
                .iter()
                .map(|b| OhfdHopBandConfig::default_for_band(b))
                .collect(),
        }
    }
}

impl OhfdHopConfig {
    pub fn sanitized(mut self) -> Self {
        self.dwell_sec = self
            .dwell_sec
            .clamp(OHFD_HOP_MIN_DWELL_SEC, OHFD_HOP_MAX_DWELL_SEC);
        self.settle_sec = self
            .settle_sec
            .clamp(OHFD_HOP_MIN_SETTLE_SEC, OHFD_HOP_MAX_SETTLE_SEC);
        self.tx_tier = match self.tx_tier.trim().to_ascii_uppercase().as_str() {
            "OHFD60" | "D60" | "60" => "OHFD60".to_owned(),
            "OHFD120" | "D120" | "120" => "OHFD120".to_owned(),
            _ => "OHFD30".to_owned(),
        };
        self.tx_text = self.tx_text.trim().to_owned();
        if self.bands.is_empty() {
            self.bands = OHFD_HOP_ALL_BANDS
                .iter()
                .map(|b| OhfdHopBandConfig::default_for_band(b))
                .collect();
        } else {
            let mut seen = std::collections::HashSet::new();
            self.bands.retain_mut(|b| {
                b.band = b.band.trim().to_ascii_lowercase();
                !b.band.is_empty() && seen.insert(b.band.clone())
            });
        }
        self
    }

    /// Ensure every band present in `profile` has an entry in `self.bands` (preserving existing
    /// toggles, keeping canonical HF/6m band order, and retaining out-of-profile saved band
    /// entries so temporarily switching regional profiles never erases user checkboxes).
    pub fn sync_with_profile(&mut self, profile: &BandplanProfile) {
        let existing: HashMap<String, OhfdHopBandConfig> = self
            .bands
            .iter()
            .map(|b| (b.band.to_ascii_lowercase(), b.clone()))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for bdef in &profile.bands {
            if bdef.calling.is_empty() {
                continue;
            }
            let rep_mhz = (bdef.calling[0].dial_hz as f64) / 1e6;
            if !(1.7..=54.5).contains(&rep_mhz) {
                continue;
            }
            let key = bdef.band.trim().to_ascii_lowercase();
            seen.insert(key.clone());
            let entry = existing
                .get(&key)
                .cloned()
                .unwrap_or_else(|| OhfdHopBandConfig::default_for_band(&key));
            out.push(entry);
        }
        // Preserve previously saved bands that aren't in the temporary profile.
        for b in &self.bands {
            let key = b.band.trim().to_ascii_lowercase();
            if !key.is_empty() && seen.insert(key) {
                out.push(b.clone());
            }
        }
        if !out.is_empty() {
            self.bands = out;
        }
    }
}

/// Format a dwell duration compactly (`"3m"` for whole minutes, `"90s"` otherwise).
pub fn format_hop_dwell_label(dwell_sec: u32) -> String {
    if dwell_sec >= 60 && dwell_sec.is_multiple_of(60) {
        format!("{}m", dwell_sec / 60)
    } else {
        format!("{dwell_sec}s")
    }
}

/// One resolved regional band preset ready for CAT hopping.
#[derive(Debug, Clone, PartialEq)]
pub struct OhfdHopCandidate {
    pub band: String,
    pub label: String,
    pub dial_hz: f64,
    pub mode: CallingMode,
    pub tx_enabled: bool,
    pub sunrise: bool,
    pub day: bool,
    pub sunset: bool,
    pub night: bool,
}

impl OhfdHopCandidate {
    pub const fn enabled_for_period(&self, period: SolarPeriod) -> bool {
        match period {
            SolarPeriod::Sunrise => self.sunrise,
            SolarPeriod::Day => self.day,
            SolarPeriod::Sunset => self.sunset,
            SolarPeriod::Night => self.night,
        }
    }
}

/// Resolve all RX-enabled OHFD hopping candidates from the active regional [`BandplanProfile`].
///
/// Prefers each band's `Narrow+OHFD` calling preset (`CallingMode::Narrow`), falling back to the
/// first preset on that band only if the regional profile defines no dedicated narrow preset.
pub fn resolve_hop_candidates(
    profile: &BandplanProfile,
    cfg: &OhfdHopConfig,
) -> Vec<OhfdHopCandidate> {
    let mut cfg_map: HashMap<String, &OhfdHopBandConfig> = HashMap::new();
    for b in &cfg.bands {
        cfg_map.insert(b.band.trim().to_ascii_lowercase(), b);
    }

    let mut out = Vec::new();
    for bdef in &profile.bands {
        if bdef.calling.is_empty() {
            continue;
        }
        let rep_mhz = (bdef.calling[0].dial_hz as f64) / 1e6;
        if !(1.7..=54.5).contains(&rep_mhz) {
            continue;
        }
        let key = bdef.band.trim().to_ascii_lowercase();
        let Some(bcfg) = cfg_map.get(&key) else {
            continue;
        };
        if !bcfg.rx_enabled {
            continue;
        }
        let preset = bdef
            .calling
            .iter()
            .find(|c| c.mode == CallingMode::Narrow)
            .unwrap_or(&bdef.calling[0]);
        out.push(OhfdHopCandidate {
            band: key,
            label: preset.label.clone(),
            dial_hz: preset.dial_hz as f64,
            mode: preset.mode,
            tx_enabled: cfg.tx_enabled && bcfg.tx_enabled,
            sunrise: bcfg.sunrise,
            day: bcfg.day,
            sunset: bcfg.sunset,
            night: bcfg.night,
        });
    }
    out
}

/// Compute `(utc_slot_index, seconds_until_next_utc_boundary)` for a UTC-aligned dwell window.
pub fn coordinated_utc_slot(utc: DateTime<Utc>, dwell_sec: u32) -> (u64, u32) {
    let (slot, rem_ms) = coordinated_utc_slot_ms(utc, dwell_sec);
    let rem_sec = rem_ms.div_ceil(1000).max(1) as u32;
    (slot, rem_sec)
}

/// Millisecond-precise `(utc_slot_index, ms_until_next_utc_boundary)` so timer wakes never
/// fire milliseconds early and double-hit the same UTC slot.
pub fn coordinated_utc_slot_ms(utc: DateTime<Utc>, dwell_sec: u32) -> (u64, u64) {
    let d_ms = (dwell_sec.clamp(OHFD_HOP_MIN_DWELL_SEC, OHFD_HOP_MAX_DWELL_SEC) as u64) * 1000;
    let epoch_ms = utc.timestamp_millis().max(0) as u64;
    let slot = epoch_ms / d_ms;
    let rem_ms = d_ms - (epoch_ms % d_ms);
    (slot, rem_ms.max(250))
}

/// Compute aggregate `prop-gbdt-v1` opening probabilities across each candidate band by averaging
/// across four cardinal regional/DX probes (600 km N/E/S/W + 2,500 km DX) fused with live local
/// spots — giving a balanced "where is HF open right now?" ranking for `MlSmart` hopping.
pub fn score_bands_for_ml_hop(
    profile: &BandplanProfile,
    my_grid: &str,
    utc: DateTime<Utc>,
    solar: &SolarIndices,
    tx_pwr_dbm: f64,
    live_spots: &[SpotObservation],
) -> Vec<(String, f32)> {
    let Some(my_ll) = maidenhead_to_latlon(my_grid) else {
        return Vec::new();
    };
    // 6 balanced bearings/distances: 2 regional (~700 km) + 4 continental/DX (~2400 km).
    const PROBES: [(f64, f64); 6] = [
        (45.0, 700.0),
        (225.0, 700.0),
        (60.0, 2400.0),
        (135.0, 2400.0),
        (240.0, 2400.0),
        (315.0, 2400.0),
    ];

    let mut sums: HashMap<String, (f32, u32)> = HashMap::new();
    for &(bearing_deg, dist_km) in &PROBES {
        let dst_ll = destination_latlon(my_ll, bearing_deg, dist_km);
        let target = ResolvedTarget {
            label: format!("{dist_km:.0}km@{bearing_deg:.0}°"),
            callsign: None,
            grid: None,
            latlon: dst_ll,
            distance_km: dist_km,
            bearing_deg,
        };
        let rep = advise_bands(
            profile,
            my_grid,
            target,
            utc,
            solar,
            tx_pwr_dbm,
            true,
            live_spots,
        );
        for b in rep.bands {
            let key = b.band.to_ascii_lowercase();
            let entry = sums.entry(key).or_insert((0.0, 0));
            // Combine opening probability with a mild nudge for best-path peaks so a band that is
            // wide open on one major azimuth (e.g. 15m EU or JA opening) ranks high.
            entry.0 += b.open_prob.clamp(0.0, 1.0);
            entry.1 += 1;
        }
    }

    let mut out: Vec<(String, f32)> = sums
        .into_iter()
        .map(|(band, (s, n))| (band, (s / (n.max(1) as f32)).clamp(0.0, 1.0)))
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Outcome of picking the next band for a hop slot.
#[derive(Debug, Clone, PartialEq)]
pub struct HopSelection {
    pub candidate: OhfdHopCandidate,
    pub dwell_sec: u32,
    pub dwell_ms: u64,
    pub utc_slot: Option<u64>,
    pub reason: String,
    pub is_explore: bool,
    pub solar_period: Option<SolarPeriod>,
}

/// Pure, deterministic next-band selector for all 3 OHFD hopping modes.
#[allow(clippy::too_many_arguments)]
pub fn pick_next_hop_band(
    mode: OhfdHopMode,
    candidates: &[OhfdHopCandidate],
    dwell_sec: u32,
    utc: DateTime<Utc>,
    my_grid: &str,
    hop_index: u32,
    current_band: Option<&str>,
    last_visit_hop: &HashMap<String, u32>,
    ml_scores: &[(String, f32)],
    rng: &mut u64,
) -> Option<HopSelection> {
    if candidates.is_empty() {
        return None;
    }
    let dwell = dwell_sec.clamp(OHFD_HOP_MIN_DWELL_SEC, OHFD_HOP_MAX_DWELL_SEC);
    let solar_period = classify_solar_period(my_grid, utc);

    match mode {
        OhfdHopMode::RoundRobin => {
            let idx = (hop_index as usize) % candidates.len();
            let c = candidates[idx].clone();
            Some(HopSelection {
                reason: format!("Round-Robin {}/{}", idx + 1, candidates.len()),
                candidate: c,
                dwell_sec: dwell,
                dwell_ms: (dwell as u64) * 1000,
                utc_slot: None,
                is_explore: false,
                solar_period,
            })
        }
        OhfdHopMode::CoordinatedUtc => {
            let (slot_idx, rem_ms) = coordinated_utc_slot_ms(utc, dwell);
            let rem_sec = rem_ms.div_ceil(1000).max(1) as u32;
            let active: Vec<&OhfdHopCandidate> = match solar_period {
                Some(p) => {
                    let filtered: Vec<&OhfdHopCandidate> = candidates
                        .iter()
                        .filter(|c| c.enabled_for_period(p))
                        .collect();
                    if filtered.is_empty() {
                        candidates.iter().collect()
                    } else {
                        filtered
                    }
                }
                None => candidates.iter().collect(),
            };
            let n_ring = OHFD_HOP_CANONICAL_UTC_BANDS.len() as u64;
            let canonical_band = OHFD_HOP_CANONICAL_UTC_BANDS[(slot_idx % n_ring) as usize];
            let (chosen, synced) = if let Some(exact) = active
                .iter()
                .find(|c| c.band.eq_ignore_ascii_case(canonical_band))
            {
                ((*exact).clone(), true)
            } else {
                let mut fb_idx = (slot_idx as usize) % active.len();
                if active.len() > 1
                    && current_band
                        .is_some_and(|cur| active[fb_idx].band.eq_ignore_ascii_case(cur))
                {
                    fb_idx = (fb_idx + 1) % active.len();
                }
                (active[fb_idx].clone(), false)
            };
            let p_str = solar_period.map(|p| p.label()).unwrap_or("All");
            let slot_num = (slot_idx % n_ring) + 1;
            let reason = if synced {
                format!("UTC slot {slot_num}/{n_ring} ({p_str})")
            } else {
                format!("UTC slot {slot_num}/{n_ring} -> {} ({p_str})", chosen.band)
            };
            Some(HopSelection {
                candidate: chosen,
                dwell_sec: rem_sec,
                // Add +150 ms guard past the UTC boundary so wakes land cleanly in the next slot.
                dwell_ms: rem_ms.saturating_add(150),
                utc_slot: Some(slot_idx),
                reason,
                is_explore: false,
                solar_period,
            })
        }
        OhfdHopMode::MlSmart => {
            let score_map: HashMap<&str, f32> = ml_scores
                .iter()
                .map(|(b, s)| (b.as_str(), s.clamp(0.0, 1.0)))
                .collect();
            let no_grid = score_map.is_empty();

            if candidates.len() == 1 {
                let c = candidates[0].clone();
                let reason = if no_grid {
                    "ML (no grid)".to_owned()
                } else {
                    let p = score_map.get(c.band.as_str()).copied().unwrap_or(0.5);
                    format!("ML {:.0}% open", p * 100.0)
                };
                return Some(HopSelection {
                    candidate: c,
                    dwell_sec: dwell,
                    dwell_ms: (dwell as u64) * 1000,
                    utc_slot: None,
                    reason,
                    is_explore: false,
                    solar_period,
                });
            }

            if no_grid {
                let idx = (hop_index as usize) % candidates.len();
                return Some(HopSelection {
                    candidate: candidates[idx].clone(),
                    dwell_sec: dwell,
                    dwell_ms: (dwell as u64) * 1000,
                    utc_slot: None,
                    reason: format!("ML (no grid — RR {}/{})", idx + 1, candidates.len()),
                    is_explore: false,
                    solar_period,
                });
            }

            // 80/20 Exploit/Explore: every 5th hop probes the least-recently visited band
            // (excluding current band) so unexpected openings (Es / grey-line) are caught.
            let is_explore = hop_index > 0 && (hop_index % 5 == 4);
            if is_explore {
                let chosen = candidates
                    .iter()
                    .filter(|c| current_band.is_none_or(|cur| !c.band.eq_ignore_ascii_case(cur)))
                    .min_by(|a, b| {
                        let va = last_visit_hop.get(&a.band).copied().unwrap_or(0);
                        let vb = last_visit_hop.get(&b.band).copied().unwrap_or(0);
                        let sa = score_map.get(a.band.as_str()).copied().unwrap_or(0.5);
                        let sb = score_map.get(b.band.as_str()).copied().unwrap_or(0.5);
                        va.cmp(&vb).then_with(|| sa.total_cmp(&sb))
                    })
                    .cloned()
                    .unwrap_or_else(|| candidates[0].clone());
                let p = score_map.get(chosen.band.as_str()).copied().unwrap_or(0.5);
                return Some(HopSelection {
                    candidate: chosen,
                    dwell_sec: dwell,
                    dwell_ms: (dwell as u64) * 1000,
                    utc_slot: None,
                    reason: format!("ML explore ({:.0}% pred)", p * 100.0),
                    is_explore: true,
                    solar_period,
                });
            }

            // Exploit: weight bands by predicted opening probability (squared to concentrate
            // ~80% of visits on the top 2–3 open bands) with a recency penalty against repeating
            // the current band back-to-back.
            let mut weights: Vec<(usize, f64, f32)> = Vec::with_capacity(candidates.len());
            let mut total_w = 0.0_f64;
            for (i, c) in candidates.iter().enumerate() {
                let p = score_map.get(c.band.as_str()).copied().unwrap_or(0.5);
                let base_w = ((p.max(0.08)) as f64).powi(2);
                let same_cur = current_band.is_some_and(|cur| c.band.eq_ignore_ascii_case(cur));
                let recency_mul = if same_cur {
                    0.12
                } else if let Some(&prev_h) = last_visit_hop.get(&c.band) {
                    if hop_index.saturating_sub(prev_h) <= 1 {
                        0.65
                    } else {
                        1.0
                    }
                } else {
                    1.15
                };
                let w = (base_w * recency_mul).max(1e-4);
                weights.push((i, w, p));
                total_w += w;
            }
            let draw = (next_jitter_sec(rng, 9_999) as f64) / 10_000.0;
            let mut thresh = draw * total_w;
            let mut pick_idx = weights[0].0;
            let mut pick_prob = weights[0].2;
            for (i, w, p) in weights {
                if thresh <= w {
                    pick_idx = i;
                    pick_prob = p;
                    break;
                }
                thresh -= w;
            }
            Some(HopSelection {
                candidate: candidates[pick_idx].clone(),
                dwell_sec: dwell,
                dwell_ms: (dwell as u64) * 1000,
                utc_slot: None,
                reason: format!("ML {:.0}% open", pick_prob * 100.0),
                is_explore: false,
                solar_period,
            })
        }
    }
}

/// Plan the TX delay (seconds from dwell start) for a single OHFD transmission inside one dwell.
///
/// Always listens first (`settle_sec + OHFD_HOP_LISTEN_IN_MIN_SEC`) plus a random stagger so
/// rig AGC / `ChannelBusyDetector` settle on the new band and Coordinated-UTC hoppers avoid
/// simultaneous collisions. Returns `Err(reason)` if the tier's burst cannot fit cleanly inside
/// the dwell with `OHFD_HOP_POST_TX_GUARD_SEC` remaining before the next hop.
pub fn plan_dwell_tx_delay_sec(
    dwell_sec: u32,
    settle_sec: u32,
    tier: &str,
    rng: &mut u64,
) -> Result<u32, String> {
    let burst_sec = ohfd_tier_duration_sec(tier).ceil() as u32;
    let earliest = settle_sec.saturating_add(OHFD_HOP_LISTEN_IN_MIN_SEC);
    let min_needed = earliest
        .saturating_add(burst_sec)
        .saturating_add(OHFD_HOP_POST_TX_GUARD_SEC);
    if dwell_sec < min_needed {
        return Err(format!(
            "{tier} ({burst_sec}s) needs >= {min_needed}s dwell (have {dwell_sec}s) — RX only this slot"
        ));
    }
    let slack = dwell_sec - min_needed;
    let stagger_cap = slack.min(30).min((dwell_sec / 3).max(1));
    let stagger = next_jitter_sec(rng, stagger_cap);
    Ok(earliest + stagger)
}

/// Current phase of the OHFD Band Hopping state machine.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum OhfdHopPhase {
    #[default]
    Idle,
    /// Just issued CAT QSY to a new band; waiting `settle_sec` before RX/TX activity.
    Settling,
    /// Listening on the current band (may have an optional single TX scheduled in this dwell).
    Listening,
    /// One scheduled OHFD TX is active on the current band.
    Transmitting,
}

/// Live Band Hopping status exposed on `AppState` for GUI & TUI rendering.
#[derive(Debug, Clone)]
pub struct OhfdHopStatus {
    pub active: bool,
    pub config: OhfdHopConfig,
    pub phase: OhfdHopPhase,
    pub current_band: Option<String>,
    pub current_dial_hz: Option<f64>,
    pub current_mode: Option<CallingMode>,
    pub current_reason: String,
    pub solar_period: Option<SolarPeriod>,
    pub hop_count: u32,
    pub tx_count: u32,
    pub rx_decodes_this_dwell: u32,
    pub extended_this_dwell: bool,
    pub qsy_issued_at: Option<Instant>,
    pub next_hop_at: Option<Instant>,
    pub tx_scheduled_at: Option<Instant>,
    pub tx_done_this_dwell: bool,
    pub tx_skipped_reason: Option<String>,
    pub last_stop_reason: Option<String>,
    /// Most recent `MlSmart` band opening probabilities (`(band, open_prob)`).
    pub band_scores: Vec<(String, f32)>,
}

impl Default for OhfdHopStatus {
    fn default() -> Self {
        Self {
            active: false,
            config: OhfdHopConfig::default(),
            phase: OhfdHopPhase::Idle,
            current_band: None,
            current_dial_hz: None,
            current_mode: None,
            current_reason: String::new(),
            solar_period: None,
            hop_count: 0,
            tx_count: 0,
            rx_decodes_this_dwell: 0,
            extended_this_dwell: false,
            qsy_issued_at: None,
            next_hop_at: None,
            tx_scheduled_at: None,
            tx_done_this_dwell: false,
            tx_skipped_reason: None,
            last_stop_reason: None,
            band_scores: Vec::new(),
        }
    }
}

impl OhfdHopStatus {
    pub fn stop(&mut self, reason: impl Into<String>) {
        self.active = false;
        self.phase = OhfdHopPhase::Idle;
        self.next_hop_at = None;
        self.tx_scheduled_at = None;
        self.last_stop_reason = Some(reason.into());
    }

    pub fn next_hop_in_sec(&self, now: Instant) -> Option<u64> {
        self.next_hop_at
            .map(|t| t.saturating_duration_since(now).as_secs())
    }

    /// True if `dial_hz` differs by `>= OHFD_HOP_MANUAL_QSY_TOL_HZ` from our current hopped target
    /// outside the `Settling` phase and post-QSY grace window.
    pub fn is_manual_qsy(&self, dial_hz: f64, now: Instant) -> bool {
        if !self.active || self.phase == OhfdHopPhase::Settling || !dial_hz.is_finite() {
            return false;
        }
        let Some(expected) = self.current_dial_hz else {
            return false;
        };
        let grace_sec = OHFD_HOP_QSY_GRACE_SEC.max(f64::from(self.config.settle_sec) + 1.0);
        if let Some(issued) = self.qsy_issued_at {
            if now.saturating_duration_since(issued) < Duration::from_secs_f64(grace_sec) {
                return false;
            }
        }
        (dial_hz - expected).abs() >= OHFD_HOP_MANUAL_QSY_TOL_HZ
    }

    /// Compact single-line status string shared by GUI & TUI banners.
    pub fn summary_line(&self, now: Instant) -> String {
        if !self.active {
            return self
                .last_stop_reason
                .clone()
                .unwrap_or_else(|| "Hop idle".to_owned());
        }
        let band_s = self.current_band.as_deref().unwrap_or("—");
        let freq_s = self
            .current_dial_hz
            .map(|f| format!("{:.3}", f / 1e6))
            .unwrap_or_else(|| "—".to_owned());
        let rem_s = self
            .next_hop_in_sec(now)
            .map(|r| format!("{:02}:{:02}", r / 60, r % 60))
            .unwrap_or_else(|| "--:--".to_owned());
        let phase_s = match self.phase {
            OhfdHopPhase::Idle => "Idle".to_owned(),
            OhfdHopPhase::Settling => "Settle".to_owned(),
            OhfdHopPhase::Transmitting => format!("TX {}", self.config.tx_tier),
            OhfdHopPhase::Listening => {
                if let Some(tx_at) = self.tx_scheduled_at {
                    if !self.tx_done_this_dwell && tx_at > now {
                        let s = tx_at.saturating_duration_since(now).as_secs();
                        format!("RX (TX in {s}s)")
                    } else {
                        "RX".to_owned()
                    }
                } else {
                    "RX".to_owned()
                }
            }
        };
        let sticky_s = if self.extended_this_dwell {
            " · Sticky"
        } else {
            ""
        };
        let skip_s = self
            .tx_skipped_reason
            .as_deref()
            .map(|r| format!(" · TX skipped: {r}"))
            .unwrap_or_default();
        format!(
            "[{}] {band_s} {freq_s} MHz · {phase_s} · Next {rem_s} · {} (hops {}, TX {}, RX {}){sticky_s}{skip_s}",
            self.config.mode.short_label(),
            self.current_reason,
            self.hop_count,
            self.tx_count,
            self.rx_decodes_this_dwell,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use ohf_proto::default_profile;

    #[test]
    fn solar_period_classifies_day_night_sunrise_and_sunset() {
        // Amity, OR (~45.1N, 123.2W = CN85) in June:
        // 19:00Z (~noon PDT) -> Day; 07:00Z (~midnight PDT) -> Night.
        let day = Utc.with_ymd_and_hms(2026, 6, 21, 19, 0, 0).unwrap();
        let night = Utc.with_ymd_and_hms(2026, 6, 21, 7, 0, 0).unwrap();
        assert_eq!(classify_solar_period("CN85", day), Some(SolarPeriod::Day));
        assert_eq!(
            classify_solar_period("CN85", night),
            Some(SolarPeriod::Night)
        );
        // Walk a full 24h day in 15-min steps and confirm Sunrise & Sunset both occur.
        let mut saw_sr = false;
        let mut saw_ss = false;
        for step in 0..96 {
            let t = Utc.with_ymd_and_hms(2026, 3, 21, 0, 0, 0).unwrap()
                + chrono::Duration::minutes(step * 15);
            match classify_solar_period("CN85", t) {
                Some(SolarPeriod::Sunrise) => saw_sr = true,
                Some(SolarPeriod::Sunset) => saw_ss = true,
                _ => {}
            }
        }
        assert!(saw_sr && saw_ss, "equinox must hit both Sunrise and Sunset");
        assert_eq!(classify_solar_period("BAD", day), None);
    }

    #[test]
    fn coordinated_utc_aligns_two_stations_on_shared_bands() {
        let profile = default_profile();
        let mut cfg_a = OhfdHopConfig::default();
        cfg_a.sync_with_profile(&profile);
        let cands_a = resolve_hop_candidates(&profile, &cfg_a);
        assert!(cands_a.len() >= 4);
        assert!(
            cands_a.iter().all(|c| c.mode == CallingMode::Narrow),
            "OHFD hopping must prefer Narrow+OHFD calling presets"
        );

        // Station B only enables 40m and 20m; on canonical 40m and 20m UTC slots BOTH stations
        // MUST land on the exact same band and frequency!
        let mut cfg_b = cfg_a.clone();
        for b in &mut cfg_b.bands {
            b.rx_enabled = matches!(b.band.as_str(), "40m" | "20m");
        }
        let cands_b = resolve_hop_candidates(&profile, &cfg_b);
        // Helper: find a UTC timestamp near `base` whose 180s canonical 11-band slot equals `band_idx` (+5 s into slot).
        let slot_time = |base: DateTime<Utc>, target_mod: u64| -> DateTime<Utc> {
            let n = OHFD_HOP_CANONICAL_UTC_BANDS.len() as u64;
            let base_slot = (base.timestamp().max(0) as u64) / 180;
            let delta = (target_mod + n - (base_slot % n)) % n;
            let ts = ((base_slot + delta) * 180 + 5) as i64;
            Utc.timestamp_opt(ts, 0).unwrap()
        };

        let base_day = Utc.with_ymd_and_hms(2026, 6, 21, 19, 0, 0).unwrap();
        let t_40m = slot_time(base_day, 3); // index 3 = 40m
        let t_20m = slot_time(base_day, 5); // index 5 = 20m
        let t_6m = slot_time(base_day, 10); // index 10 = 6m
        let mut rng_a = 1u64;
        let mut rng_b = 999u64;
        let empty = HashMap::new();

        let sel_a40 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            t_40m,
            "CN85",
            0,
            None,
            &empty,
            &[],
            &mut rng_a,
        )
        .unwrap();
        let sel_b40 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_b,
            180,
            t_40m,
            "CN85",
            0,
            None,
            &empty,
            &[],
            &mut rng_b,
        )
        .unwrap();
        assert_eq!(sel_a40.candidate.band, "40m");
        assert_eq!(sel_b40.candidate.band, "40m");
        assert_eq!(sel_a40.candidate.dial_hz, sel_b40.candidate.dial_hz);
        assert_eq!(sel_a40.dwell_sec, 175, "must align next hop to UTC boundary");

        let sel_a20 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            t_20m,
            "CN85",
            1,
            Some("40m"),
            &empty,
            &[],
            &mut rng_a,
        )
        .unwrap();
        let sel_b20 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_b,
            180,
            t_20m,
            "CN85",
            1,
            Some("40m"),
            &empty,
            &[],
            &mut rng_b,
        )
        .unwrap();
        assert_eq!(sel_a20.candidate.band, "20m");
        assert_eq!(sel_b20.candidate.band, "20m");

        // 6m has its own first-class canonical UTC slot when enabled.
        let mut cfg_6m = cfg_a.clone();
        for b in &mut cfg_6m.bands {
            if b.band == "6m" {
                b.rx_enabled = true;
            }
        }
        let cands_6m = resolve_hop_candidates(&profile, &cfg_6m);
        let sel_6m = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_6m,
            180,
            t_6m,
            "CN85",
            2,
            Some("20m"),
            &empty,
            &[],
            &mut rng_a,
        )
        .unwrap();
        assert_eq!(sel_6m.candidate.band, "6m");

        // Two-grid check (CN85 Day vs JO62 Night at 2026-12-21 ~18:00Z):
        // - On canonical 40m slot (active in BOTH Day and Night masks), both stations align on 40m.
        // - On canonical 20m slot (Day-only by default), CN85 lands on 20m while JO62 follows its
        //   own Night solar mask (40m or 30m) instead of listening on a night-disabled band.
        let dec_base = Utc.with_ymd_and_hms(2026, 12, 21, 18, 0, 0).unwrap();
        let dec_40m = slot_time(dec_base, 3);
        let dec_20m = slot_time(dec_base, 5);
        assert_eq!(classify_solar_period("CN85", dec_40m), Some(SolarPeriod::Day));
        assert_eq!(classify_solar_period("JO62", dec_40m), Some(SolarPeriod::Night));

        let us_40 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            dec_40m,
            "CN85",
            0,
            None,
            &empty,
            &[],
            &mut rng_a,
        )
        .unwrap();
        let eu_40 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            dec_40m,
            "JO62",
            0,
            None,
            &empty,
            &[],
            &mut rng_b,
        )
        .unwrap();
        assert_eq!(us_40.candidate.band, "40m");
        assert_eq!(eu_40.candidate.band, "40m");

        let us_20 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            dec_20m,
            "CN85",
            1,
            Some("40m"),
            &empty,
            &[],
            &mut rng_a,
        )
        .unwrap();
        let eu_20 = pick_next_hop_band(
            OhfdHopMode::CoordinatedUtc,
            &cands_a,
            180,
            dec_20m,
            "JO62",
            1,
            Some("40m"),
            &empty,
            &[],
            &mut rng_b,
        )
        .unwrap();
        assert_eq!(us_20.candidate.band, "20m");
        assert!(
            matches!(eu_20.candidate.band.as_str(), "40m" | "30m"),
            "Night station must follow its local Night solar mask, got {}",
            eu_20.candidate.band
        );
    }

    #[test]
    fn ml_smart_hop_favors_open_bands_and_explores_every_fifth_hop() {
        let profile = default_profile();
        let mut cfg = OhfdHopConfig::default();
        cfg.sync_with_profile(&profile);
        let cands = resolve_hop_candidates(&profile, &cfg);
        let utc = Utc.with_ymd_and_hms(2026, 6, 21, 19, 0, 0).unwrap();
        let solar = SolarIndices::default();
        let scores = score_bands_for_ml_hop(&profile, "CN85", utc, &solar, 40.0, &[]);
        assert!(!scores.is_empty(), "ML scorer must rank authorized bands");

        // Synthetic extreme scores: 20m = 0.95, 17m = 0.85, others = 0.05.
        let syn_scores = vec![
            ("20m".to_owned(), 0.95),
            ("17m".to_owned(), 0.85),
            ("40m".to_owned(), 0.05),
            ("30m".to_owned(), 0.05),
            ("15m".to_owned(), 0.05),
            ("10m".to_owned(), 0.05),
        ];
        let mut rng = 0x5EED_C0DE_u64;
        let mut visits: HashMap<String, u32> = HashMap::new();
        let mut counts: HashMap<String, u32> = HashMap::new();
        let mut explore_hits = 0u32;
        let mut cur: Option<String> = None;

        for hop in 0..50u32 {
            let sel = pick_next_hop_band(
                OhfdHopMode::MlSmart,
                &cands,
                180,
                utc,
                "CN85",
                hop,
                cur.as_deref(),
                &visits,
                &syn_scores,
                &mut rng,
            )
            .unwrap();
            if sel.is_explore {
                explore_hits += 1;
            }
            visits.insert(sel.candidate.band.clone(), hop + 1);
            *counts.entry(sel.candidate.band.clone()).or_insert(0) += 1;
            cur = Some(sel.candidate.band);
        }
        assert_eq!(explore_hits, 10, "50 hops must trigger 10 explore probes (every 5th)");
        let top2 = counts.get("20m").copied().unwrap_or(0)
            + counts.get("17m").copied().unwrap_or(0);
        assert!(
            top2 >= 30,
            "ML Smart Hop must concentrate exploit visits on top open bands (got {top2}/50, counts={counts:?})"
        );
        // All enabled bands must get visited via explore hops.
        for c in &cands {
            assert!(
                counts.get(&c.band).copied().unwrap_or(0) >= 1,
                "explore hops must visit every enabled band ({} had 0)",
                c.band
            );
        }
    }

    #[test]
    fn tx_placement_listens_first_and_skips_bursts_too_long_for_dwell() {
        let mut rng = 0xABCD_1234_u64;
        // 3-min dwell (180 s), 3 s settle, OHFD30 (28 s): must wait >= 15 s and finish >= 15 s early.
        for _ in 0..32 {
            let d = plan_dwell_tx_delay_sec(180, 3, "OHFD30", &mut rng).unwrap();
            assert!(d >= 15, "must listen >= settle + 12 s (got {d})");
            assert!(d + 28 + 15 <= 180, "must leave >= 15 s post-TX guard (got {d})");
        }
        // 3-min dwell (180 s), 3 s settle, OHFD120 (110 s): 15 + 110 + 15 = 140 <= 180 -> fits!
        let d120 = plan_dwell_tx_delay_sec(180, 3, "OHFD120", &mut rng).unwrap();
        assert!((15..=55).contains(&d120));
        // 2-min dwell (120 s) with OHFD120 (110 s) cannot fit -> cleanly skipped.
        assert!(plan_dwell_tx_delay_sec(120, 3, "OHFD120", &mut rng).is_err());
    }

    #[test]
    fn manual_qsy_detector_honors_grace_window_and_tolerance() {
        let t0 = Instant::now();
        let st_settle = OhfdHopStatus {
            active: true,
            phase: OhfdHopPhase::Settling,
            current_dial_hz: Some(14_145_000.0),
            qsy_issued_at: Some(t0),
            ..Default::default()
        };
        assert!(
            !st_settle.is_manual_qsy(7_088_000.0, t0 + Duration::from_secs(20)),
            "Settling phase must never false-trigger manual QSY"
        );
        let mut st = OhfdHopStatus {
            active: true,
            phase: OhfdHopPhase::Listening,
            current_dial_hz: Some(14_145_000.0),
            qsy_issued_at: Some(t0),
            ..Default::default()
        };
        st.config.settle_sec = 10;
        // Grace extends to max(4s, settle_sec + 1s) = 11s.
        assert!(!st.is_manual_qsy(7_088_000.0, t0 + Duration::from_secs(9)));
        // After grace window: 50 Hz drift -> fine; 200 Hz move -> manual QSY!
        assert!(!st.is_manual_qsy(14_145_050.0, t0 + Duration::from_secs(12)));
        assert!(st.is_manual_qsy(14_145_200.0, t0 + Duration::from_secs(12)));
    }
}
