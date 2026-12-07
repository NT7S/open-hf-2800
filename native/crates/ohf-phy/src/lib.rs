//! `ohf-phy` — Frozen L1 Wire v2 (`0x42`) physical layer (Milestone 4.2).

pub use ohf_proto::GearId;

/// L1 wire magic+version byte (`0x42`).
pub const L1_HEADER_MAGIC_VER: u8 = 0x42;
/// Fixed L1 v2 burst header length (18 bytes = 144 bits = K of N=576 R=1/4 QC-LDPC).
pub const L1_HEADER_BYTES: usize = 18;
