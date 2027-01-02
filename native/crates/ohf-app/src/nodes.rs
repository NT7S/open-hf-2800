//! Live ACDS Responder Nodes directory client (`https://ohf2800.org/api/v1/nodes`)
//! and live regional ACDS RF-passband compliance badge helper.

use std::process::Command;

use ohf_proto::{BandplanProfile, UnattendedRule};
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
    if !url.starts_with("https://")
        && !url.starts_with("http://127.0.0.1")
        && !url.starts_with("http://localhost")
    {
        return Err("Nodes directory URL must use https:// (or localhost for testing)".into());
    }

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    cmd.args([
        "-fsSL",
        "--max-time",
        "8",
        "-H",
        "Accept: application/json",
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

/// Evaluate whether the current `(profile, dial_hz, cat_live, narrow_only)` configuration
/// sits inside an authorized unattended ACDS subband.
pub fn evaluate_acds_compliance(
    profile: &BandplanProfile,
    dial_hz: Option<f64>,
    cat_live: bool,
    narrow_only: bool,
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

    if let Some(vhf) = profile.rules.unattended_vhf_above_hz {
        if dial >= vhf as f64 {
            return AcdsComplianceStatus {
                level: AcdsComplianceLevel::OkWide,
                badge: "VHF/UHF ACDS OK".into(),
                detail: format!("{:.4} MHz is above VHF/UHF ACDS threshold.", dial / 1e6),
            };
        }
    }

    let wide_bw = profile.rules.wide_max_bw_hz as f64;
    let narrow_bw = profile.rules.narrow_max_bw_hz as f64;
    let wide_lo = dial + 1500.0 - wide_bw / 2.0;
    let wide_hi = dial + 1500.0 + wide_bw / 2.0;
    let narrow_lo = dial + 1500.0 - narrow_bw / 2.0;
    let narrow_hi = dial + 1500.0 + narrow_bw / 2.0;

    let mut band_name = "";
    let mut wide_ok = false;
    let mut narrow_ok = false;
    for b in &profile.bands {
        if dial >= b.edges_hz[0] as f64 && dial <= b.edges_hz[1] as f64 {
            band_name = &b.band;
            for seg in &b.segments {
                let s_lo = seg.lo_hz as f64;
                let s_hi = seg.hi_hz as f64;
                if seg.unattended == UnattendedRule::Wide
                    && wide_lo >= s_lo
                    && wide_hi <= s_hi
                    && seg.max_bw_hz >= profile.rules.wide_max_bw_hz
                {
                    wide_ok = true;
                }
                if matches!(
                    seg.unattended,
                    UnattendedRule::Wide | UnattendedRule::NarrowInterrogation
                ) && narrow_lo >= s_lo
                    && narrow_hi <= s_hi
                    && seg.max_bw_hz >= profile.rules.narrow_max_bw_hz
                {
                    narrow_ok = true;
                }
            }
        }
    }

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
    fn acds_compliance_badge_validates_us_and_eu_presets() {
        let us = ohf_proto::builtin_profile("us-fcc").unwrap();
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_107_000.0), false, false).level,
            AcdsComplianceLevel::Blocked
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_107_000.0), true, false).level,
            AcdsComplianceLevel::OkWide
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(10_142_000.0), true, true).level,
            AcdsComplianceLevel::OkNarrow
        );
        assert_eq!(
            evaluate_acds_compliance(&us, Some(14_145_000.0), true, false).level,
            AcdsComplianceLevel::WarnNarrowRequired
        );

        let eu = ohf_proto::builtin_profile("iaru-r1").unwrap();
        assert_eq!(
            evaluate_acds_compliance(&eu, Some(3_605_000.0), true, false).level,
            AcdsComplianceLevel::OkWide
        );
    }
}
