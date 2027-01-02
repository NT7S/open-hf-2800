//! Live ACDS Responder Nodes directory client (`https://ohf2800.org/api/v1/nodes`),
//! responder schedule validator, and live regional ACDS RF-passband compliance badge helper.

use std::collections::HashSet;
use std::process::Command;

use ohf_proto::{BandplanProfile, CallingMode, EmissionMode, EnforcementTier, UnattendedRule};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LIVE_NODES_URL: &str = "https://ohf2800.org";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveNodeEntry {
    pub callsign: String,
    #[serde(default)]
    pub grid: String,
    #[serde(default)]
    pub band: String,
    #[serde(default)]
    pub dial_hz: u64,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub age_sec: u64,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub schedule_note: String,
    #[serde(default)]
    pub station_note: String,
    #[serde(default)]
    pub software: String,
    #[serde(default)]
    pub qso_count_24h: u64,
}

impl LiveNodeEntry {
    pub fn is_narrow(&self) -> bool {
        self.mode.eq_ignore_ascii_case("narrow")
    }

    pub fn is_in_qso(&self) -> bool {
        self.state.eq_ignore_ascii_case("in_qso")
    }
}

#[derive(Debug, Clone, Default)]
pub struct LiveNodesSnapshot {
    pub nodes: Vec<LiveNodeEntry>,
    pub online: usize,
    pub idle: usize,
    pub in_qso: usize,
    pub fetched_utc: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NodesApiSummary {
    #[serde(default)]
    online: usize,
    #[serde(default)]
    idle: usize,
    #[serde(default)]
    in_qso: usize,
}

#[derive(Debug, Deserialize)]
struct NodesApiResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    generated_utc: Option<String>,
    #[serde(default)]
    summary: Option<NodesApiSummary>,
    #[serde(default)]
    nodes: Vec<LiveNodeEntry>,
}

pub fn parse_live_nodes_json(raw: &str) -> Result<LiveNodesSnapshot, String> {
    let parsed: NodesApiResponse =
        serde_json::from_str(raw).map_err(|e| format!("Invalid nodes JSON: {e}"))?;
    if !parsed.ok {
        return Err("Nodes directory returned ok=false".into());
    }
    let (online, idle, in_qso) = if let Some(s) = parsed.summary {
        (s.online, s.idle, s.in_qso)
    } else {
        let on = parsed.nodes.iter().filter(|n| n.online).count();
        let busy = parsed
            .nodes
            .iter()
            .filter(|n| n.online && n.is_in_qso())
            .count();
        (on, on.saturating_sub(busy), busy)
    };
    Ok(LiveNodesSnapshot {
        nodes: parsed.nodes,
        online,
        idle,
        in_qso,
        fetched_utc: parsed.generated_utc,
        error: None,
    })
}

/// Fetch live ACDS responder nodes from `<base_url>/api/v1/nodes` using OS `curl`
/// (same zero-extra-crate pattern as `updater.rs`).
pub fn fetch_live_nodes(base_url: &str) -> Result<LiveNodesSnapshot, String> {
    let base = base_url.trim().trim_end_matches('/');
    let url = if base.is_empty() {
        format!("{DEFAULT_LIVE_NODES_URL}/api/v1/nodes")
    } else if base.ends_with("/api/v1/nodes") {
        base.to_owned()
    } else {
        format!("{base}/api/v1/nodes")
    };
    if !crate::config::is_valid_ml_telemetry_url(&url) {
        return Err(
            "Nodes directory URL must be https://... (no userinfo) or exact http://localhost / http://127.0.0.1"
                .into(),
        );
    }

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    cmd.args([
        "-fsSL",
        "--max-time",
        "8",
        "--max-filesize",
        "262144",
        "--proto",
        "=http,https",
        "-H",
        "Accept: application/json",
        "--",
        &url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("Failed to launch curl for {url}: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Nodes directory request failed (exit {})", out.status)
        } else {
            format!("Nodes directory error: {stderr}")
        });
    }
    let body = String::from_utf8_lossy(&out.stdout);
    parse_live_nodes_json(&body)
}

