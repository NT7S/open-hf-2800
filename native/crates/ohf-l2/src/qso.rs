//! Structured Rapid QSO (`StreamId::Qso = 10`), ADIF 3.1.4 logging, and APRS TNC2 (`StreamId::Aprs = 11`).
//!
//! Direct port of `modem/open_hf_l2/qso.py`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use chrono::{DateTime, Utc};
use ciborium::Value as CborValue;
use ohf_proto::GearId;
use thiserror::Error;

use crate::cbor::{
    cbor_as_i64, cbor_as_str, cbor_dumps, cbor_kv, cbor_loads, cbor_map_get, CodecError,
};

#[derive(Debug, Error)]
pub enum QsoError {
    #[error(transparent)]
    Codec(#[from] CodecError),
    #[error("StreamID.QSO payload must decode to a CBOR map")]
    NotAMap,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn stage_name_to_id(stage: &str) -> Option<u8> {
    match stage {
        "CQ" => Some(0),
        "CALL" => Some(1),
        "EXCH" => Some(2),
        "REXCH" => Some(3),
        "TU" => Some(4),
        "TUNEXT" => Some(5),
        "AGN" => Some(6),
        "QRL" => Some(7),
        _ => None,
    }
}

fn stage_id_to_name(id: i64) -> String {
    match id {
        0 => "CQ".to_owned(),
        1 => "CALL".to_owned(),
        2 => "EXCH".to_owned(),
        3 => "REXCH".to_owned(),
        4 => "TU".to_owned(),
        5 => "TUNEXT".to_owned(),
        6 => "AGN".to_owned(),
        7 => "QRL".to_owned(),
        other => format!("ST{other}"),
    }
}

/// Max user payload bytes fitting inside a single LDPC codeword for an L2 v2 DGRAM.
pub fn gear_1cw_user_bytes(gear: GearId) -> usize {
    match gear {
        GearId::G0 | GearId::G1 | GearId::G1H | GearId::N0 => 0,
        GearId::N1 | GearId::G2 => 10,
        GearId::N2 | GearId::N2H | GearId::N4 | GearId::G3 => 22,
        GearId::N1H | GearId::N3 | GearId::G4 | GearId::G5 => 28,
        GearId::N5 | GearId::G6 | GearId::G7 => 34,
    }
}

/// Compact structured rapid QSO / POTA / SOTA / Contest message (`StreamId::Qso = 10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QsoMessage {
    pub stage: String,
    pub exchange: String,
    pub tu_call: String,
    pub reference: String,
    pub snr_db: Option<i32>,
    pub rec_gear: String,
    pub note: String,
}

impl Default for QsoMessage {
    fn default() -> Self {
        Self {
            stage: "CQ".to_owned(),
            exchange: String::new(),
            tu_call: String::new(),
            reference: String::new(),
            snr_db: None,
            rec_gear: String::new(),
            note: String::new(),
        }
    }
}

impl QsoMessage {
    pub fn to_cbor_map(&self) -> Vec<(CborValue, CborValue)> {
        let st = self.stage.trim().to_ascii_uppercase();
        let m_val = match stage_name_to_id(&st) {
            Some(id) => CborValue::Integer(id.into()),
            None => CborValue::Text(st),
        };
        let mut entries = vec![cbor_kv("m", m_val)];
        if !self.exchange.is_empty() {
            entries.push(cbor_kv("x", CborValue::Text(self.exchange.clone())));
        }
        if !self.tu_call.is_empty() {
            entries.push(cbor_kv(
                "u",
                CborValue::Text(self.tu_call.trim().to_ascii_uppercase()),
            ));
        }
        if !self.reference.is_empty() {
            entries.push(cbor_kv(
                "r",
                CborValue::Text(self.reference.trim().to_ascii_uppercase()),
            ));
        }
        if let Some(s) = self.snr_db {
            entries.push(cbor_kv("s", CborValue::Integer(s.into())));
        }
        if !self.rec_gear.is_empty() {
            entries.push(cbor_kv(
                "g",
                CborValue::Text(self.rec_gear.trim().to_ascii_uppercase()),
            ));
        }
        if !self.note.is_empty() {
            entries.push(cbor_kv("n", CborValue::Text(self.note.clone())));
        }
        entries
    }

