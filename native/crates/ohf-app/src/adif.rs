//! ADIF 3.1.4 QSO log entry formatting and file append/load helpers.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Process-wide lock serializing all ADIF append & atomic Undo rewrite operations.
static ADIF_IO_LOCK: Mutex<()> = Mutex::new(());
static ADIF_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Compute effective RF frequency in Hz (`dial + carrier`) only when `dial` or `manual` is a
/// valid RF frequency (`>= 100 kHz`), preventing bogus `0.001150 MHz` ADIF records when unset.
pub fn effective_rf_freq_hz(
    dial_hz: Option<f64>,
    manual_hz: f64,
    carrier_hz: f32,
) -> Option<f64> {
    let base = dial_hz
        .filter(|d| d.is_finite() && *d >= 100_000.0)
        .or_else(|| (manual_hz.is_finite() && manual_hz >= 100_000.0).then_some(manual_hz))?;
    let c = if carrier_hz.is_finite() && (0.0..=5_000.0).contains(&carrier_hz) {
        f64::from(carrier_hz)
    } else {
        0.0
    };
    Some(base + c)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QsoLogEntry {
    pub call: String,
    pub utc: DateTime<Utc>,
    pub freq_hz: Option<f64>,
    pub submode: String, // "OHF2800" or "OHF500"
    pub rst_sent: String,
    pub rst_rcvd: String,
    pub gridsquare: String,
    pub comment: String,
    #[serde(default)]
    pub my_call: String,
    #[serde(default)]
    pub my_grid: String,
    #[serde(default)]
    pub my_sig: String,
    #[serde(default)]
    pub my_sig_info: String,
    #[serde(default)]
    pub sig: String,
    #[serde(default)]
    pub sig_info: String,
}

impl Default for QsoLogEntry {
    fn default() -> Self {
        Self {
            call: String::new(),
            utc: Utc::now(),
            freq_hz: None,
            submode: "OHF500".to_owned(),
            rst_sent: String::new(),
            rst_rcvd: String::new(),
            gridsquare: String::new(),
            comment: String::new(),
            my_call: String::new(),
            my_grid: String::new(),
            my_sig: String::new(),
            my_sig_info: String::new(),
            sig: String::new(),
            sig_info: String::new(),
        }
    }
}

fn adif_field(name: &str, val: &str) -> String {
    let v = val.trim();
    if v.is_empty() {
        String::new()
    } else {
        format!("<{name}:{}>{v} ", v.chars().count())
    }
}

pub fn freq_to_band(freq_hz: f64) -> &'static str {
    // Shared with the ohf-l2 QSY engine so cross-band decisions agree everywhere.
    ohf_proto::amateur_band_for_freq_hz(freq_hz).unwrap_or("")
}

/// Primary calling-frequency quick presets shared by `ohf-gui` and `ohf-tui`.
pub const CALLING_BAND_PRESETS: [(&str, f64); 4] = [
    ("40m", 7_088_000.0),
    ("30m N", 10_145_000.0),
    ("20m", 14_145_000.0),
    ("10m", 28_110_000.0),
];

/// Compact mode-tagged preset label shared by the GUI band picker and TUI presets bar
/// (e.g. `"20m"` Wide -> `"20m W"`, `"20m Wide"` -> `"20m W"`, `"20m N"` -> `"20m N"`,
/// while keeping discrete channel labels like `"60m Ch2"` intact).
pub fn calling_preset_short_label(label: &str, mode: ohf_proto::CallingMode) -> String {
    let trimmed = label.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("acds") {
        return trimmed.to_owned();
    }
    if mode.is_narrow() {
        if lower.ends_with(" n") || lower.ends_with(" narrow") {
            let base = trimmed
                .strip_suffix(" Narrow")
                .or_else(|| trimmed.strip_suffix(" narrow"))
                .or_else(|| trimmed.strip_suffix(" N"))
                .or_else(|| trimmed.strip_suffix(" n"))
                .unwrap_or(trimmed);
            format!("{base} N")
        } else {
            format!("{trimmed} N")
        }
    } else if lower.contains("ch") {
        trimmed.to_owned()
    } else if lower.ends_with(" wide") || lower.ends_with(" w") {
        let base = trimmed
            .strip_suffix(" Wide")
            .or_else(|| trimmed.strip_suffix(" wide"))
            .or_else(|| trimmed.strip_suffix(" W"))
            .or_else(|| trimmed.strip_suffix(" w"))
            .unwrap_or(trimmed);
        format!("{base} W")
    } else {
        format!("{trimmed} W")
    }
}

/// Human-readable mode badge for a calling preset row (`Wide 2.8k` vs `Narrow+OHFD`).
pub fn calling_preset_mode_badge(mode: ohf_proto::CallingMode, wide_max_bw_hz: u32) -> String {
    if mode.is_narrow() {
        "Narrow+OHFD".to_owned()
    } else {
        format!("Wide {:.1}k", wide_max_bw_hz as f64 / 1000.0)
    }
}