/// Validate a Setup UTC band schedule string (`"03:00=80m ACDS,14:00=20m ACDS"`) against `profile`
/// and unattended ACDS rules so operators cannot save a schedule that QSYs into forbidden segments.
pub fn validate_responder_schedule(
    raw: &str,
    profile: &BandplanProfile,
    narrow_locked: bool,
) -> Result<(), String> {
    let trimmed_all = raw.trim();
    if trimmed_all.is_empty() {
        return Ok(());
    }
    let mut seen_mins = HashSet::new();
    for item in trimmed_all.split(',') {
        let entry = item.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((hhmm, target)) = entry.split_once('=') else {
            return Err(format!(
                "Invalid entry '{entry}' — expected HH:MM=<preset or MHz>"
            ));
        };
        let Some((hh_s, mm_s)) = hhmm.trim().split_once(':') else {
            return Err(format!("Invalid UTC time '{}' — expected HH:MM", hhmm.trim()));
        };
        let hh: u16 = hh_s
            .trim()
            .parse()
            .map_err(|_| format!("Invalid hour in '{hhmm}'"))?;
        let mm: u16 = mm_s
            .trim()
            .parse()
            .map_err(|_| format!("Invalid minute in '{hhmm}'"))?;
        if hh >= 24 || mm >= 60 {
            return Err(format!("UTC time out of range in '{hhmm}'"));
        }
        let mins = hh * 60 + mm;
        if !seen_mins.insert(mins) {
            return Err(format!("Duplicate UTC timestamp '{:02}:{:02}'", hh, mm));
        }
        let tgt = target.trim();
        if tgt.is_empty() {
            return Err(format!("Missing target after '=' in '{entry}'"));
        }
        if let Some((dial_hz, mode)) = profile.resolve_calling_preset(tgt) {
            let is_narrow = mode == CallingMode::Narrow;
            if !is_narrow && narrow_locked {
                return Err(format!(
                    "Target '{tgt}' is Wide, but Narrow Only lock is enabled"
                ));
            }
            let st = evaluate_acds_compliance(profile, Some(dial_hz), true, is_narrow, None);
            let ok = if is_narrow {
                st.level == AcdsComplianceLevel::OkNarrow
            } else {
                st.level == AcdsComplianceLevel::OkWide
            };
            if !ok {
                return Err(format!(
                    "Target '{tgt}' is not permitted for unattended ACDS in {}: {}",
                    profile.id, st.detail
                ));
            }
        } else if let Some(hz) = crate::adif::parse_qsy_input_hz(tgt) {
            let st = evaluate_acds_compliance(profile, Some(hz), true, narrow_locked, None);
            if st.level == AcdsComplianceLevel::Blocked {
                return Err(format!(
                    "Target '{tgt}' is not permitted for unattended ACDS in {}: {}",
                    profile.id, st.detail
                ));
            }
        } else {
            return Err(format!(
                "Target '{tgt}' is not a known preset in profile '{}' or a valid MHz frequency",
                profile.id
            ));
        }
    }
    Ok(())
}

