//! Wire framing for L1 Wire v2 (`0x42`): 18-byte (144-bit) `BurstHeader`, CRC-24Q, CRC-32 & Micro-Beacons.
//!
//! Direct bit-exact port of `bench/open_hf_bench/framing.py`.

use ohf_proto::GearId;
use thiserror::Error;

use crate::tables::{L1_HEADER_BYTES, L1_HEADER_MAGIC_NIBBLE, L1_WIRE_VERSION};

const HDR_GEAR_MASK: u8 = 0x0F;
const HDR_RV_SHIFT: u8 = 4;
const HDR_RV_MASK: u8 = 0x03;
const HDR_FLAG_NARROW: u8 = 0x40;
const HDR_FLAG_BEACON: u8 = 0x80;

const CALL_ALPHABET: &[u8] = b" 0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ/";
const CALL_BASE: u64 = 38;
const HDR_CALL_CHARS: usize = 11;
const GRID_NONE: u32 = 0x1FF_FFFF;

#[derive(Debug, Error)]
pub enum FramingError {
    #[error("invalid Maidenhead grid locator: {0}")]
    InvalidGrid(String),
    #[error("callsign '{0}' exceeds maximum length of {HDR_CALL_CHARS} characters")]
    CallsignTooLong(String),
}

/// Decoded 48-bit Header-Only Micro-Beacon propagation payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeaconInfo {
    pub grid: String,
    pub pwr_dbm: u8,
    pub caps: u8,
    pub beacon_seq: u8,
}

impl Default for BeaconInfo {
    fn default() -> Self {
        Self {
            grid: String::new(),
            pwr_dbm: 37,
            caps: 0,
            beacon_seq: 0,
        }
    }
}

/// Self-describing 18-byte L1 v2 burst header (sent in rugged `pi/2-BPSK R=1/4`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BurstHeader {
    pub gear_id: GearId,
    pub narrow_mode: bool,
    pub n_payload_blocks: u8,
    pub payload_len: u16,
    pub callsign: String,
    pub seq_num: u16,
    pub version: u8,
    pub rv: u8,
    pub is_beacon: bool,
    pub beacon: Option<BeaconInfo>,
}

/// Standard CRC-16/CCITT-FALSE (`poly = 0x1021`, `init = 0xFFFF`).
pub fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Standard CRC-24Q (`poly = 0x1864CFB`, `init = 0xB704CE`) for L1 v2 `BurstHeader`.
pub fn crc24q(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xB704CE;
    for &b in data {
        crc ^= (b as u32) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if (crc & 0x0100_0000) != 0 {
                crc ^= 0x0186_4CFB;
            }
        }
    }
    crc & 0x00FF_FFFF
}

/// Standard IEEE 802.3 CRC-32 (matching Python `zlib.crc32`).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

pub fn pack_maidenhead_grid(grid: &str) -> Result<(u32, bool), FramingError> {
    let g = grid.trim();
    if g.is_empty() {
        return Ok((GRID_NONE, false));
    }
    let (g6, is_6) = if g.len() == 4 {
        (format!("{}MM", g.to_ascii_uppercase()), false)
    } else if g.len() >= 6 {
        (g[..6].to_ascii_uppercase(), true)
    } else {
        return Err(FramingError::InvalidGrid(grid.to_owned()));
    };
    let b = g6.as_bytes();
    if b.len() != 6
        || !(b'A'..=b'R').contains(&b[0])
        || !(b'A'..=b'R').contains(&b[1])
        || !b[2].is_ascii_digit()
        || !b[3].is_ascii_digit()
        || !(b'A'..=b'X').contains(&b[4])
        || !(b'A'..=b'X').contains(&b[5])
    {
        return Err(FramingError::InvalidGrid(grid.to_owned()));
    }
    let f1 = (b[0] - b'A') as u32;
    let f2 = (b[1] - b'A') as u32;
    let s1 = (b[2] - b'0') as u32;
    let s2 = (b[3] - b'0') as u32;
    let u1 = (b[4] - b'A') as u32;
    let u2 = (b[5] - b'A') as u32;
    let code = ((((f1 * 18 + f2) * 10 + s1) * 10 + s2) * 24 + u1) * 24 + u2;
    Ok((code, is_6))
}

