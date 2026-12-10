//! Profile 1 Resumable File Transfer Protocol + Always-On Auto-Receive Inbox (`StreamId::File = 2`).
//!
//! Direct port of `modem/open_hf_l2/file_transfer.py`.

use std::fs;
use std::path::{Path, PathBuf};

use ciborium::Value as CborValue;
use ohf_proto::StreamId;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::cbor::{cbor_as_str, cbor_as_u64, cbor_dumps, cbor_kv, cbor_loads, cbor_map_get};

pub const FILE_STREAM_ID: u8 = StreamId::File as u8;

#[derive(Debug, Error)]
pub enum FileTransferError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid file stream header or metadata")]
    InvalidHeader,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub header_total_bytes: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileRxEvent {
    pub phase: String,
    pub name: String,
    pub size: Option<u64>,
    pub sha256: Option<String>,
    pub bytes_rx: Option<u64>,
    pub pct: Option<f32>,
    pub path: Option<String>,
    pub sha_ok: Option<bool>,
    pub snr_db: Option<f32>,
    pub peer: Option<String>,
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Pack raw bytes + filename into `[4B meta_len][CBOR {name, size, sha256}][raw bytes]`.
pub fn pack_file_bytes_payload(file_name: &str, raw: &[u8]) -> (Vec<u8>, String) {
    let digest = sha256_hex(raw);
    let meta = cbor_dumps(&CborValue::Map(vec![
        cbor_kv("name", CborValue::Text(file_name.to_owned())),
        cbor_kv("size", CborValue::Integer((raw.len() as u64).into())),
        cbor_kv("sha256", CborValue::Text(digest.clone())),
    ]))
    .expect("file header CBOR encoding cannot fail");
    let mut out = Vec::with_capacity(4 + meta.len() + raw.len());
    out.extend_from_slice(&(meta.len() as u32).to_be_bytes());
    out.extend_from_slice(&meta);
    out.extend_from_slice(raw);
    (out, digest)
}

/// Pack a file on disk into `[4B meta_len][CBOR {name, size, sha256}][raw bytes]`.
pub fn pack_file_stream_payload(file_path: &Path) -> Result<(Vec<u8>, String), FileTransferError> {
    let raw = fs::read(file_path)?;
    let name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file.bin");
    Ok(pack_file_bytes_payload(name, &raw))
}

/// If enough leading bytes have arrived, parse `FileHeader`.
pub fn peek_file_header(buf: &[u8]) -> Option<FileHeader> {
    if buf.len() < 4 {
        return None;
    }
    let meta_len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if meta_len == 0 || meta_len > 16_384 || buf.len() < 4 + meta_len {
        return None;
    }
    let val = cbor_loads(&buf[4..4 + meta_len]).ok()?;
    let CborValue::Map(entries) = val else {
        return None;
    };
    let name = cbor_map_get(&entries, "name").and_then(cbor_as_str)?;
    let size = cbor_map_get(&entries, "size").and_then(cbor_as_u64)? as usize;
    let sha256 = cbor_map_get(&entries, "sha256").and_then(cbor_as_str)?;
    Some(FileHeader {
        name: name.to_owned(),
        size,
        sha256: sha256.to_owned(),
        header_total_bytes: 4 + meta_len,
    })
}

/// Unpack completed file stream and verify SHA-256 integrity.
pub fn unpack_file_stream_payload(
    stream_bytes: &[u8],
) -> Result<(String, usize, String, Vec<u8>, bool), FileTransferError> {
    let hdr = peek_file_header(stream_bytes).ok_or(FileTransferError::InvalidHeader)?;
    let end = (hdr.header_total_bytes + hdr.size).min(stream_bytes.len());
    let body = stream_bytes[hdr.header_total_bytes..end].to_vec();
    let calc = sha256_hex(&body);
    let sha_ok = calc == hdr.sha256;
    Ok((hdr.name, hdr.size, hdr.sha256, body, sha_ok))
}

fn sanitize_filename(name: &str) -> String {
    Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("received_file.bin")
        .to_owned()
}

/// Stateful Stream #2 file receiver with chunk-#1 header parsing, `.part` resume, and back-to-back support.
pub struct AutoFileReceiver {
    pub out_dir: PathBuf,
    pub part_path: PathBuf,
    pub part_peer_path: PathBuf,
    buf: Vec<u8>,
    hdr: Option<FileHeader>,
    announced_start: bool,
    pub partial_peer: Option<String>,
    pub completed_files: Vec<FileRxEvent>,
}

impl AutoFileReceiver {
    pub fn new(out_dir: impl AsRef<Path>) -> Result<Self, FileTransferError> {
        let out_dir = out_dir.as_ref().to_path_buf();
        fs::create_dir_all(&out_dir)?;
        let part_path = out_dir.join(".ohf_incoming.part");
        let part_peer_path = out_dir.join(".ohf_incoming.peer");

        let mut buf = if part_path.exists() {
            fs::read(&part_path).unwrap_or_default()
        } else {
            Vec::new()
        };
        let hdr = if !buf.is_empty() {
            peek_file_header(&buf)
        } else {
            None
        };
        if !buf.is_empty() && hdr.is_none() && buf.len() >= 256 {
            buf.clear();
            let _ = fs::remove_file(&part_path);
        }
        let partial_peer = if !buf.is_empty() && part_peer_path.exists() {
            fs::read_to_string(&part_peer_path)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        } else {
            None
        };

        Ok(Self {
            out_dir,
            part_path,
            part_peer_path,
            buf,
            hdr,
            announced_start: false,
            partial_peer,
            completed_files: Vec::new(),
        })
    }

    pub fn partial_bytes(&self) -> usize {
        self.buf.len()
    }

    pub fn can_resume_from(&self, peer: Option<&str>) -> bool {
        self.partial_bytes() > 0
            && peer.is_some()
            && self.partial_peer.as_deref() == peer
    }

    fn set_partial_peer(&mut self, peer: Option<&str>) {
        if self.partial_peer.as_deref() == peer {
            return;
        }
        self.partial_peer = peer.map(ToOwned::to_owned);
        if let Some(p) = peer {
            let _ = fs::write(&self.part_peer_path, p);
        } else {
            let _ = fs::remove_file(&self.part_peer_path);
        }
    }

    /// Feed an in-order Stream #2 chunk; returns `(emitted_events, optional_completion)`.
    pub fn feed_chunk(
        &mut self,
        offset: usize,
        chunk: &[u8],
        fin: bool,
        snr_db: Option<f32>,
        peer: Option<&str>,
    ) -> (Vec<FileRxEvent>, Option<FileRxEvent>) {
        let mut events = Vec::new();

        if offset == 0 && !self.buf.is_empty() {
            self.buf.clear();
            self.hdr = None;
            self.announced_start = false;
            self.set_partial_peer(None);
        }
        if let Some(p) = peer {
            self.set_partial_peer(Some(p));
        }

        if offset == self.buf.len() {
            self.buf.extend_from_slice(chunk);
            let _ = fs::write(&self.part_path, &self.buf);
        } else if offset < self.buf.len() && offset + chunk.len() > self.buf.len() {
            let overlap = self.buf.len() - offset;
            self.buf.extend_from_slice(&chunk[overlap..]);
            let _ = fs::write(&self.part_path, &self.buf);
        } else if offset > self.buf.len() {
            return (events, None);
        }

        if self.hdr.is_none() {
            self.hdr = peek_file_header(&self.buf);
        }

        if let Some(hdr) = &self.hdr {
            let safe_name = sanitize_filename(&hdr.name);
            let body_rx = self
                .buf
                .len()
                .saturating_sub(hdr.header_total_bytes)
                .min(hdr.size);
            let pct = if hdr.size == 0 {
                100.0f32
            } else {
                ((100.0 * (body_rx as f64) / (hdr.size as f64)).min(100.0) * 10.0).round() as f32
                    / 10.0
            };
            if !self.announced_start {
                self.announced_start = true;
                events.push(FileRxEvent {
                    phase: "start".to_owned(),
                    name: safe_name.clone(),
                    size: Some(hdr.size as u64),
                    sha256: Some(hdr.sha256.clone()),
                    bytes_rx: Some(0),
                    pct: Some(0.0),
                    path: None,
                    sha_ok: None,
                    snr_db,
                    peer: peer.map(ToOwned::to_owned),
                });
            }
            events.push(FileRxEvent {
                phase: "progress".to_owned(),
                name: safe_name,
                size: Some(hdr.size as u64),
                sha256: Some(hdr.sha256.clone()),
                bytes_rx: Some(body_rx as u64),
                pct: Some(pct),
                path: None,
                sha_ok: None,
                snr_db,
                peer: peer.map(ToOwned::to_owned),
            });
        } else {
            events.push(FileRxEvent {
                phase: "progress".to_owned(),
                name: "(header)".to_owned(),
                size: Some(0),
                sha256: None,
                bytes_rx: Some(self.buf.len() as u64),
                pct: Some(0.0),
                path: None,
                sha_ok: None,
                snr_db,
                peer: peer.map(ToOwned::to_owned),
            });
        }

        if !fin {
            return (events, None);
        }

        let completion = match unpack_file_stream_payload(&self.buf) {
            Ok((name, size, sha, body, sha_ok)) => {
                let safe_name = sanitize_filename(&name);
                let dest = self.out_dir.join(&safe_name);
                let _ = fs::write(&dest, &body);
                let _ = fs::remove_file(&self.part_path);
                let rec = FileRxEvent {
                    phase: "complete".to_owned(),
                    name: safe_name,
                    size: Some(size as u64),
                    sha256: Some(sha),
                    bytes_rx: Some(size as u64),
                    pct: Some(100.0),
                    path: Some(dest.to_string_lossy().into_owned()),
                    sha_ok: Some(sha_ok),
                    snr_db,
                    peer: peer.map(ToOwned::to_owned),
                };
                self.completed_files.push(rec.clone());
                events.push(rec.clone());
                Some(rec)
            }
            Err(_) => None,
        };

        self.buf.clear();
        self.hdr = None;
        self.announced_start = false;
        self.set_partial_peer(None);
        (events, completion)
    }
}