/// Validate a remote Live ACDS Node's advertised `(dial_hz, narrow)` against the operator's active
/// bandplan profile before allowing 1-click QSY & Connect. Rejects out-of-band frequencies,
/// phone/CW-only segments, keep-out segments, off-channel 60m frequencies, and disallowed widths.
pub fn validate_live_node_dial(
    profile: &BandplanProfile,
    enforce_bandplan: bool,
    dial_hz: u64,
    narrow: bool,
) -> Result<(), String> {
    if dial_hz < 1_800_000 {
        return Err("Live node dial frequency is missing or below 1.8 MHz.".into());
    }
    let dial = dial_hz as f64;
    let bw_hz = if narrow {
        profile.rules.narrow_max_bw_hz as f64
    } else {
        profile.rules.wide_max_bw_hz as f64
    };
    let center = dial + f64::from(ohf_proto::USB_CARRIER_HZ);
    let lo = center - 0.5 * bw_hz;
    let hi = center + 0.5 * bw_hz;
    let mode_label = if narrow { "OHF500" } else { "OHF2800" };

    let mut matched_band = false;
    for band in &profile.bands {
        let b_lo = band.edges_hz[0] as f64;
        let b_hi = band.edges_hz[1] as f64;
        if lo >= b_lo - 1.0 && hi <= b_hi + 1.0 {
            matched_band = true;
        }
        let overlaps_band = (dial >= b_lo && dial <= b_hi) || (hi > b_lo && lo < b_hi);
        if !overlaps_band {
            continue;
        }

        if !band.channels.is_empty() {
            let in_channel = band
                .channels
                .iter()
                .any(|ch| lo >= (ch.lo_hz as f64 - 10.0) && hi <= (ch.hi_hz as f64 + 10.0));
            if !in_channel
                && (band.channel_enforcement == EnforcementTier::Legal || enforce_bandplan)
            {
                let note = if band.channel_note.is_empty() {
                    format!("outside authorized {} channels in {}", band.band, profile.name)
                } else {
                    band.channel_note.clone()
                };
                return Err(format!(
                    "{:.4} MHz ({mode_label}) blocked by {}: {note}",
                    dial / 1e6,
                    profile.id
                ));
            }
        }

        for seg in &band.segments {
            let s_lo = seg.lo_hz as f64;
            let s_hi = seg.hi_hz as f64;
            if !(hi > s_lo && lo < s_hi) {
                continue;
            }
            if !seg.modes.is_empty() && !seg.modes.contains(&EmissionMode::Data) {
                let note = if seg.note.is_empty() {
                    format!(
                        "data emission is not authorized in {} {:.3}-{:.3} MHz",
                        band.band,
                        s_lo / 1e6,
                        s_hi / 1e6
                    )
                } else {
                    seg.note.clone()
                };
                return Err(format!(
                    "{:.4} MHz ({mode_label}) blocked by {}: {note}",
                    dial / 1e6,
                    profile.id
                ));
            }
            if seg.max_bw_hz == 0 {
                let note = if seg.note.is_empty() {
                    format!(
                        "{} {:.3}-{:.3} MHz is a CW/beacon keep-out segment",
                        band.band,
                        s_lo / 1e6,
                        s_hi / 1e6
                    )
                } else {
                    seg.note.clone()
                };
                return Err(format!(
                    "{:.4} MHz ({mode_label}) blocked by {}: {note}",
                    dial / 1e6,
                    profile.id
                ));
            }
            if bw_hz > seg.max_bw_hz as f64 + 10.0
                && (seg.enforcement == EnforcementTier::Legal || enforce_bandplan)
            {
                let note = if seg.note.is_empty() {
                    format!(
                        "{} {:.3}-{:.3} MHz limits bandwidth to <={} Hz",
                        band.band,
                        s_lo / 1e6,
                        s_hi / 1e6,
                        seg.max_bw_hz
                    )
                } else {
                    seg.note.clone()
                };
                return Err(format!(
                    "{:.4} MHz ({mode_label}) blocked by {}: {note}",
                    dial / 1e6,
                    profile.id
                ));
            }
        }
    }

    if !matched_band {
        return Err(format!(
            "{:.4} MHz ({mode_label}) is outside authorized amateur bands in {}.",
            dial / 1e6,
            profile.name
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcdsComplianceLevel {
    OkWide,
    OkNarrow,
    WarnNarrowRequired,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcdsComplianceStatus {
    pub level: AcdsComplianceLevel,
    pub badge: String,
    pub detail: String,
}

/// Check whether `[lo, hi]` is completely covered by the union of contiguous segments matching `pred`
/// (matching `ohf-l2::regulatory::covered_by_segments` with 1.0 Hz tolerance).
fn covered_by_segments<F>(profile: &BandplanProfile, lo: f64, hi: f64, pred: F) -> bool
where
    F: Fn(&ohf_proto::SegmentDef) -> bool,
{
    let mut intervals: Vec<(f64, f64)> = Vec::new();
    for b in &profile.bands {
        if hi < b.edges_hz[0] as f64 || lo > b.edges_hz[1] as f64 {
            continue;
        }
        for seg in &b.segments {
            if !pred(seg) {
                continue;
            }
            let s_lo = seg.lo_hz as f64;
            let s_hi = seg.hi_hz as f64;
            if s_hi + 1.0 >= lo && s_lo - 1.0 <= hi {
                intervals.push((s_lo, s_hi));
            }
        }
    }
    if intervals.is_empty() {
        return false;
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
    let cov_lo = intervals[0].0;
    let mut cov_hi = intervals[0].1;
    if cov_lo > lo + 1.0 {
        return false;
    }
    for (s_lo, s_hi) in intervals.into_iter().skip(1) {
        if s_lo <= cov_hi + 1.0 {
            cov_hi = cov_hi.max(s_hi);
        } else {
            break;
        }
    }
    cov_lo <= lo + 1.0 && cov_hi + 1.0 >= hi
}

/// Evaluate whether the current `(profile, dial_hz, cat_live, narrow_only, carrier_hz)` configuration
/// sits inside an authorized unattended ACDS subband (aligned with `ohf-l2/src/regulatory.rs`).
pub fn evaluate_acds_compliance(
    profile: &BandplanProfile,
    dial_hz: Option<f64>,
    cat_live: bool,
    narrow_only: bool,
    carrier_hz: Option<f64>,
) -> AcdsComplianceStatus {
    if profile.rules.unattended_requires_cat && !cat_live {
        return AcdsComplianceStatus {
            level: AcdsComplianceLevel::Blocked,
            badge: "CAT REQUIRED".into(),
            detail: format!(
                "{} requires live CAT dial tracking for unattended ACDS TX.",
                profile.name
            ),
        };
    }
    let Some(dial) = dial_hz.filter(|f| f.is_finite() && *f > 0.0) else {
        return AcdsComplianceStatus {
            level: AcdsComplianceLevel::Blocked,
            badge: "DIAL UNKNOWN".into(),
            detail: "Tune radio or enable CAT to verify ACDS subband compliance.".into(),
        };
    };

    let wide_bw = profile.rules.wide_max_bw_hz as f64;
    let narrow_bw = profile.rules.narrow_max_bw_hz as f64;
    let eff_carrier = if narrow_only {
        carrier_hz.filter(|f| f.is_finite() && *f >= 300.0 && *f <= 3000.0).unwrap_or(1500.0)
    } else {
        1500.0
    };
    let wide_lo = dial + 1500.0 - wide_bw / 2.0;
    let wide_hi = dial + 1500.0 + wide_bw / 2.0;
    let narrow_lo = dial + eff_carrier - narrow_bw / 2.0;
    let narrow_hi = dial + eff_carrier + narrow_bw / 2.0;
    let (active_lo, active_hi) = if narrow_only {
        (narrow_lo, narrow_hi)
    } else {
        (wide_lo, wide_hi)
    };

    // Match band by dial or RF overlap, and check channelized bands / keepouts first.
    let mut band_name = "";
    let mut channel_blocked = false;
    let mut keepout_or_mode_blocked = false;
    for b in &profile.bands {
        let b_lo = b.edges_hz[0] as f64;
        let b_hi = b.edges_hz[1] as f64;
        if (dial >= b_lo && dial <= b_hi) || (active_hi >= b_lo && active_lo <= b_hi) {
            band_name = &b.band;
            if !b.channels.is_empty() {
                let on_ch = b.channels.iter().any(|ch| {
                    let c_lo = ch.lo_hz as f64;
                    let c_hi = ch.hi_hz as f64;
                    active_lo + 1.0 >= c_lo && active_hi <= c_hi + 1.0
                });
                if !on_ch {
                    channel_blocked = true;
                }
            }
            for seg in &b.segments {
                let s_lo = seg.lo_hz as f64;
                let s_hi = seg.hi_hz as f64;
                if active_hi > s_lo
                    && active_lo < s_hi
                    && (seg.max_bw_hz == 0 || !seg.modes.contains(&EmissionMode::Data))
                {
                    keepout_or_mode_blocked = true;
                }
            }
        }
    }

    if channel_blocked || keepout_or_mode_blocked {
        return AcdsComplianceStatus {
            level: AcdsComplianceLevel::Blocked,
            badge: "OUTSIDE ACDS".into(),
            detail: format!(
                "{:.4} MHz overlaps a keep-out, non-data, or off-channel segment in {}.",
                dial / 1e6,
                profile.id
            ),
        };
    }

    // Check VHF/UHF unattended threshold on RF lower edge AFTER keepout/mode/channel checks.
    if let Some(vhf) = profile.rules.unattended_vhf_above_hz {
        if active_lo >= vhf as f64 {
            return if narrow_only {
                AcdsComplianceStatus {
                    level: AcdsComplianceLevel::OkNarrow,
                    badge: "VHF/UHF ACDS OK".into(),
                    detail: format!(
                        "{:.4} MHz Narrow passband is above VHF/UHF ACDS threshold.",
                        dial / 1e6
                    ),
                }
            } else {
                AcdsComplianceStatus {
                    level: AcdsComplianceLevel::OkWide,
                    badge: "VHF/UHF ACDS OK".into(),
                    detail: format!(
                        "{:.4} MHz passband is above VHF/UHF ACDS threshold.",
                        dial / 1e6
                    ),
                }
            };
        }
    }

    let wide_ok = covered_by_segments(profile, wide_lo, wide_hi, |seg| {
        seg.unattended == UnattendedRule::Wide
            && seg.modes.contains(&EmissionMode::Data)
            && seg.max_bw_hz >= profile.rules.wide_max_bw_hz
    });
    let narrow_ok = covered_by_segments(profile, narrow_lo, narrow_hi, |seg| {
        matches!(
            seg.unattended,
            UnattendedRule::Wide | UnattendedRule::NarrowInterrogation
        ) && seg.modes.contains(&EmissionMode::Data)
            && seg.max_bw_hz >= profile.rules.narrow_max_bw_hz
    });

    if wide_ok && !narrow_only {
        AcdsComplianceStatus {
            level: AcdsComplianceLevel::OkWide,
            badge: format!("ACDS WIDE OK ({band_name})"),
            detail: format!(
                "{:.4} MHz passband ({:.4}-{:.4} MHz) fits {} Wide ACDS.",
                dial / 1e6,
                wide_lo / 1e6,
                wide_hi / 1e6,
                profile.id
            ),
        }
    } else if narrow_ok && narrow_only {
        AcdsComplianceStatus {
            level: AcdsComplianceLevel::OkNarrow,
            badge: format!("ACDS NARROW OK ({band_name})"),
            detail: format!(
                "{:.4} MHz Narrow passband ({:.4}-{:.4} MHz) fits {} ACDS/interrogation rules.",
                dial / 1e6,
                narrow_lo / 1e6,
                narrow_hi / 1e6,
                profile.id
            ),
        }
    } else if narrow_ok && !narrow_only {
        AcdsComplianceStatus {
            level: AcdsComplianceLevel::WarnNarrowRequired,
            badge: "NARROW ONLY HERE".into(),
            detail: format!(
                "{:.4} MHz is outside Wide ACDS in {} — switch to Narrow Only or QSY to an ACDS Wide preset (e.g. 20m ACDS 14.107 MHz).",
                dial / 1e6,
                profile.id
            ),
        }
    } else {
        AcdsComplianceStatus {
            level: AcdsComplianceLevel::Blocked,
            badge: "OUTSIDE ACDS".into(),
            detail: format!(
                "{:.4} MHz is outside unattended ACDS subbands in {} — pick an ACDS preset (20m ACDS / 80m ACDS / 30m N-ACDS).",
                dial / 1e6,
                profile.id
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_nodes_json_snapshot() {
        let raw = r#"{
            "ok": true,
            "generated_utc": "2027-01-02T02:00:00Z",
            "summary": { "online": 1, "idle": 1, "in_qso": 0, "total_24h": 1 },
            "nodes": [{
                "callsign": "NT7S-10",
                "grid": "CN85kb",
                "band": "20m",
                "dial_hz": 14107000,
                "mode": "wide",
                "state": "idle",
                "online": true,
                "age_sec": 42,
                "commands": ["HELP", "WX", "QSL", "TEST", "BOARD"],
                "schedule_note": "14:00Z 20m ACDS",
                "station_note": "IC-7300 20W"
            }]
        }"#;
        let snap = parse_live_nodes_json(raw).unwrap();
        assert_eq!(snap.online, 1);
        assert_eq!(snap.idle, 1);
        assert_eq!(snap.nodes.len(), 1);
        assert_eq!(snap.nodes[0].callsign, "NT7S-10");
        assert!(!snap.nodes[0].is_narrow());
    }

    #[test]
    fn acds_compliance_badge_validates_us_eu_and_contiguous_segment_boundaries() {
        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_107_000.0), false, false, None).level,
            AcdsComplianceLevel::Blocked
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_107_000.0), true, false, None).level,
            AcdsComplianceLevel::OkWide
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(10_142_000.0), true, true, None).level,
            AcdsComplianceLevel::OkNarrow
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_145_000.0), true, false, None).level,
            AcdsComplianceLevel::WarnNarrowRequired
        );
        // Contiguous multi-segment union across US 80m 3.585 MHz boundary (3.58475..3.58525 MHz)
        assert_eq!(
            evaluate_acds_compliance(&us, Some(3_583_500.0), true, true, Some(1500.0)).level,
            AcdsComplianceLevel::OkNarrow
        );
        // Above VHF threshold respects narrow_only flag
        assert_eq!(
            evaluate_acds_compliance(&us, Some(50_310_000.0), true, true, Some(1500.0)).level,
            AcdsComplianceLevel::OkNarrow
        );

        let eu = ohf_proto::builtin_profile("iaru-r1").unwrap();
        assert_eq!(
            evaluate_acds_compliance(&eu, Some(3_605_000.0), true, false, None).level,
            AcdsComplianceLevel::OkWide
        );
    }

    #[test]
    fn fetch_live_nodes_rejects_url_bypasses_and_schedule_validator_catches_errors() {
        assert!(fetch_live_nodes("http://127.0.0.1.evil.com").is_err());
        assert!(fetch_live_nodes("http://localhost@evil.com").is_err());
        assert!(fetch_live_nodes("https://evil.com@ohf2800.org").is_err());

        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        assert!(validate_responder_schedule("03:00=80m ACDS, 14:00=20m ACDS", &us, false).is_ok());
        assert!(validate_responder_schedule("03:00=80m ACDS, 03:00=20m ACDS", &us, false).is_err());
        assert!(validate_responder_schedule("03:00=40m ACDS", &us, false).is_err());
        assert!(validate_responder_schedule("bad format", &us, false).is_err());
        // Attended Wide presets, phone segments, and out-of-band frequencies must be rejected
        assert!(validate_responder_schedule("14:00=20m", &us, false).is_err());
        assert!(validate_responder_schedule("14:00=14.250", &us, false).is_err());
        assert!(validate_responder_schedule("14:00=11.000", &us, false).is_err());
        // Wide ACDS preset rejected when Narrow Only lock is enabled; Narrow ACDS still allowed
        assert!(validate_responder_schedule("14:00=20m ACDS", &us, true).is_err());
        assert!(validate_responder_schedule("14:00=30m N-ACDS", &us, true).is_ok());
    }

    #[test]
    fn validate_live_node_dial_blocks_phone_keepout_and_out_of_band() {
        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        let eu = ohf_proto::builtin_profile("iaru-r1").unwrap();
        let unr = ohf_proto::builtin_profile("unrestricted").unwrap();

        assert!(validate_live_node_dial(&us, false, 14_107_000, false).is_ok());
        assert!(validate_live_node_dial(&us, false, 10_142_000, true).is_ok());
        assert!(validate_live_node_dial(&us, false, 7_200_000, false).is_err());
        assert!(validate_live_node_dial(&us, false, 3_605_000, false).is_err());
        assert!(validate_live_node_dial(&us, false, 11_000_000, false).is_err());
        assert!(validate_live_node_dial(&us, false, 14_099_000, true).is_err());

        assert!(validate_live_node_dial(&eu, false, 3_605_000, false).is_ok());
        assert!(validate_live_node_dial(&eu, false, 11_000_000, false).is_err());

        assert!(validate_live_node_dial(&unr, false, 14_107_000, false).is_ok());
        assert!(validate_live_node_dial(&unr, false, 11_000_000, false).is_err());
    }
}