pub fn unpack_maidenhead_grid(code: u32, is_6char: bool) -> String {
    if code == GRID_NONE || code >= 18 * 18 * 10 * 10 * 24 * 24 {
        return String::new();
    }
    let mut v = code;
    let u2 = (v % 24) as u8;
    v /= 24;
    let u1 = (v % 24) as u8;
    v /= 24;
    let s2 = (v % 10) as u8;
    v /= 10;
    let s1 = (v % 10) as u8;
    v /= 10;
    let f2 = (v % 18) as u8;
    let f1 = (v / 18) as u8;
    let mut out = String::with_capacity(if is_6char { 6 } else { 4 });
    out.push((b'A' + f1) as char);
    out.push((b'A' + f2) as char);
    out.push((b'0' + s1) as char);
    out.push((b'0' + s2) as char);
    if is_6char {
        out.push((b'a' + u1) as char);
        out.push((b'a' + u2) as char);
    }
    out
}

pub fn pack_beacon_48b(info: &BeaconInfo) -> Result<(u16, u16, u16), FramingError> {
    let (grid_code, is_6) = pack_maidenhead_grid(&info.grid)?;
    let pwr = (info.pwr_dbm.min(63)) as u64;
    let caps = info.caps as u64;
    let bseq = info.beacon_seq as u64;
    let word48: u64 = ((grid_code & 0x01FF_FFFF) as u64)
        | (if is_6 { 1u64 } else { 0u64 } << 25)
        | ((pwr & 0x3F) << 26)
        | (caps << 32)
        | (bseq << 40);
    Ok((
        ((word48 >> 32) & 0xFFFF) as u16,
        ((word48 >> 16) & 0xFFFF) as u16,
        (word48 & 0xFFFF) as u16,
    ))
}

pub fn unpack_beacon_48b(word_hi: u16, word_mid: u16, word_lo: u16) -> BeaconInfo {
    let word48: u64 = ((word_hi as u64) << 32) | ((word_mid as u64) << 16) | (word_lo as u64);
    let grid_code = (word48 & 0x01FF_FFFF) as u32;
    let is_6 = ((word48 >> 25) & 1) != 0;
    let pwr_dbm = ((word48 >> 26) & 0x3F) as u8;
    let caps = ((word48 >> 32) & 0xFF) as u8;
    let beacon_seq = ((word48 >> 40) & 0xFF) as u8;
    BeaconInfo {
        grid: unpack_maidenhead_grid(grid_code, is_6),
        pwr_dbm,
        caps,
        beacon_seq,
    }
}

fn call_char_to_val(ch: u8) -> Option<u64> {
    CALL_ALPHABET.iter().position(|&c| c == ch).map(|i| i as u64)
}

pub fn pack_hdr_callsign(callsign: &str, spare: u8) -> Result<[u8; 8], FramingError> {
    let mut s = callsign.trim().to_ascii_uppercase();
    let mut ssid: u64 = 0;
    if let Some((base_s, ssid_s)) = s.rsplit_once('-') {
        if !ssid_s.is_empty() && ssid_s.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(v) = ssid_s.parse::<u64>() {
                if v <= 15 {
                    ssid = v;
                    s = base_s.trim().to_owned();
                }
            }
        }
    }
    let clean: Vec<u8> = s
        .bytes()
        .filter(|&b| b != b' ' && call_char_to_val(b).is_some())
        .collect();
    if clean.len() > HDR_CALL_CHARS {
        return Err(FramingError::CallsignTooLong(callsign.to_owned()));
    }
    let mut val: u64 = 0;
    for i in 0..HDR_CALL_CHARS {
        let ch = if i < clean.len() { clean[i] } else { b' ' };
        val = val * CALL_BASE + call_char_to_val(ch).unwrap_or(0);
    }
    let word = (val << 6) | (ssid << 2) | ((spare & 0x03) as u64);
    Ok(word.to_be_bytes())
}

