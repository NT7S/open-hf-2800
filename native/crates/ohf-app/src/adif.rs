//! ADIF 3.1.4 QSO log entry formatting and file append/load helpers.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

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
}

fn adif_field(name: &str, val: &str) -> String {
    let v = val.trim();
    if v.is_empty() {
        String::new()
    } else {
        format!("<{name}:{}>{v} ", v.len())
    }
}

pub fn freq_to_band(freq_hz: f64) -> &'static str {
    let mhz = freq_hz / 1e6;
    match mhz {
        f if (1.8..=2.0).contains(&f) => "160m",
        f if (3.5..=4.0).contains(&f) => "80m",
        f if (5.3..=5.41).contains(&f) => "60m",
        f if (7.0..=7.3).contains(&f) => "40m",
        f if (10.1..=10.15).contains(&f) => "30m",
        f if (14.0..=14.35).contains(&f) => "20m",
        f if (18.068..=18.168).contains(&f) => "17m",
        f if (21.0..=21.45).contains(&f) => "15m",
        f if (24.89..=24.99).contains(&f) => "12m",
        f if (28.0..=29.7).contains(&f) => "10m",
        f if (50.0..=54.0).contains(&f) => "6m",
        _ => "",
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
        s.push_str(&adif_field("GRIDSQUARE", &self.gridsquare));
        s.push_str(&adif_field("COMMENT", &self.comment));
        s.push_str("<EOR>\n");
        s
    }
}

pub fn append_adif(path: &Path, entry: &QsoLogEntry) -> Result<(), std::io::Error> {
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
