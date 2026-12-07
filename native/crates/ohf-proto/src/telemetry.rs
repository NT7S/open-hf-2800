//! Binary high-refresh telemetry framing (`OHFT` v1 on TCP `:7351`).
//!
//! All multi-byte fields are little-endian. See `docs/15-daemon-ipc-and-telemetry.md`.

use std::io::{Read, Write};
use thiserror::Error;

pub const OHFT_MAGIC: [u8; 4] = *b"OHFT";
pub const OHFT_VERSION: u8 = 1;
pub const OHFT_HEADER_BYTES: usize = 16;
pub const MAX_PAYLOAD_LEN: usize = 65_536;
pub const MAX_CONSTELLATION_PTS: usize = 512;

/// State flag bits shared by `FFT_ROW` and `AUDIO_METER`.
pub mod state_flags {
    pub const PTT: u8 = 1 << 0;
    pub const BUSY: u8 = 1 << 1;
    pub const RX_SYNC: u8 = 1 << 2;
    pub const RX_CLIP: u8 = 1 << 3;
    pub const NARROW_ONLY: u8 = 1 << 4;
    pub const TX_CALIBRATE: u8 = 1 << 5;
}

/// Subscription mask bits in `CLIENT_HELLO`.
pub mod subscribe_mask {
    pub const FFT_ROW: u16 = 1 << 0;
    pub const CONSTELLATION: u16 = 1 << 1;
    pub const WATERFALL_TAG: u16 = 1 << 2;
    pub const AUDIO_METER: u16 = 1 << 3;
    pub const ALL: u16 = FFT_ROW | CONSTELLATION | WATERFALL_TAG | AUDIO_METER;
}

/// Tag flags in `WATERFALL_TAG`.
pub mod tag_flags {
    pub const BEACON: u8 = 1 << 0;
    pub const CRC_OK: u8 = 1 << 1;
    pub const NARROW: u8 = 1 << 2;
    pub const TO_US: u8 = 1 << 3;
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryMsgType {
    FftRow = 0x01,
    Constellation = 0x02,
    WaterfallTag = 0x03,
    AudioMeter = 0x04,
    ClientHello = 0x10,
}

impl TelemetryMsgType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0x01 => Some(Self::FftRow),
            0x02 => Some(Self::Constellation),
            0x03 => Some(Self::WaterfallTag),
            0x04 => Some(Self::AudioMeter),
            0x10 => Some(Self::ClientHello),
            _ => None,
        }
    }
}