pub fn unpack_hdr_callsign(raw: &[u8; 8]) -> (String, u8) {
    let word = u64::from_be_bytes(*raw);
    let ssid = ((word >> 2) & 0x0F) as u8;
    let spare = (word & 0x03) as u8;
    let mut val = word >> 6;
    let mut chars = [b' '; HDR_CALL_CHARS];
    for i in (0..HDR_CALL_CHARS).rev() {
        let rem = (val % CALL_BASE) as usize;
        val /= CALL_BASE;
        chars[i] = CALL_ALPHABET[rem];
    }
    let call = std::str::from_utf8(&chars).unwrap_or("").trim().to_owned();
    let text = if !call.is_empty() && ssid > 0 {
        format!("{call}-{ssid}")
    } else {
        call
    };
    (text, spare)
}

/// Convert bytes -> MSB-first `u8` bit vector (`0` or `1`).
pub fn bytes_to_bits(data: &[u8]) -> Vec<u8> {
    let mut bits = Vec::with_capacity(data.len() * 8);
    for &b in data {
        for shift in (0..8).rev() {
            bits.push((b >> shift) & 1);
        }
    }
    bits
}

/// Convert MSB-first `u8` bit slice -> bytes (zero-pads trailing partial byte).
pub fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    let n_bytes = bits.len().div_ceil(8);
    let mut out = vec![0u8; n_bytes];
    for (i, &bit) in bits.iter().enumerate() {
        if (bit & 1) != 0 {
            out[i / 8] |= 1u8 << (7 - (i % 8));
        }
    }
    out
}

/// Serialize `BurstHeader` into exact 18 bytes (144 bits) with CRC-24Q.
pub fn pack_header(hdr: &BurstHeader) -> Result<[u8; L1_HEADER_BYTES], FramingError> {
    let magic_ver = L1_HEADER_MAGIC_NIBBLE | (hdr.version & 0x0F);
    let narrow_flag = if hdr.narrow_mode { HDR_FLAG_NARROW } else { 0x00 };

    let mut body = [0u8; 15];
    body[0] = magic_ver;

    if hdr.is_beacon {
        let default_b = BeaconInfo {
            beacon_seq: (hdr.seq_num & 0xFF) as u8,
            ..BeaconInfo::default()
        };
        let binfo = hdr.beacon.as_ref().unwrap_or(&default_b);
        let (w_hi, w_mid, w_lo) = pack_beacon_48b(binfo)?;
        let bseq = (w_hi >> 8) as u8;
        let caps = (w_hi & 0xFF) as u8;
        body[1] = HDR_FLAG_BEACON | narrow_flag | (bseq & 0x3F);
        let call = pack_hdr_callsign(&hdr.callsign, bseq >> 6)?;
        body[2..10].copy_from_slice(&call);
        body[10] = caps;
        body[11..13].copy_from_slice(&w_mid.to_be_bytes());
        body[13..15].copy_from_slice(&w_lo.to_be_bytes());
    } else {
        body[1] = (hdr.gear_id.wire_idx() & HDR_GEAR_MASK)
            | ((hdr.rv & HDR_RV_MASK) << HDR_RV_SHIFT)
            | narrow_flag;
        let call = pack_hdr_callsign(&hdr.callsign, 0)?;
        body[2..10].copy_from_slice(&call);
        body[10] = hdr.n_payload_blocks;
        body[11..13].copy_from_slice(&hdr.payload_len.to_be_bytes());
        body[13..15].copy_from_slice(&hdr.seq_num.to_be_bytes());
    }

    let crc = crc24q(&body);
    let mut out = [0u8; L1_HEADER_BYTES];
    out[..15].copy_from_slice(&body);
    out[15] = ((crc >> 16) & 0xFF) as u8;
    out[16] = ((crc >> 8) & 0xFF) as u8;
    out[17] = (crc & 0xFF) as u8;
    Ok(out)
}