/// Parse an operator QSY input string (MHz, kHz, Hz, or band preset from `profile`)
/// into `(dial_hz, optional_calling_mode)`.
pub fn parse_qsy_input_for_profile(
    raw: &str,
    profile: &ohf_proto::BandplanProfile,
) -> Option<(f64, Option<ohf_proto::CallingMode>)> {
    if let Some((hz, mode)) = profile.resolve_calling_preset(raw) {
        return Some((hz, Some(mode)));
    }
    parse_qsy_input_hz(raw).map(|hz| (hz, None))
}

/// Parse an operator QSY input string (MHz, kHz, Hz, or band preset) into Hz.
pub fn parse_qsy_input_hz(raw: &str) -> Option<f64> {
    let clean: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != ',')
        .collect();
    if clean.is_empty() {
        return None;
    }
    let band_hz = match clean.as_str() {
        "160m" => Some(1_845_000.0),
        "80m" => Some(3_581_000.0),
        "60m" | "60m3" | "60mch3" => Some(5_357_000.0),
        "60m1" | "60mch1" => Some(5_330_500.0),
        "60m2" | "60mch2" => Some(5_346_500.0),
        "60m4" | "60mch4" => Some(5_371_500.0),
        "60m5" | "60mch5" => Some(5_403_500.0),
        "40m" => Some(7_088_000.0),
        "30m" | "30mn" => Some(10_145_000.0),
        "20m" => Some(14_145_000.0),
        "17m" => Some(18_095_000.0),
        "15m" => Some(21_165_000.0),
        "12m" => Some(24_908_000.0),
        "10m" => Some(28_110_000.0),
        "6m" => Some(50_330_000.0),
        _ => None,
    };
    if band_hz.is_some() {
        return band_hz;
    }
    let (num_s, explicit_mult) = if let Some(s) = clean.strip_suffix("mhz") {
        (s, Some(1e6))
    } else if let Some(s) = clean.strip_suffix("khz") {
        (s, Some(1e3))
    } else if let Some(s) = clean.strip_suffix("hz") {
        (s, Some(1.0))
    } else {
        (clean.as_str(), None)
    };
    let val: f64 = num_s.parse().ok()?;
    if !val.is_finite() || val <= 0.0 {
        return None;
    }
    let hz = match explicit_mult {
        Some(m) => val * m,
        None if val < 1_500.0 => val * 1e6,
        None if val < 1_500_000.0 => val * 1e3,
        None => val,
    };
    if (100_000.0..=1_500_000_000.0).contains(&hz) {
        Some(hz)
    } else {
        None
    }
}

impl QsoLogEntry {
    pub fn format_adif_record(&self) -> String {
        let mut s = String::new();
        s.push_str(&adif_field("CALL", &self.call.to_ascii_uppercase()));
        s.push_str(&adif_field("QSO_DATE", &self.utc.format("%Y%m%d").to_string()));
        s.push_str(&adif_field("TIME_ON", &self.utc.format("%H%M%S").to_string()));
        if let Some(f) = self.freq_hz {
            if f > 0.0 {
                s.push_str(&adif_field("FREQ", &format!("{:.6}", f / 1e6)));
                let band = freq_to_band(f);
                if !band.is_empty() {
                    s.push_str(&adif_field("BAND", band));
                }
            }
        }
        s.push_str(&adif_field("MODE", "DATA"));
        s.push_str(&adif_field("SUBMODE", &self.submode));
        s.push_str(&adif_field("RST_SENT", &self.rst_sent));
        s.push_str(&adif_field("RST_RCVD", &self.rst_rcvd));
        if !self.my_call.trim().is_empty() {
            let mc = self.my_call.trim().to_ascii_uppercase();
            s.push_str(&adif_field("STATION_CALLSIGN", &mc));
            s.push_str(&adif_field("OPERATOR", &mc));
        }
        s.push_str(&adif_field("MY_GRIDSQUARE", &self.my_grid));
        s.push_str(&adif_field("GRIDSQUARE", &self.gridsquare));
        s.push_str(&adif_field("MY_SIG", &self.my_sig.to_ascii_uppercase()));
        s.push_str(&adif_field("MY_SIG_INFO", &self.my_sig_info.to_ascii_uppercase()));
        s.push_str(&adif_field("SIG", &self.sig.to_ascii_uppercase()));
        s.push_str(&adif_field("SIG_INFO", &self.sig_info.to_ascii_uppercase()));
        s.push_str(&adif_field("COMMENT", &self.comment));
        s.push_str("<EOR>\n");
        s
    }
}

pub fn append_adif(path: &Path, entry: &QsoLogEntry) -> Result<(), std::io::Error> {
    let _guard = ADIF_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let needs_header = !path.exists() || fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    if needs_header {
        writeln!(f, "open-hf-2800 ADIF 3.1.4 QSO Log")?;
        writeln!(f, "<ADIF_VER:5>3.1.4 <PROGRAMID:12>open-hf-2800 <EOH>\n")?;
    }
    f.write_all(entry.format_adif_record().as_bytes())?;
    Ok(())
}

