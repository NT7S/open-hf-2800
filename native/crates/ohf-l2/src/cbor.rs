//! RFC 8949 CBOR codec + open `zstd`/`zlib` compression framing (47 CFR § 97.309(a)(4)).
//!
//! Direct bit-exact port of `modem/open_hf_l2/cbor_codec.py`.

use std::io::{Read, Write};

use ciborium::Value as CborValue;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use thiserror::Error;

pub const COMP_NONE: u8 = 0;
pub const COMP_ZSTD: u8 = 1;
pub const COMP_ZLIB: u8 = 2;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("unknown compression algorithm tag: {0}")]
    UnknownCompAlg(u8),
    #[error("compression/decompression failed: {0}")]
    Compression(String),
    #[error("CBOR decode error: {0}")]
    CborDecode(String),
    #[error("CBOR encode error: {0}")]
    CborEncode(String),
}

pub fn supported_comp_names() -> Vec<String> {
    vec!["zstd".to_owned(), "zlib".to_owned()]
}

/// Compress payload only if it yields at least `min_gain_bytes` reduction.
pub fn compress_payload(data: &[u8], prefer_zstd: bool, min_gain_bytes: usize) -> (Vec<u8>, u8) {
    if data.len() < 24 {
        return (data.to_vec(), COMP_NONE);
    }
    if prefer_zstd {
        if let Ok(comp) = zstd::bulk::compress(data, 3) {
            if comp.len() + min_gain_bytes <= data.len() {
                return (comp, COMP_ZSTD);
            }
        }
        return (data.to_vec(), COMP_NONE);
    }
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
    if enc.write_all(data).is_ok() {
        if let Ok(comp) = enc.finish() {
            if comp.len() + min_gain_bytes <= data.len() {
                return (comp, COMP_ZLIB);
            }
        }
    }
    (data.to_vec(), COMP_NONE)
}

/// Decompress payload according to algorithm tag (`COMP_NONE`, `COMP_ZSTD`, `COMP_ZLIB`).
pub fn decompress_payload(data: &[u8], alg: u8) -> Result<Vec<u8>, CodecError> {
    match alg {
        COMP_NONE => Ok(data.to_vec()),
        COMP_ZSTD => zstd::stream::decode_all(data)
            .map_err(|e| CodecError::Compression(format!("zstd: {e}"))),
        COMP_ZLIB => {
            let mut dec = ZlibDecoder::new(data);
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| CodecError::Compression(format!("zlib: {e}")))?;
            Ok(out)
        }
        other => Err(CodecError::UnknownCompAlg(other)),
    }
}

/// Encode a `ciborium::Value` into RFC 8949 CBOR bytes matching Python `cbor_dumps` (preserves map key order).
pub fn cbor_dumps(val: &CborValue) -> Result<Vec<u8>, CodecError> {
    let mut out = Vec::new();
    encode_value(val, &mut out)?;
    Ok(out)
}

fn encode_head(major: u8, val: u64, out: &mut Vec<u8>) {
    let mt = major << 5;
    if val < 24 {
        out.push(mt | (val as u8));
    } else if val < 0x100 {
        out.push(mt | 24);
        out.push(val as u8);
    } else if val < 0x1_0000 {
        out.push(mt | 25);
        out.extend_from_slice(&(val as u16).to_be_bytes());
    } else if val < 0x1_0000_0000 {
        out.push(mt | 26);
        out.extend_from_slice(&(val as u32).to_be_bytes());
    } else {
        out.push(mt | 27);
        out.extend_from_slice(&val.to_be_bytes());
    }
}

fn encode_value(val: &CborValue, out: &mut Vec<u8>) -> Result<(), CodecError> {
    match val {
        CborValue::Null => out.push(0xF6),
        CborValue::Bool(false) => out.push(0xF4),
        CborValue::Bool(true) => out.push(0xF5),
        CborValue::Integer(n) => {
            let v: i128 = (*n).into();
            if v >= 0 {
                encode_head(0, v as u64, out);
            } else {
                encode_head(1, (-1 - v) as u64, out);
            }
        }
        CborValue::Bytes(b) => {
            encode_head(2, b.len() as u64, out);
            out.extend_from_slice(b);
        }
        CborValue::Text(s) => {
            let b = s.as_bytes();
            encode_head(3, b.len() as u64, out);
            out.extend_from_slice(b);
        }
        CborValue::Array(arr) => {
            encode_head(4, arr.len() as u64, out);
            for item in arr {
                encode_value(item, out)?;
            }
        }
        CborValue::Map(entries) => {
            encode_head(5, entries.len() as u64, out);
            for (k, v) in entries {
                encode_value(k, out)?;
                encode_value(v, out)?;
            }
        }
        CborValue::Float(f) => {
            if f.is_nan() {
                out.extend_from_slice(&[0xF9, 0x7E, 0x00]);
            } else {
                out.push(0xFB);
                out.extend_from_slice(&f.to_be_bytes());
            }
        }
        CborValue::Tag(tag, inner) => {
            encode_head(6, *tag, out);
            encode_value(inner, out)?;
        }
        other => {
            return Err(CodecError::CborEncode(format!(
                "unsupported CBOR value: {other:?}"
            )));
        }
    }
    Ok(())
}

/// Deserialize RFC 8949 CBOR bytes into a `ciborium::Value`, rejecting trailing bytes.
pub fn cbor_loads(data: &[u8]) -> Result<CborValue, CodecError> {
    let mut cursor = std::io::Cursor::new(data);
    let val: CborValue = ciborium::de::from_reader(&mut cursor)
        .map_err(|e| CodecError::CborDecode(e.to_string()))?;
    if (cursor.position() as usize) != data.len() {
        return Err(CodecError::CborDecode(format!(
            "trailing bytes after CBOR object ({} extra)",
            data.len() - (cursor.position() as usize)
        )));
    }
    Ok(val)
}

/// Helper to build a CBOR map entry with a text key.
pub fn cbor_kv(k: &str, v: CborValue) -> (CborValue, CborValue) {
    (CborValue::Text(k.to_owned()), v)
}

/// Helper to look up a text key in a CBOR map slice.
pub fn cbor_map_get<'a>(entries: &'a [(CborValue, CborValue)], key: &str) -> Option<&'a CborValue> {
    entries.iter().find_map(|(k, v)| match k {
        CborValue::Text(s) if s == key => Some(v),
        _ => None,
    })
}

pub fn cbor_as_str(v: &CborValue) -> Option<&str> {
    match v {
        CborValue::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

pub fn cbor_as_i64(v: &CborValue) -> Option<i64> {
    match v {
        CborValue::Integer(n) => {
            let x: i128 = (*n).into();
            i64::try_from(x).ok()
        }
        _ => None,
    }
}

pub fn cbor_as_u64(v: &CborValue) -> Option<u64> {
    match v {
        CborValue::Integer(n) => {
            let x: i128 = (*n).into();
            u64::try_from(x).ok()
        }
        _ => None,
    }
}

pub fn cbor_as_f64(v: &CborValue) -> Option<f64> {
    match v {
        CborValue::Float(f) => Some(*f),
        CborValue::Integer(n) => {
            let x: i128 = (*n).into();
            Some(x as f64)
        }
        _ => None,
    }
}

pub fn cbor_as_bool(v: &CborValue) -> Option<bool> {
    match v {
        CborValue::Bool(b) => Some(*b),
        _ => None,
    }
}

pub fn cbor_as_str_vec(v: &CborValue) -> Option<Vec<String>> {
    match v {
        CborValue::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                out.push(cbor_as_str(item)?.to_owned());
            }
            Some(out)
        }
        _ => None,
    }
}
