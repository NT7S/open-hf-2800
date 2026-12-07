//! `ohf-l2` — Frozen L2 Wire v2 (`0x32`) protocol engine (Milestone 4.2).

pub use ohf_proto::StreamId;

/// L2 Wire v2 magic+version byte (`0x32`).
pub const L2_MAGIC_VER: u8 = 0x32;
/// Fixed L2 v2 connected frame header length (24 bytes).
pub const L2_HDR_BYTES: usize = 24;
/// Fixed L2 v2 connectionless DGRAM header length (22 bytes, omits `session_id`).
pub const DGRAM_HDR_BYTES: usize = 22;