/// Parse 18-byte L1 v2 `BurstHeader` and verify magic/version + CRC-24Q.
pub fn unpack_header(raw: &[u8]) -> Option<BurstHeader> {
    if raw.len() != L1_HEADER_BYTES {
        return None;
    }
    let body = &raw[..15];
    let rx_crc = ((raw[15] as u32) << 16) | ((raw[16] as u32) << 8) | (raw[17] as u32);
    if rx_crc != crc24q(body) {
        return None;
    }
    let magic_ver = body[0];
    let ver = magic_ver & 0x0F;
    if (magic_ver & 0xF0) != L1_HEADER_MAGIC_NIBBLE || ver != L1_WIRE_VERSION {
        return None;
    }
    let gear_flags = body[1];
    let call_b: [u8; 8] = body[2..10].try_into().ok()?;
    let n_blk = body[10];
    let plen_field = u16::from_be_bytes([body[11], body[12]]);
    let seq_field = u16::from_be_bytes([body[13], body[14]]);
    let (callsign, spare) = unpack_hdr_callsign(&call_b);
    let narrow = (gear_flags & HDR_FLAG_NARROW) != 0;

    if (gear_flags & HDR_FLAG_BEACON) != 0 {
        let bseq = ((spare & 0x03) << 6) | (gear_flags & 0x3F);
        let binfo = unpack_beacon_48b(((bseq as u16) << 8) | (n_blk as u16), plen_field, seq_field);
        Some(BurstHeader {
            gear_id: if narrow { GearId::G0 } else { GearId::G1 },
            narrow_mode: narrow,
            n_payload_blocks: 0,
            payload_len: 0,
            callsign,
            seq_num: binfo.beacon_seq as u16,
            version: ver,
            rv: 0,
            is_beacon: true,
            beacon: Some(binfo),
        })
    } else {
        let gear_id = GearId::from_wire(gear_flags & HDR_GEAR_MASK, narrow)?;
        Some(BurstHeader {
            gear_id,
            narrow_mode: narrow,
            n_payload_blocks: n_blk,
            payload_len: plen_field,
            callsign,
            seq_num: seq_field,
            version: ver,
            rv: (gear_flags >> HDR_RV_SHIFT) & HDR_RV_MASK,
            is_beacon: false,
            beacon: None,
        })
    }
}

/// Append standard IEEE CRC-32 (4 bytes, big-endian) to payload bytes.
pub fn pack_payload_with_crc32(payload: &[u8]) -> Vec<u8> {
    let crc = crc32_ieee(payload);
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.extend_from_slice(payload);
    out.extend_from_slice(&crc.to_be_bytes());
    out
}

/// Slice `payload_len` bytes + 4-byte CRC-32 and verify integrity.
pub fn unpack_payload_with_crc32(raw: &[u8], payload_len: usize) -> (Vec<u8>, bool) {
    if raw.len() < payload_len + 4 {
        return (Vec::new(), false);
    }
    let data = &raw[..payload_len];
    let rx_crc = u32::from_be_bytes([
        raw[payload_len],
        raw[payload_len + 1],
        raw[payload_len + 2],
        raw[payload_len + 3],
    ]);
    let calc_crc = crc32_ieee(data);
    (data.to_vec(), rx_crc == calc_crc)
}

/// Wire byte length of a Compact Narrow Short-SACK (9-byte body + 3-byte CRC-24Q = 96 bits).
pub const SHORT_SACK_BYTES: usize = 12;
/// Upper-nibble magic marker for Compact Narrow Short-SACK (`0xA_`).
pub const SHORT_SACK_MAGIC_NIBBLE: u8 = 0xA0;
/// Narrow block count for Fast QPSK Short-SACK (shortened `R1/2`, 384 bits = 8 blocks = 1.48 s).
pub const SHORT_SACK_FAST_BLOCKS: usize = 8;
/// Narrow block count for Robust `pi/2-BPSK` Short-SACK (shortened `R2/3`, 288 bits = 12 blocks = 1.88 s).
pub const SHORT_SACK_ROBUST_BLOCKS: usize = 12;

