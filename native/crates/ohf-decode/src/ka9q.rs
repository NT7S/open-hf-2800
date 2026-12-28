//! Native `ka9q-radio` (`radiod`) multicast TLV status parser & hostname resolution.
//!
//! Protocol constants match `ka9q/ka9q-radio` (`src/status.h`, `src/status.c`, `src/rtp.h`,
//! `src/pcmrecord.c`):
//! - RTP audio streams live on `<group>:5004` (`KA9Q_DEFAULT_RTP_PORT`).
//! - Channel metadata status packets (`pkt_type == 0`) live on `<group>:5006`
//!   (`KA9Q_DEFAULT_STAT_PORT`) on the exact same multicast group IP.

use std::net::{SocketAddr, ToSocketAddrs};

use crate::audio::SampleFormat;

pub const KA9Q_DEFAULT_RTP_PORT: u16 = 5004;
pub const KA9Q_DEFAULT_STAT_PORT: u16 = 5006;

const PKT_TYPE_STATUS: u8 = 0;

// `enum status_type` tags from ka9q-radio/src/status.h
const TAG_EOL: u8 = 0;
const TAG_OUTPUT_SSRC: u8 = 18;
const TAG_OUTPUT_SAMPRATE: u8 = 20;
const TAG_RADIO_FREQUENCY: u8 = 33;
const TAG_LOW_EDGE: u8 = 39;
const TAG_HIGH_EDGE: u8 = 40;
const TAG_DEMOD_TYPE: u8 = 48;
const TAG_OUTPUT_CHANNELS: u8 = 49;
const TAG_PRESET: u8 = 85;
const TAG_RTP_PT: u8 = 105;
const TAG_OUTPUT_ENCODING: u8 = 107;

// `enum encoding` from ka9q-radio/src/rtp.h
const ENC_NO_ENCODING: u8 = 0;
const ENC_S16LE: u8 = 1;
const ENC_S16BE: u8 = 2;
const ENC_OPUS: u8 = 3;
const ENC_F32LE: u8 = 4;

// `enum demod_type` from ka9q-radio/src/status.h
pub const KA9Q_DEMOD_LINEAR: u8 = 0;

/// Decoded metadata for one `ka9q-radio` `radiod` channel from a status TLV packet.
#[derive(Debug, Clone, PartialEq)]
pub struct Ka9qChannelStatus {
    pub ssrc: u32,
    pub radio_freq_hz: Option<f64>,
    pub samprate: Option<u32>,
    pub channels: Option<u8>,
    pub encoding_raw: Option<u8>,
    pub demod_type: Option<u8>,
    pub rtp_pt: Option<u8>,
    pub low_edge_hz: Option<f32>,
    pub high_edge_hz: Option<f32>,
    pub preset: Option<String>,
}

impl Ka9qChannelStatus {
    /// Resolve the OHFD `SampleFormat` from `OUTPUT_ENCODING` (or `RTP_PT` fallback).
    /// Returns `Err(reason)` if the channel uses an unsupported encoding (e.g. Opus).
    pub fn sample_format(&self) -> Result<SampleFormat, String> {
        match self.encoding_raw {
            Some(ENC_S16LE) => Ok(SampleFormat::S16Le),
            Some(ENC_S16BE) => Ok(SampleFormat::S16Be),
            Some(ENC_F32LE) => Ok(SampleFormat::F32Le),
            Some(ENC_OPUS) => Err("unsupported ka9q encoding Opus (use linear PCM s16le/s16be/f32le)".to_owned()),
            Some(ENC_NO_ENCODING) | None => {
                // Fallback when OUTPUT_ENCODING is omitted: RFC 3551 PT 11 is L16 big-endian,
                // while modern radiod USB channels default to S16LE.
                if self.rtp_pt == Some(11) {
                    Ok(SampleFormat::S16Be)
                } else {
                    Ok(SampleFormat::S16Le)
                }
            }
            Some(other) => Err(format!("unsupported ka9q OUTPUT_ENCODING code {other}")),
        }
    }
}