#[derive(Debug, Error)]
pub enum TelemetryError {
    #[error("invalid OHFT magic bytes: {0:?}")]
    InvalidMagic([u8; 4]),
    #[error("unsupported OHFT version: {0}")]
    UnsupportedVersion(u8),
    #[error("unknown OHFT message type: 0x{0:02x}")]
    UnknownMsgType(u8),
    #[error("payload length {0} exceeds maximum {MAX_PAYLOAD_LEN}")]
    PayloadTooLarge(usize),
    #[error("malformed payload: {0}")]
    MalformedPayload(&'static str),
    #[error("invalid UTF-8 in telemetry string: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Quantize dBFS (`-120.0..=+7.5`) into 0.5 dB `u8` steps for waterfall bins.
#[inline]
pub fn dbfs_to_u8(dbfs: f32) -> u8 {
    let q = ((dbfs + 120.0) * 2.0).round();
    q.clamp(0.0, 255.0) as u8
}

/// Convert quantized 0.5 dB `u8` waterfall bin back to dBFS.
#[inline]
pub fn u8_to_dbfs(v: u8) -> f32 {
    -120.0 + 0.5 * (v as f32)
}

/// Quantize normalized constellation coordinate into Q12 signed `i16`.
#[inline]
pub fn f32_to_q12(v: f32) -> i16 {
    (v * 4096.0).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// Convert Q12 signed `i16` constellation coordinate back to `f32`.
#[inline]
pub fn q12_to_f32(q: i16) -> f32 {
    (q as f32) / 4096.0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHello {
    pub requested_fps: u16,
    pub subscribe_mask: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FftRow {
    pub ts_us: u64,
    pub fs_hz: u32,
    pub fft_size: u16,
    pub bin_start: u16,
    pub state_flags: u8,
    pub rx_rms_dbfs: f32,
    pub rx_peak_dbfs: f32,
    pub tx_rms_dbfs: f32,
    pub bins: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConstellationFrame {
    pub ts_us: u64,
    pub gear_idx: u8,
    pub rv: u8,
    pub carrier_hz: f32,
    pub snr_db: f32,
    pub evm_db: f32,
    pub pts: Vec<(i16, i16)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WaterfallTag {
    pub t_start_us: u64,
    pub t_end_us: u64,
    pub carrier_hz: f32,
    pub bw_hz: f32,
    pub snr_db: f32,
    pub gear_idx: u8,
    pub tag_flags: u8,
    pub callsign: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioMeter {
    pub ts_us: u64,
    pub rx_rms_dbfs: f32,
    pub rx_peak_dbfs: f32,
    pub tx_rms_dbfs: f32,
    pub tx_peak_dbfs: f32,
    pub state_flags: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TelemetryFrame {
    ClientHello(ClientHello),
    FftRow(FftRow),
    Constellation(ConstellationFrame),
    WaterfallTag(WaterfallTag),
    AudioMeter(AudioMeter),
}

impl TelemetryFrame {
    pub fn msg_type(&self) -> TelemetryMsgType {
        match self {
            Self::ClientHello(_) => TelemetryMsgType::ClientHello,
            Self::FftRow(_) => TelemetryMsgType::FftRow,
            Self::Constellation(_) => TelemetryMsgType::Constellation,
            Self::WaterfallTag(_) => TelemetryMsgType::WaterfallTag,
            Self::AudioMeter(_) => TelemetryMsgType::AudioMeter,
        }
    }

    /// Encode this frame with its 16-byte `OHFT` header into a new `Vec<u8>`.
    pub fn encode(&self, seq: u32, flags: u16) -> Result<Vec<u8>, TelemetryError> {
        let mut payload = Vec::new();
        match self {
            Self::ClientHello(h) => {
                payload.extend_from_slice(&h.requested_fps.to_le_bytes());
                payload.extend_from_slice(&h.subscribe_mask.to_le_bytes());
            }
            Self::FftRow(r) => {
                let n_bins: u16 = r
                    .bins
                    .len()
                    .try_into()
                    .map_err(|_| TelemetryError::PayloadTooLarge(r.bins.len()))?;
                payload.reserve(32 + r.bins.len());
                payload.extend_from_slice(&r.ts_us.to_le_bytes());
                payload.extend_from_slice(&r.fs_hz.to_le_bytes());
                payload.extend_from_slice(&r.fft_size.to_le_bytes());
                payload.extend_from_slice(&r.bin_start.to_le_bytes());
                payload.extend_from_slice(&n_bins.to_le_bytes());
                payload.push(r.state_flags);
                payload.push(0);
                payload.extend_from_slice(&r.rx_rms_dbfs.to_le_bytes());
                payload.extend_from_slice(&r.rx_peak_dbfs.to_le_bytes());
                payload.extend_from_slice(&r.tx_rms_dbfs.to_le_bytes());
                payload.extend_from_slice(&r.bins);
            }
            Self::Constellation(c) => {
                let n_pts = c.pts.len().min(MAX_CONSTELLATION_PTS);
                payload.reserve(24 + 4 * n_pts);
                payload.extend_from_slice(&c.ts_us.to_le_bytes());
                payload.push(c.gear_idx);
                payload.push(c.rv);
                payload.extend_from_slice(&(n_pts as u16).to_le_bytes());
                payload.extend_from_slice(&c.carrier_hz.to_le_bytes());
                payload.extend_from_slice(&c.snr_db.to_le_bytes());
                payload.extend_from_slice(&c.evm_db.to_le_bytes());
                for &(i, q) in &c.pts[..n_pts] {
                    payload.extend_from_slice(&i.to_le_bytes());
                    payload.extend_from_slice(&q.to_le_bytes());
                }
            }
            Self::WaterfallTag(t) => {
                let cs_b = t.callsign.as_bytes();
                let lbl_b = t.label.as_bytes();
                if cs_b.len() > 255 || lbl_b.len() > 255 {
                    return Err(TelemetryError::MalformedPayload(
                        "callsign or label exceeds 255 bytes",
                    ));
                }
                payload.reserve(32 + cs_b.len() + lbl_b.len());
                payload.extend_from_slice(&t.t_start_us.to_le_bytes());
                payload.extend_from_slice(&t.t_end_us.to_le_bytes());
                payload.extend_from_slice(&t.carrier_hz.to_le_bytes());
                payload.extend_from_slice(&t.bw_hz.to_le_bytes());
                payload.extend_from_slice(&t.snr_db.to_le_bytes());
                payload.push(t.gear_idx);
                payload.push(t.tag_flags);
                payload.push(cs_b.len() as u8);
                payload.push(lbl_b.len() as u8);
                payload.extend_from_slice(cs_b);
                payload.extend_from_slice(lbl_b);
            }
            Self::AudioMeter(m) => {
                payload.reserve(28);
                payload.extend_from_slice(&m.ts_us.to_le_bytes());
                payload.extend_from_slice(&m.rx_rms_dbfs.to_le_bytes());
                payload.extend_from_slice(&m.rx_peak_dbfs.to_le_bytes());
                payload.extend_from_slice(&m.tx_rms_dbfs.to_le_bytes());
                payload.extend_from_slice(&m.tx_peak_dbfs.to_le_bytes());
                payload.push(m.state_flags);
                payload.extend_from_slice(&[0u8; 3]);
            }
        }

        if payload.len() > MAX_PAYLOAD_LEN {
            return Err(TelemetryError::PayloadTooLarge(payload.len()));
        }

        let mut out = Vec::with_capacity(OHFT_HEADER_BYTES + payload.len());
        out.extend_from_slice(&OHFT_MAGIC);
        out.push(OHFT_VERSION);
        out.push(self.msg_type() as u8);
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }

    pub fn write_to<W: Write>(&self, w: &mut W, seq: u32, flags: u16) -> Result<(), TelemetryError> {
        let raw = self.encode(seq, flags)?;
        w.write_all(&raw)?;
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<(u32, u16, Self), TelemetryError> {
        let mut hdr = [0u8; OHFT_HEADER_BYTES];
        r.read_exact(&mut hdr)?;
        let magic: [u8; 4] = hdr[0..4].try_into().unwrap();
        if magic != OHFT_MAGIC {
            return Err(TelemetryError::InvalidMagic(magic));
        }
        let ver = hdr[4];
        if ver != OHFT_VERSION {
            return Err(TelemetryError::UnsupportedVersion(ver));
        }
        let msg_type = TelemetryMsgType::from_u8(hdr[5])
            .ok_or(TelemetryError::UnknownMsgType(hdr[5]))?;
        let flags = u16::from_le_bytes(hdr[6..8].try_into().unwrap());
        let seq = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as usize;
        if payload_len > MAX_PAYLOAD_LEN {
            return Err(TelemetryError::PayloadTooLarge(payload_len));
        }
        let mut payload = vec![0u8; payload_len];
        r.read_exact(&mut payload)?;
        let frame = Self::decode_payload(msg_type, &payload)?;
        Ok((seq, flags, frame))
    }

    pub fn decode_payload(
        msg_type: TelemetryMsgType,
        p: &[u8],
    ) -> Result<Self, TelemetryError> {
        match msg_type {
            TelemetryMsgType::ClientHello => {
                if p.len() != 4 {
                    return Err(TelemetryError::MalformedPayload("ClientHello must be 4B"));
                }
                Ok(Self::ClientHello(ClientHello {
                    requested_fps: u16::from_le_bytes(p[0..2].try_into().unwrap()),
                    subscribe_mask: u16::from_le_bytes(p[2..4].try_into().unwrap()),
                }))
            }
            TelemetryMsgType::FftRow => {
                if p.len() < 32 {
                    return Err(TelemetryError::MalformedPayload("FftRow header < 32B"));
                }
                let ts_us = u64::from_le_bytes(p[0..8].try_into().unwrap());
                let fs_hz = u32::from_le_bytes(p[8..12].try_into().unwrap());
                let fft_size = u16::from_le_bytes(p[12..14].try_into().unwrap());
                let bin_start = u16::from_le_bytes(p[14..16].try_into().unwrap());
                let n_bins = u16::from_le_bytes(p[16..18].try_into().unwrap()) as usize;
                let state_flags = p[18];
                let rx_rms_dbfs = f32::from_le_bytes(p[20..24].try_into().unwrap());
                let rx_peak_dbfs = f32::from_le_bytes(p[24..28].try_into().unwrap());
                let tx_rms_dbfs = f32::from_le_bytes(p[28..32].try_into().unwrap());
                if p.len() != 32 + n_bins {
                    return Err(TelemetryError::MalformedPayload("FftRow bin length mismatch"));
                }
                Ok(Self::FftRow(FftRow {
                    ts_us,
                    fs_hz,
                    fft_size,
                    bin_start,
                    state_flags,
                    rx_rms_dbfs,
                    rx_peak_dbfs,
                    tx_rms_dbfs,
                    bins: p[32..].to_vec(),
                }))
            }
            TelemetryMsgType::Constellation => {
                if p.len() < 24 {
                    return Err(TelemetryError::MalformedPayload("Constellation header < 24B"));
                }
                let ts_us = u64::from_le_bytes(p[0..8].try_into().unwrap());
                let gear_idx = p[8];
                let rv = p[9];
                let n_pts = u16::from_le_bytes(p[10..12].try_into().unwrap()) as usize;
                if n_pts > MAX_CONSTELLATION_PTS || p.len() != 24 + 4 * n_pts {
                    return Err(TelemetryError::MalformedPayload(
                        "Constellation point count mismatch",
                    ));
                }
                let carrier_hz = f32::from_le_bytes(p[12..16].try_into().unwrap());
                let snr_db = f32::from_le_bytes(p[16..20].try_into().unwrap());
                let evm_db = f32::from_le_bytes(p[20..24].try_into().unwrap());
                let mut pts = Vec::with_capacity(n_pts);
                for k in 0..n_pts {
                    let off = 24 + 4 * k;
                    let i = i16::from_le_bytes(p[off..off + 2].try_into().unwrap());
                    let q = i16::from_le_bytes(p[off + 2..off + 4].try_into().unwrap());
                    pts.push((i, q));
                }
                Ok(Self::Constellation(ConstellationFrame {
                    ts_us,
                    gear_idx,
                    rv,
                    carrier_hz,
                    snr_db,
                    evm_db,
                    pts,
                }))
            }
            TelemetryMsgType::WaterfallTag => {
                if p.len() < 32 {
                    return Err(TelemetryError::MalformedPayload("WaterfallTag header < 32B"));
                }
                let t_start_us = u64::from_le_bytes(p[0..8].try_into().unwrap());
                let t_end_us = u64::from_le_bytes(p[8..16].try_into().unwrap());
                let carrier_hz = f32::from_le_bytes(p[16..20].try_into().unwrap());
                let bw_hz = f32::from_le_bytes(p[20..24].try_into().unwrap());
                let snr_db = f32::from_le_bytes(p[24..28].try_into().unwrap());
                let gear_idx = p[28];
                let tag_flags = p[29];
                let cs_len = p[30] as usize;
                let lbl_len = p[31] as usize;
                if p.len() != 32 + cs_len + lbl_len {
                    return Err(TelemetryError::MalformedPayload(
                        "WaterfallTag string length mismatch",
                    ));
                }
                let callsign = std::str::from_utf8(&p[32..32 + cs_len])?.to_owned();
                let label = std::str::from_utf8(&p[32 + cs_len..])?.to_owned();
                Ok(Self::WaterfallTag(WaterfallTag {
                    t_start_us,
                    t_end_us,
                    carrier_hz,
                    bw_hz,
                    snr_db,
                    gear_idx,
                    tag_flags,
                    callsign,
                    label,
                }))
            }
            TelemetryMsgType::AudioMeter => {
                if p.len() != 28 {
                    return Err(TelemetryError::MalformedPayload("AudioMeter must be 28B"));
                }
                Ok(Self::AudioMeter(AudioMeter {
                    ts_us: u64::from_le_bytes(p[0..8].try_into().unwrap()),
                    rx_rms_dbfs: f32::from_le_bytes(p[8..12].try_into().unwrap()),
                    rx_peak_dbfs: f32::from_le_bytes(p[12..16].try_into().unwrap()),
                    tx_rms_dbfs: f32::from_le_bytes(p[16..20].try_into().unwrap()),
                    tx_peak_dbfs: f32::from_le_bytes(p[20..24].try_into().unwrap()),
                    state_flags: p[24],
                }))
            }
        }
    }
}