/// Remove the last exact occurrence of `entry`'s formatted ADIF line from `path` (used by Undo).
/// Serialized with [`append_adif`] via `ADIF_IO_LOCK` and writes via a unique temp file + rename
/// (with a direct-write fallback if rename hits a transient Windows sharing lock).
pub fn remove_adif_record(path: &Path, entry: &QsoLogEntry) -> Result<bool, std::io::Error> {
    let _guard = ADIF_IO_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !path.exists() {
        return Ok(false);
    }
    let content = fs::read_to_string(path)?;
    let target = entry.format_adif_record();
    let Some(idx) = content.rfind(&target) else {
        return Ok(false);
    };
    let mut updated = String::with_capacity(content.len().saturating_sub(target.len()));
    updated.push_str(&content[..idx]);
    updated.push_str(&content[idx + target.len()..]);
    let seq = ADIF_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        "{}.{}.{}.tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("ohf_qso_log.adi"),
        std::process::id(),
        seq
    );
    let tmp = path.with_file_name(tmp_name);
    fs::write(&tmp, updated.as_bytes())?;
    if let Err(rename_err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        fs::write(path, updated.as_bytes()).map_err(|_| rename_err)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ohf_proto::CallingMode;

    #[test]
    fn calling_preset_labels_and_badges_distinguish_wide_and_narrow() {
        assert_eq!(calling_preset_short_label("20m", CallingMode::Wide), "20m W");
        assert_eq!(calling_preset_short_label("20m Wide", CallingMode::Wide), "20m W");
        assert_eq!(calling_preset_short_label("20m N", CallingMode::Narrow), "20m N");
        assert_eq!(calling_preset_short_label("20m Narrow", CallingMode::Narrow), "20m N");
        assert_eq!(calling_preset_short_label("30m", CallingMode::Narrow), "30m N");
        assert_eq!(calling_preset_short_label("60m Ch2", CallingMode::Wide), "60m Ch2");

        assert_eq!(calling_preset_mode_badge(CallingMode::Wide, 2800), "Wide 2.8k");
        assert_eq!(calling_preset_mode_badge(CallingMode::Wide, 2700), "Wide 2.7k");
        assert_eq!(calling_preset_mode_badge(CallingMode::Narrow, 2800), "Narrow+OHFD");

        assert_eq!(parse_qsy_input_hz("30m"), Some(10_145_000.0));
        assert_eq!(parse_qsy_input_hz("30m n"), Some(10_145_000.0));
    }

    #[test]
    fn adif_pota_sig_fields_and_atomic_remove_undo_preserve_earlier_records() {
        let path = std::env::temp_dir().join(format!(
            "ohf_adif_undo_{}.adi",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let e1 = QsoLogEntry {
            call: "K7KEEP".into(),
            utc: chrono::DateTime::parse_from_rfc3339("2026-12-29T16:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            freq_hz: Some(14_146_150.0),
            submode: "OHF500".into(),
            rst_sent: "+04".into(),
            rst_rcvd: "+02".into(),
            gridsquare: "CN85".into(),
            comment: "First QSO".into(),
            my_call: "NT7S".into(),
            my_grid: "CN85".into(),
            my_sig: "POTA".into(),
            my_sig_info: "US-1234".into(),
            sig: String::new(),
            sig_info: String::new(),
        };
        let e2 = QsoLogEntry {
            call: "W7UNDO".into(),
            utc: chrono::DateTime::parse_from_rfc3339("2026-12-29T16:01:00Z")
                .unwrap()
                .with_timezone(&Utc),
            freq_hz: Some(14_146_700.0),
            submode: "OHF500".into(),
            rst_sent: "+08".into(),
            rst_rcvd: "+06".into(),
            gridsquare: "DN06".into(),
            comment: "P2P".into(),
            my_call: "NT7S".into(),
            my_grid: "CN85".into(),
            my_sig: "POTA".into(),
            my_sig_info: "US-1234".into(),
            sig: "POTA".into(),
            sig_info: "US-5678".into(),
        };
        append_adif(&path, &e1).unwrap();
        append_adif(&path, &e2).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        assert!(before.contains("<STATION_CALLSIGN:4>NT7S"));
        assert!(before.contains("<MY_GRIDSQUARE:4>CN85"));
        assert!(before.contains("<MY_SIG:4>POTA"));
        assert!(before.contains("<MY_SIG_INFO:7>US-1234"));
        assert!(before.contains("<SIG:4>POTA"));
        assert!(before.contains("<SIG_INFO:7>US-5678"));

        assert!(remove_adif_record(&path, &e2).unwrap());
        let after = fs::read_to_string(&path).unwrap();
        assert!(after.contains("<CALL:6>K7KEEP"), "earlier record must remain intact");
        assert!(!after.contains("<CALL:6>W7UNDO"), "undone record must be removed");
        assert!(!remove_adif_record(&path, &e2).unwrap());
        let _ = fs::remove_file(&path);
    }
}