/// Resolve a UDP address string (`IP:port`, `hostname:port`, or bare `hostname`/`IP` when
/// `default_port` is provided), supporting `.local` mDNS names via OS `getaddrinfo`.
/// Prefers IPv4 addresses when multiple families are returned (matches IPv4 multicast groups).
pub fn resolve_udp_addr(raw: &str, default_port: Option<u16>) -> Result<SocketAddr, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty UDP address".to_owned());
    }
    // Fast path for literal IP:port
    if let Ok(addr) = s.parse::<SocketAddr>() {
        return Ok(addr);
    }

    // Check if a port is already present (IPv6 bracketed `[::1]:5004` or single `:` in `host:port`)
    let with_port = if s.starts_with('[') {
        if s.contains("]:") {
            s.to_owned()
        } else if let Some(p) = default_port {
            format!("{s}:{p}")
        } else {
            return Err(format!("missing port in UDP address '{raw}' (expected host:port)"));
        }
    } else if s.contains(':') {
        s.to_owned()
    } else if let Some(p) = default_port {
        format!("{s}:{p}")
    } else {
        return Err(format!(
            "missing port in UDP address '{raw}' (expected host:port, e.g. 239.1.2.3:5004)"
        ));
    };

    let resolved: Vec<SocketAddr> = with_port
        .to_socket_addrs()
        .map_err(|e| format!("failed to resolve '{with_port}': {e}"))?
        .collect();
    if resolved.is_empty() {
        return Err(format!("no addresses resolved for '{with_port}'"));
    }
    if let Some(v4) = resolved.iter().find(|a| a.is_ipv4()) {
        Ok(*v4)
    } else {
        Ok(resolved[0])
    }
}

fn decode_u64_be(bytes: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in bytes.iter().take(8) {
        v = (v << 8) | (b as u64);
    }
    v
}

fn decode_f64_be(bytes: &[u8]) -> f64 {
    if bytes.is_empty() {
        0.0
    } else {
        f64::from_bits(decode_u64_be(bytes))
    }
}

fn decode_f32_be(bytes: &[u8]) -> f32 {
    if bytes.is_empty() {
        0.0
    } else if bytes.len() > 4 {
        decode_f64_be(bytes) as f32
    } else {
        f32::from_bits(decode_u64_be(bytes) as u32)
    }
}

/// Parse one `ka9q-radio` status TLV datagram (first byte == `0`).
/// Returns `None` if the packet is not a STATUS packet or lacks `OUTPUT_SSRC`.
pub fn parse_ka9q_status_packet(pkt: &[u8]) -> Option<Ka9qChannelStatus> {
    if pkt.len() < 3 || pkt[0] != PKT_TYPE_STATUS {
        return None;
    }

    let mut ssrc: Option<u32> = None;
    let mut radio_freq_hz: Option<f64> = None;
    let mut samprate: Option<u32> = None;
    let mut channels: Option<u8> = None;
    let mut encoding_raw: Option<u8> = None;
    let mut demod_type: Option<u8> = None;
    let mut rtp_pt: Option<u8> = None;
    let mut low_edge_hz: Option<f32> = None;
    let mut high_edge_hz: Option<f32> = None;
    let mut preset: Option<String> = None;

    let mut pos = 1usize;
    while pos < pkt.len() {
        let tag = pkt[pos];
        pos += 1;
        if tag == TAG_EOL {
            break;
        }
        if pos >= pkt.len() {
            break;
        }
        let len_byte = pkt[pos];
        pos += 1;
        let len: usize = if (len_byte & 0x80) != 0 {
            let n_len = (len_byte & 0x7f) as usize;
            if n_len == 0 || n_len > 4 || pos + n_len > pkt.len() {
                break;
            }
            let mut l = 0usize;
            for _ in 0..n_len {
                l = (l << 8) | (pkt[pos] as usize);
                pos += 1;
            }
            l
        } else {
            len_byte as usize
        };
        if pos + len > pkt.len() {
            break;
        }
        let val = &pkt[pos..pos + len];
        pos += len;

        match tag {
            TAG_OUTPUT_SSRC => {
                ssrc = Some(decode_u64_be(val) as u32);
            }
            TAG_OUTPUT_SAMPRATE => {
                let r = decode_u64_be(val) as u32;
                if r > 0 {
                    samprate = Some(r);
                }
            }
            TAG_RADIO_FREQUENCY => {
                let f = decode_f64_be(val);
                if f.is_finite() && f > 0.0 {
                    radio_freq_hz = Some(f);
                }
            }
            TAG_LOW_EDGE => {
                let f = decode_f32_be(val);
                if f.is_finite() {
                    low_edge_hz = Some(f);
                }
            }
            TAG_HIGH_EDGE => {
                let f = decode_f32_be(val);
                if f.is_finite() {
                    high_edge_hz = Some(f);
                }
            }
            TAG_DEMOD_TYPE => {
                demod_type = Some(decode_u64_be(val) as u8);
            }
            TAG_OUTPUT_CHANNELS => {
                channels = Some(decode_u64_be(val) as u8);
            }
            TAG_RTP_PT => {
                rtp_pt = Some(decode_u64_be(val) as u8);
            }
            TAG_OUTPUT_ENCODING => {
                encoding_raw = Some(decode_u64_be(val) as u8);
            }
            TAG_PRESET => {
                if let Ok(s) = std::str::from_utf8(val) {
                    let trimmed = s.trim_matches('\0').trim();
                    if !trimmed.is_empty() {
                        preset = Some(trimmed.to_owned());
                    }
                }
            }
            _ => {}
        }
    }

    Some(Ka9qChannelStatus {
        ssrc: ssrc?,
        radio_freq_hz,
        samprate,
        channels,
        encoding_raw,
        demod_type,
        rtp_pt,
        low_edge_hz,
        high_edge_hz,
        preset,
    })
}