/// Compact 12-byte (96-bit) Narrowband Short-SACK carried directly after the narrow 256-sym
/// preamble with shortened QC-LDPC (`1.48 s` QPSK or `1.88 s` `pi/2-BPSK`) — negotiated via
/// `FLAG_NARROW_V2` (`0x20`) on `CONNECT`/`CONN_ACK`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShortSack {
    pub session_id: u16,
    pub ack_seq: u16,
    pub ok: bool,
    pub next_rv: u8,
    pub sub_count: u8,
    pub ack_bitmap: u8,
    pub rec_gear: GearId,
    pub snr_db: Option<f64>,
    pub evm_db: Option<f64>,
    pub robust_bpsk: bool,
}

/// Serialize [`ShortSack`] into exact 12 bytes (9-byte body + 3-byte big-endian CRC-24Q).
pub fn pack_short_sack(ss: &ShortSack) -> [u8; SHORT_SACK_BYTES] {
    let mut body = [0u8; 9];
    body[0] = SHORT_SACK_MAGIC_NIBBLE
        | (if ss.ok { 0x08 } else { 0x00 })
        | (if ss.robust_bpsk { 0x04 } else { 0x00 })
        | (ss.next_rv & 0x03);
    body[1..3].copy_from_slice(&ss.session_id.to_be_bytes());
    body[3..5].copy_from_slice(&ss.ack_seq.to_be_bytes());
    // Compact Narrow Short-SACK carries a 4-bit rec_gear index (`0..=15`); wide-only `G1H`
    // is never valid in a 500 Hz narrow session and falls back defensively to `G1` (1).
    let rec_idx = if ss.rec_gear == GearId::G1H {
        GearId::G1 as u8
    } else {
        (ss.rec_gear as u8) & 0x0F
    };
    body[5] = ((ss.sub_count & 0x0F) << 4) | rec_idx;
    body[6] = ss.ack_bitmap;
    body[7] = match ss.snr_db {
        Some(v) if v.is_finite() => ((v + 30.0) * 2.0).round().clamp(0.0, 254.0) as u8,
        _ => 0xFF,
    };
    body[8] = match ss.evm_db {
        Some(v) if v.is_finite() && v <= 0.0 => ((-v) * 4.0).round().clamp(0.0, 254.0) as u8,
        _ => 0xFF,
    };
    let crc = crc24q(&body);
    let mut out = [0u8; SHORT_SACK_BYTES];
    out[..9].copy_from_slice(&body);
    out[9] = ((crc >> 16) & 0xFF) as u8;
    out[10] = ((crc >> 8) & 0xFF) as u8;
    out[11] = (crc & 0xFF) as u8;
    out
}

/// Parse 12-byte [`ShortSack`], verifying `0xA_` magic nibble, valid `GearId`, and CRC-24Q.
pub fn unpack_short_sack(raw: &[u8]) -> Option<ShortSack> {
    if raw.len() != SHORT_SACK_BYTES {
        return None;
    }
    let body = &raw[..9];
    let rx_crc = ((raw[9] as u32) << 16) | ((raw[10] as u32) << 8) | (raw[11] as u32);
    if rx_crc != crc24q(body) {
        return None;
    }
    if (body[0] & 0xF0) != SHORT_SACK_MAGIC_NIBBLE {
        return None;
    }
    let ok = (body[0] & 0x08) != 0;
    let robust_bpsk = (body[0] & 0x04) != 0;
    let next_rv = body[0] & 0x03;
    let session_id = u16::from_be_bytes([body[1], body[2]]);
    let ack_seq = u16::from_be_bytes([body[3], body[4]]);
    let sub_count = (body[5] >> 4) & 0x0F;
    let rec_gear = GearId::from_idx(body[5] & 0x0F)?;
    let ack_bitmap = body[6];
    let snr_db = if body[7] == 0xFF {
        None
    } else {
        Some((body[7] as f64) * 0.5 - 30.0)
    };
    let evm_db = if body[8] == 0xFF {
        None
    } else {
        Some(-((body[8] as f64) * 0.25))
    };
    Some(ShortSack {
        session_id,
        ack_seq,
        ok,
        next_rv,
        sub_count,
        ack_bitmap,
        rec_gear,
        snr_db,
        evm_db,
        robust_bpsk,
    })
}