    pub fn from_cbor_map(entries: &[(CborValue, CborValue)]) -> Self {
        let stage = match cbor_map_get(entries, "m") {
            Some(v) => {
                if let Some(id) = cbor_as_i64(v) {
                    stage_id_to_name(id)
                } else if let Some(s) = cbor_as_str(v) {
                    s.to_ascii_uppercase()
                } else {
                    "CQ".to_owned()
                }
            }
            None => "CQ".to_owned(),
        };
        Self {
            stage,
            exchange: cbor_map_get(entries, "x")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .to_owned(),
            tu_call: cbor_map_get(entries, "u")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .to_ascii_uppercase(),
            reference: cbor_map_get(entries, "r")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .to_ascii_uppercase(),
            snr_db: cbor_map_get(entries, "s")
                .and_then(cbor_as_i64)
                .map(|v| v as i32),
            rec_gear: cbor_map_get(entries, "g")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .to_ascii_uppercase(),
            note: cbor_map_get(entries, "n")
                .and_then(cbor_as_str)
                .unwrap_or("")
                .to_owned(),
        }
    }
}

pub fn pack_qso_cbor(msg: &QsoMessage) -> Result<Vec<u8>, QsoError> {
    Ok(cbor_dumps(&CborValue::Map(msg.to_cbor_map()))?)
}

pub fn unpack_qso_cbor(raw: &[u8]) -> Result<QsoMessage, QsoError> {
    let val = cbor_loads(raw)?;
    match val {
        CborValue::Map(entries) => Ok(QsoMessage::from_cbor_map(&entries)),
        _ => Err(QsoError::NotAMap),
    }
}

pub fn format_qso_human(msg: &QsoMessage, dst: &str) -> String {
    let mut parts = Vec::new();
    if msg.stage == "TUNEXT" && !msg.tu_call.is_empty() {
        parts.push(format!("TU {} | NOW {}", msg.tu_call, dst).trim().to_owned());
    } else if msg.stage == "CQ" {
        parts.push("CQ".to_owned());
    } else if msg.stage == "CALL" {
        parts.push("DE".to_owned());
    } else {
        parts.push(msg.stage.clone());
    }
    if !msg.reference.is_empty() {
        parts.push(msg.reference.clone());
    }
    if !msg.exchange.is_empty() {
        parts.push(msg.exchange.clone());
    }
    if let Some(s) = msg.snr_db {
        parts.push(format!("{s:+}dB"));
    }
    if !msg.rec_gear.is_empty() {
        parts.push(format!("[{}]", msg.rec_gear));
    }
    if !msg.note.is_empty() {
        parts.push(msg.note.clone());
    }
    parts.join(" ").trim().to_owned()
}

const HF_BANDS_HZ: &[(&str, f64, f64)] = &[
    ("160m", 1_800_000.0, 2_000_000.0),
    ("80m", 3_500_000.0, 4_000_000.0),
    ("60m", 5_300_000.0, 5_410_000.0),
    ("40m", 7_000_000.0, 7_300_000.0),
    ("30m", 10_100_000.0, 10_150_000.0),
    ("20m", 14_000_000.0, 14_350_000.0),
    ("17m", 18_068_000.0, 18_168_000.0),
    ("15m", 21_000_000.0, 21_450_000.0),
    ("12m", 24_890_000.0, 24_990_000.0),
    ("10m", 28_000_000.0, 29_700_000.0),
    ("6m", 50_000_000.0, 54_000_000.0),
];

pub fn freq_hz_to_band(freq_hz: Option<f64>) -> &'static str {
    let Some(f) = freq_hz.filter(|&v| v > 0.0) else {
        return "";
    };
    for &(band, lo, hi) in HF_BANDS_HZ {
        if (lo..=hi).contains(&f) {
            return band;
        }
    }
    ""
}

fn adif_field(tag: &str, val: &str) -> String {
    if val.is_empty() {
        return String::new();
    }
    format!("<{}:{}>{} ", tag.to_ascii_uppercase(), val.chars().count(), val)
}

#[derive(Debug, Clone, Default)]
pub struct AdifRecordInput<'a> {
    pub call: &'a str,
    pub rst_sent: &'a str,
    pub rst_rcvd: &'a str,
    pub freq_hz: Option<f64>,
    pub submode: &'a str,
    pub my_call: &'a str,
    pub my_grid: &'a str,
    pub their_grid: &'a str,
    pub my_sig: &'a str,
    pub my_sig_info: &'a str,
    pub sig: &'a str,
    pub sig_info: &'a str,
    pub comment: &'a str,
    pub when_utc: Option<DateTime<Utc>>,
}