/// Encode a `ka9q-radio` STATUS TLV packet (matches `status.c` leading-zero compression;
/// used in offline unit and integration tests).
#[cfg(test)]
pub fn encode_test_status_packet(
    ssrc: u32,
    radio_freq_hz: f64,
    samprate: u32,
    channels: u8,
    encoding: u8,
    demod_type: u8,
    preset: Option<&str>,
) -> Vec<u8> {
    fn push_u64(out: &mut Vec<u8>, tag: u8, mut x: u64) {
        out.push(tag);
        if x == 0 {
            out.push(0);
            return;
        }
        let mut len = 8usize;
        while len > 0 && (x >> 56) == 0 {
            x <<= 8;
            len -= 1;
        }
        out.push(len as u8);
        for _ in 0..len {
            out.push((x >> 56) as u8);
            x <<= 8;
        }
    }
    let mut out = vec![PKT_TYPE_STATUS];
    push_u64(&mut out, TAG_OUTPUT_SSRC, ssrc as u64);
    push_u64(&mut out, TAG_RADIO_FREQUENCY, radio_freq_hz.to_bits());
    push_u64(&mut out, TAG_OUTPUT_SAMPRATE, samprate as u64);
    push_u64(&mut out, TAG_OUTPUT_CHANNELS, channels as u64);
    push_u64(&mut out, TAG_OUTPUT_ENCODING, encoding as u64);
    push_u64(&mut out, TAG_DEMOD_TYPE, demod_type as u64);
    if let Some(p) = preset {
        out.push(TAG_PRESET);
        out.push(p.len() as u8);
        out.extend_from_slice(p.as_bytes());
    }
    out.push(TAG_EOL);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ka9q_status_roundtrip_handles_compressed_ints_doubles_and_long_tlvs() {
        let mut pkt = encode_test_status_packet(
            14_085,
            14_085_000.0,
            12_000,
            1,
            ENC_S16LE,
            KA9Q_DEMOD_LINEAR,
            Some("usb"),
        );
        // Splice a 200-byte unknown TLV (multi-byte 0x82 length) before EOL to verify skip logic.
        pkt.pop(); // remove EOL
        pkt.push(99); // unknown tag
        pkt.push(0x82); // 2-byte big-endian length
        pkt.push(0x00);
        pkt.push(200);
        pkt.extend(std::iter::repeat_n(0xAA, 200));
        pkt.push(TAG_EOL);

        let st = parse_ka9q_status_packet(&pkt).expect("valid status");
        assert_eq!(st.ssrc, 14_085);
        assert_eq!(st.radio_freq_hz, Some(14_085_000.0));
        assert_eq!(st.samprate, Some(12_000));
        assert_eq!(st.channels, Some(1));
        assert_eq!(st.demod_type, Some(KA9Q_DEMOD_LINEAR));
        assert_eq!(st.preset.as_deref(), Some("usb"));
        assert_eq!(st.sample_format().unwrap(), SampleFormat::S16Le);
    }

    #[test]
    fn parse_ka9q_status_ignores_cmd_packets_and_rejects_opus() {
        let mut cmd = encode_test_status_packet(7044, 7_044_000.0, 12_000, 1, ENC_S16LE, 0, None);
        cmd[0] = 1; // CMD, not STATUS
        assert!(parse_ka9q_status_packet(&cmd).is_none());

        let opus = encode_test_status_packet(7044, 7_044_000.0, 12_000, 1, ENC_OPUS, 0, None);
        let st = parse_ka9q_status_packet(&opus).unwrap();
        assert!(st.sample_format().is_err());
    }

    #[test]
    fn resolve_udp_addr_supports_literals_and_default_port() {
        let a = resolve_udp_addr("239.24.244.10:5004", None).unwrap();
        assert_eq!(a, "239.24.244.10:5004".parse().unwrap());

        let b = resolve_udp_addr("239.24.244.10", Some(5004)).unwrap();
        assert_eq!(b, "239.24.244.10:5004".parse().unwrap());

        let c = resolve_udp_addr("localhost", Some(5004)).unwrap();
        assert_eq!(c.port(), 5004);
        assert!(c.is_ipv4());

        assert!(resolve_udp_addr("239.24.244.10", None).is_err());
    }
}