pub fn format_adif_record(inp: &AdifRecordInput<'_>) -> String {
    let dt = inp.when_utc.unwrap_or_else(Utc::now);
    let mut out = String::new();
    out.push_str(&adif_field("CALL", &inp.call.trim().to_ascii_uppercase()));
    out.push_str(&adif_field("QSO_DATE", &dt.format("%Y%m%d").to_string()));
    out.push_str(&adif_field("TIME_ON", &dt.format("%H%M%S").to_string()));
    out.push_str(&adif_field("MODE", "DATA"));
    let submode = if inp.submode.is_empty() {
        "OHF500"
    } else {
        inp.submode
    };
    out.push_str(&adif_field("SUBMODE", &submode.to_ascii_uppercase()));
    let rst_s = if inp.rst_sent.is_empty() { "599" } else { inp.rst_sent };
    let rst_r = if inp.rst_rcvd.is_empty() { "599" } else { inp.rst_rcvd };
    out.push_str(&adif_field("RST_SENT", rst_s));
    out.push_str(&adif_field("RST_RCVD", rst_r));
    if let Some(f) = inp.freq_hz.filter(|&v| v > 0.0) {
        out.push_str(&adif_field("FREQ", &format!("{:.6}", f / 1e6)));
        let band = freq_hz_to_band(Some(f));
        if !band.is_empty() {
            out.push_str(&adif_field("BAND", band));
        }
    }
    if !inp.my_call.is_empty() {
        let mc = inp.my_call.trim().to_ascii_uppercase();
        out.push_str(&adif_field("STATION_CALLSIGN", &mc));
        out.push_str(&adif_field("OPERATOR", &mc));
    }
    if !inp.my_grid.is_empty() {
        out.push_str(&adif_field("MY_GRIDSQUARE", inp.my_grid.trim()));
    }
    if !inp.their_grid.is_empty() {
        out.push_str(&adif_field("GRIDSQUARE", inp.their_grid.trim()));
    }
    if !inp.my_sig.is_empty() {
        out.push_str(&adif_field("MY_SIG", &inp.my_sig.trim().to_ascii_uppercase()));
    }
    if !inp.my_sig_info.is_empty() {
        out.push_str(&adif_field(
            "MY_SIG_INFO",
            &inp.my_sig_info.trim().to_ascii_uppercase(),
        ));
    }
    if !inp.sig.is_empty() {
        out.push_str(&adif_field("SIG", &inp.sig.trim().to_ascii_uppercase()));
    }
    if !inp.sig_info.is_empty() {
        out.push_str(&adif_field(
            "SIG_INFO",
            &inp.sig_info.trim().to_ascii_uppercase(),
        ));
    }
    if !inp.comment.is_empty() {
        out.push_str(&adif_field("COMMENT", inp.comment.trim()));
    }
    out.push_str("<EOR>\n");
    out
}

pub fn append_adif_log(path: &Path, record: &str) -> Result<(), QsoError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let is_new = fs::metadata(path).map(|m| m.len() == 0).unwrap_or(true);
    let mut fp = OpenOptions::new().create(true).append(true).open(path)?;
    if is_new {
        fp.write_all(
            b"Generated by open-hf-2800 ohf-qso\n<ADIF_VER:5>3.1.4 <PROGRAMID:11>open-hf-2800 <EOH>\n",
        )?;
    }
    fp.write_all(record.as_bytes())?;
    Ok(())
}

pub fn format_aprs_tnc2(
    src_call: &str,
    info_payload: &[u8],
    tocall: &str,
    igate_call: &str,
) -> String {
    let info = String::from_utf8_lossy(info_payload).replace(['\r', '\n'], "");
    let tc = if tocall.is_empty() { "APOHF1" } else { tocall };
    let path = if igate_call.trim().is_empty() {
        "TCPIP*".to_owned()
    } else {
        format!("qAR,{}", igate_call.trim().to_ascii_uppercase())
    };
    format!(
        "{}>{},{}:{}",
        src_call.trim().to_ascii_uppercase(),
        tc.trim().to_ascii_uppercase(),
        path,
        info
    )
}
